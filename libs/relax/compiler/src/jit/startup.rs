//! Startup: the manifest install and prelinking, startup phases, the first present.

use super::*;

/// Explicit backend selection for embedded readers. Legacy callers keep their own
/// manifest and prelink path. A v2 miss is returned before entering the domain.
pub fn pool_startup<R: relax_pool_wire::PoolReader + Sync>(
    backend: crate::cache::PoolBackendMode, reader: &R, request: &pool_link::PoolLinkRequest<'_>,
) -> Result<Option<pool_link::PoolLinkOutcome>, pool_link::PoolLinkError>
where R::Lease: Send + Sync + 'static {
    match backend {
        crate::cache::PoolBackendMode::LegacyV1 => Ok(None),
        crate::cache::PoolBackendMode::PoolV2 => pool_link::link(reader, request).map(Some),
    }
}

/// What `pool_launch` gives cold demand: the fact provider (answering from resident launch inputs
/// and taking part in the source fence), this CPU's features, the receiver's closed reach and the
/// launch's cancellation.
pub struct PoolDemandRequest {
    pub facts: std::sync::Arc<dyn crate::cache::pool_cert::FactEnv + Send + Sync>,
    pub abi_flags: u32,
    pub reach: pool_demand::ClosedReach,
    pub cancel: std::sync::Arc<AtomicBool>,
}

/// The whole PoolV2 launch on one generation hold, on a loader thread: link the private Unit
/// (`pool_link::link_pending`), enable cold demand on the same hold, check every compulsory root
/// runs installed code, and only then commit the launch's thread-local places and hand the Unit
/// out. Any failure gives every place back and drops the Unit with its code. The frontend later
/// attaches on the same `lease` (`LivePoolSession::attach_leased`).
pub fn pool_launch<R>(lease: &crate::cache::pool_runtime::PoolGenerationLease<R>, request: &pool_link::PoolLinkRequest<'_>,
    demand: PoolDemandRequest) -> Result<pool_link::PoolLinkOutcome, pool_link::PoolLinkError>
where R: relax_pool_wire::PoolReader + Send + Sync + 'static, R::Lease: Send + Sync + 'static {
    let pending = stage_pool_launch(lease, request, demand)?;
    pending.validate()?;
    Ok(pending.commit())
}

pub(super) fn stage_pool_launch<'r, R>(lease: &crate::cache::pool_runtime::PoolGenerationLease<R>, request: &pool_link::PoolLinkRequest<'r>,
    demand: PoolDemandRequest) -> Result<pool_link::PendingLaunch<'r>, pool_link::PoolLinkError>
where R: relax_pool_wire::PoolReader + Send + Sync + 'static, R::Lease: Send + Sync + 'static {
    let mut pending = pool_link::link_pending(lease, request)?;
    pool_demand::enable(&mut pending.outcome.unit, std::sync::Arc::new(lease.clone()), demand.facts, demand.abi_flags,
        demand.reach, demand.cancel)?;
    Ok(pending)
}

/// `checkout`: the physical checkout the program is built from, whose partition of the cache's
/// folder holds its code (DesktopPool::for_cache).
pub fn pool_startup_for_cache(view: crate::cache::CacheView<'_>, checkout: &std::path::Path, request: &pool_link::PoolLinkRequest<'_>)
    -> Result<Option<pool_link::PoolLinkOutcome>, pool_link::PoolLinkError> {
    let Some(reader) = crate::cache::pool_desktop::DesktopPool::for_cache(view, checkout)
        .map_err(pool_link::PoolLinkError::Backend)? else { return Ok(None) };
    pool_startup(view.pool_backend(), &reader, request)
}

/// Non-recursive O3 code that inlined other bodies is recorded up to this frame (one frame per
/// call on any stack).
pub(super) const TIER1_CACHE_FRAME_MAX_FLAT: u32 = 256 * 1024;

/// Slot `id` joins the session's install order (Unit::start_order); while the startup image's
/// window is open, the order's startup part ends with it (ORDER_PRESENT_LEN). Nothing joins it
/// once the run is quitting (QUIT_SEEN): the app's shutdown code (a large app's 2,000-2,900 slots
/// of drop glue and teardown) is cached code that the next quit links from the cache. It went
/// into the session's tail only when the quit write's pass came after it (4 of 20 cold runs of
/// a large app, 11-26), and every later start of that cache linked ~2,300 more slots ahead.
pub(super) fn order_install(u: &mut Unit, id: u32) {
    let mut pending = 0;
    order_install_fast(u, id, &mut pending);
    if pending != 0 { ORDER_PRESENT_LEN.store(pending, Ordering::Relaxed); }
}

/// Before the first present a batch can publish its last open-window length once.
fn order_install_fast(u: &mut Unit, id: u32, pending: &mut usize) {
    if QUIT_SEEN.load(Ordering::Relaxed) { return; }
    if u.start_order.len() < u.start_order.capacity() {
        u.start_order.push(id);
    } else {
        crate::zone_alloc::kept_with(|| u.start_order.push(id));
    }
    let len = u.start_order.len();
    if test_harness_mode() {
        *pending = len;
        return;
    }
    if FIRST_PRESENT.load(Ordering::Acquire) {
        ORDER_AT_PRESENT.fetch_min(len - 1, Ordering::Relaxed);
    }
    if FIRST_PRESENT_NS.load(Ordering::Relaxed) == 0 {
        *pending = len;
    } else if crate::postframe::image_window_open() {
        ORDER_PRESENT_LEN.store(len, Ordering::Relaxed);
        *pending = 0;
    } else if *pending != 0 {
        ORDER_PRESENT_LEN.store(std::mem::take(pending), Ordering::Relaxed);
    }
}

/// The slots a walk of the whole program installed that no first call compiled: add_called follows
/// call edges to called slots only. (Installed code counts no calls: one an image installed
/// counts as called.)
pub(crate) fn prelinked_not_called(u: &Unit) -> crate::fxhash::HashSet<u32> {
    let walked = WALKED.lock().unwrap_or_else(|e| e.into_inner());
    walked.iter().copied().filter(|&id| {
        let f = &u.fns[id as usize];
        f.is_compiled() && !f.is_first_by_call(Ordering::Acquire)
    }).collect()
}

/// A walk of the whole program is about to install the code of those of the slots `ids` without any.
pub(crate) fn note_walked(u: &Unit, ids: &[u32]) {
    let mut walked = WALKED.lock().unwrap_or_else(|e| e.into_inner());
    crate::zone_alloc::kept_with(|| walked.extend(ids.iter().filter(|&&id| !u.fns[id as usize].is_compiled())));
}

#[cfg(test)]
pub(crate) fn with_test_present(u: &Unit, prefix: usize, ahead: &[u32], check: impl FnOnce(Vec<u32>, usize)) {
    let first = FIRST_PRESENT.swap(true, Ordering::AcqRel);
    let len = ORDER_PRESENT_LEN.swap(prefix, Ordering::Relaxed);
    let old_ahead = std::mem::replace(&mut *PRELINKED_AHEAD.lock().unwrap(), ahead.to_vec());
    let (order, present) = startup_set_called(u, u.start_order.clone(), prefix);
    check(order, present);
    *PRELINKED_AHEAD.lock().unwrap() = old_ahead;
    ORDER_PRESENT_LEN.store(len, Ordering::Relaxed);
    FIRST_PRESENT.store(first, Ordering::Release);
}

/// The slots the startup image installed ahead this run (PRELINKED_AHEAD): a manifest written
/// as the union of recent startups keeps them in its image (cache.rs record_manifest).
pub(crate) fn prelinked_ahead() -> Vec<u32> {
    PRELINKED_AHEAD.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// The startup set takes the slots that were called while the startup image's window was open. The
/// calls of a slot the image installed ahead are not seen: it stays only if the loaded manifest had
/// it in its startup set (Cache::was_startup_slot), and goes behind the set otherwise, or the
/// callees add_called puts in would become startup slots of the next image in turn, and theirs
/// after them. A slot first installed after the first present stays only if a call reached it (first_by_call): the window
/// stays open through the burst after the present, and an install ahead in it (seeded, speculative)
/// is no call.
pub(super) fn startup_set_called(u: &Unit, order: Vec<u32>, present: usize) -> (Vec<u32>, usize) {
    let (p0, p1) = (PRELINKED_ORDER[0].load(Ordering::Relaxed), PRELINKED_ORDER[1].load(Ordering::Relaxed));
    let at_present = ORDER_AT_PRESENT.load(Ordering::Relaxed);
    if p0 == p1 && at_present >= present {
        return (order, present);
    }
    let cache = u.cache.as_ref();
    let unseen = |i: usize, id: u32| i >= p0 && i < p1 && !cache.is_some_and(|c| c.was_startup_slot(id));
    let mut out = Vec::with_capacity(order.len());
    let mut later = Vec::new();
    for (i, &id) in order[..present].iter().enumerate() {
        if unseen(i, id) || i >= at_present && !u.fns[id as usize].is_first_by_call(Ordering::Acquire) {
            later.push(id);
        } else {
            out.push(id);
        }
    }
    let n = out.len();
    out.extend(later);
    out.extend_from_slice(&order[present..]);
    (out, n)
}

/// How long one batch of a background walk holds the owner at most, as a record batch does
/// (RECORD_BATCH_NS); its next batch goes on where it stopped.
pub(super) const SEED_BATCH_NS: u64 = 2_000_000;

pub(super) fn image_code_kind(s: &crate::cache::PrelinkedSlot) -> CodeKind {
    let tier = if s.o3 { tier::O3 } else if s.base { tier::BASELINE } else if s.o2 { tier::O2 } else { tier::O1 };
    CodeKind::new(tier, origin::IMAGE)
}

/// Publishes one already-indexed startup image slot on the owner, as install_compiled does for code
/// from the disk cache. The caller collects deferred counter work and borrow-check notes.
unsafe fn publish_prelinked_slot(
    up: *mut Unit, s: crate::cache::PrelinkedSlot, inlined: &[u32], kept: &[u32],
    copies: &mut PrelinkCopyBatch, now_unix_ns: u64, pending_order: &mut usize,
    order_open: bool, perf: bool, trace: bool, flags: crate::jit::PublishFlags,
) {
    let tier1 = s.o3;
    if tier1 {
        cached_tier1_with_copy(up, s.id, inlined, kept, true, |u, c, host| copies.note_inlined_copy(u, c, host));
    } else {
        // below O3 too (as a disk-cache link registers them): a live patch of a slot this code
        // took in builds it again (reload)
        let u = &mut *up;
        for &c in inlined {
            if c != s.id && (c as usize) < u.fns.len() {
                copies.note_inlined_copy(u, c, s.id);
            }
        }
    }
    let u = &mut *up;
    if s.base {
        u.fns[s.id as usize].set_base_code(true, Ordering::Relaxed);
    }
    // the startup set of the next manifest (install_compiled's rule: before the first present;
    // startup_set_called keeps it there only if a call reaches it while the image's window is open)
    if u.fns[s.id as usize].patch_gen() == 0 && order_open {
        order_install_fast(u, s.id, pending_order);
    }
    {
        let _as = code_as(image_code_kind(&s));
        u.publish_prelinked_at_fast(s.id, s.at, s.len, s.pc, now_unix_ns, flags);
    }
    // (perf maps and the cache trace name the slot: prelink_startup decoded the identities first)
    if perf {
        let tier = if tier1 { " [O3]" } else if s.base { " [B]" } else if s.o2 { " [O2]" } else { " [O1]" };
        perf_map(s.at, s.len as usize, &format!("{}{}", perf_name(u, s.id), tier));
    }
    if trace {
        crate::cache::trace_lookup(u, s.id, "prelink");
        crate::cache::trace_lookup(u, s.id, if tier1 { "hit1" } else { "hit" });
    }
}

/// Whether a prelinked batch publishes and arms on workers (`publish_prelinked_fused`): a large
/// batch of distinct slots, with nothing that wants each install seen in turn on the owner (perf
/// maps, the cache trace, the census, the execution profile, aliases). (A field watch learns of
/// each install on the owner after the workers, in batch order, before any code runs.)
pub(super) fn fused_publish_ok(u: &Unit, slots: &[crate::cache::PrelinkedSlot], perf: bool, trace: bool, flags: crate::jit::PublishFlags) -> bool {
    if slots.len() < 2048 || perf || trace || flags.census || flags.profile
        || !u.aliased_by.is_empty() || u.prog.session.options.no_codegen || u.tier1.is_none() {
        return false;
    }
    let mut seen = vec![0u64; u.fns.len().div_ceil(64)];
    slots.iter().all(|s| {
        let Some(w) = seen.get_mut(s.id as usize / 64) else { return false };
        let b = 1u64 << (s.id % 64);
        let fresh = *w & b == 0;
        *w |= b;
        fresh
    })
}

/// The stage times (wall ns) of `publish_prelinked_fused`.
pub(super) struct FusedTimes {
    pub serial: u64,
    /// serial's parts: the per-slot notes, the copies' finish
    pub serial_parts: [u64; 2],
    pub publish: u64,
    pub twins: u64,
    pub twins_n: usize,
    pub armed: usize,
}

/// publish_prelinked_slot over a whole batch, in three steps. (A) on the owner, in batch order:
/// what each slot's install records beside its code (copy hosts, baseline and O3 notes, the start
/// order). (B) on the image workers, each slot once (distinct: `fused_publish_ok`): its entry's
/// code, its tier record and its word, Release. (C) twins followed and stored on the owner.
/// Nothing runs JIT code meanwhile: the prelink holds the owner ahead of the program's start.
/// One chunk of a prelinked batch as `publish_prelinked_fused`'s first step reads it (on a worker,
/// read-only): its id lists in batch order, its O3 slots (positions in the batch), and its copy
/// edges by callee shard: (callee, host, the host is a copy host too) and (flag, version).
#[derive(Default)]
struct PrelinkScatter {
    hot_twins: Vec<u32>,
    plain_ids: Vec<u32>,
    counted: Vec<u32>,
    notes: Vec<u32>,
    base_ids: Vec<u32>,
    o3: Vec<usize>,
    order_ids: Vec<u32>,
    inlined: Vec<Vec<(u32, u32)>>,
}

/// `publish_prelinked_fused`'s first step: `batch` read on `shards` workers in contiguous chunks
/// (each chunk's results in batch order). Reads entries only: keys and patch generations.
unsafe fn scatter_prelinked(u: &Unit, batch: &crate::cache::PrelinkBatch, gandalf: bool, order_open: bool, shards: usize) -> Vec<PrelinkScatter> {
    struct Shared<'a>(&'a Unit);
    unsafe impl Sync for Shared<'_> {}
    let me = Shared(u);
    let per = batch.slots.len().div_ceil(shards).max(1);
    std::thread::scope(|scope| {
        let me = &me;
        let handles: Vec<_> = batch.slots.chunks(per).enumerate().map(|(k, part)| scope.spawn(move || {
            let _thread = crate::zone_alloc::compiler_thread();
            let u = me.0;
            let mut out = PrelinkScatter {
                inlined: (0..shards).map(|_| Vec::new()).collect(),
                ..Default::default()
            };
            for (j, s) in part.iter().enumerate() {
                let id = s.id;
                let plain = matches!(*u.fns[id as usize].key(), FnKey::Plain(_));
                if s.o3 && plain { out.hot_twins.push(id); }
                if plain { out.plain_ids.push(id); }
                if gandalf && s.kind == Some(crate::cache::KeyKind::Inst) { out.notes.push(id); }
                if s.counted() { out.counted.push(id); }
                if s.o3 { out.o3.push(k * per + j); }
                if s.base { out.base_ids.push(id); }
                if u.fns[id as usize].patch_gen() == 0 && order_open { out.order_ids.push(id); }
                for &c in &batch.inlined_pool[s.inlined.0 as usize..s.inlined.1 as usize] {
                    if c != id && (c as usize) < u.fns.len() {
                        out.inlined[c as usize % shards].push((c, id));
                    }
                }
            }
            out
        })).collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    })
}

pub(super) unsafe fn publish_prelinked_fused(up: *mut Unit, batch: &mut crate::cache::PrelinkBatch, copy_batch: PrelinkCopyBatch,
    notes: &mut Vec<u32>, gandalf: bool, now_unix_ns: u64, order_open: bool) -> FusedTimes {
    let t0 = wall_ns();
    let mut hot_twins = Vec::new();
    let mut plain_ids = Vec::new();
    let mut counted = Vec::new();
    let mut pending_order = 0;
    let mut copies = copy_batch;
    let t_loop;
    let t_finish;
    let shards = crate::cache::image_workers();
    if batch.slots.len() >= 1024 && shards > 1 {
        // three steps: (1) on workers, over contiguous chunks of the batch, read-only: each chunk's
        // id lists and its copy edges, scattered by callee (`callee % shards`); (2) one
        // worker per shard writes its callees' host lists (PrelinkCopyBatch::apply_sharded);
        // (3) on the owner, in batch order, what stays serial (the install order, the O3 links'
        // kept users).
        let mut fused = scatter_prelinked(&*up, batch, gandalf, order_open, shards);
        t_loop = wall_ns();
        let inlined: Vec<_> = fused.iter_mut().map(|c| std::mem::take(&mut c.inlined)).collect();
        copies.apply_sharded(&mut *up, &inlined, shards);
        crate::run::drop_later(Box::new(inlined));
        t_finish = wall_ns();
        let _slots = crate::zone_alloc::slots();
        for c in fused {
            hot_twins.extend(c.hot_twins);
            plain_ids.extend(c.plain_ids);
            counted.extend(c.counted);
            notes.extend(c.notes);
            for id in c.base_ids { (&*up).fns[id as usize].set_base_code(true, Ordering::Relaxed); }
            for &j in &c.o3 {
                let s = &batch.slots[j];
                let inlined = &batch.inlined_pool[s.inlined.0 as usize..s.inlined.1 as usize];
                let kept = &batch.kept_pool[s.kept.0 as usize..s.kept.1 as usize];
                // (its copies were noted in step 2)
                cached_tier1_with_copy(up, s.id, inlined, kept, true, |_, _, _| {});
            }
            let u = &mut *up;
            for id in c.order_ids { order_install_fast(u, id, &mut pending_order); }
        }
    } else {
        let _slots = crate::zone_alloc::slots();
        for s in &batch.slots {
            let id = s.id;
            let plain = matches!(*(&*up).fns[id as usize].key(), FnKey::Plain(_));
            if s.o3 && plain { hot_twins.push(id); }
            if plain { plain_ids.push(id); }
            if gandalf && s.kind == Some(crate::cache::KeyKind::Inst) { notes.push(id); }
            if s.counted() { counted.push(id); }
            let inlined = &batch.inlined_pool[s.inlined.0 as usize..s.inlined.1 as usize];
            let kept = &batch.kept_pool[s.kept.0 as usize..s.kept.1 as usize];
            if s.o3 {
                cached_tier1_with_copy(up, id, inlined, kept, true, |u, c, host| copies.note_inlined_copy(u, c, host));
            } else {
                let u = &mut *up;
                for &c in inlined {
                    if c != id && (c as usize) < u.fns.len() {
                        copies.note_inlined_copy(u, c, id);
                    }
                }
            }
            if s.base {
                (&*up).fns[id as usize].set_base_code(true, Ordering::Relaxed);
            }
            let u = &mut *up;
            if u.fns[id as usize].patch_gen() == 0 && order_open {
                order_install_fast(u, id, &mut pending_order);
            }
        }
        t_loop = wall_ns();
        copies.finish(&mut *up);
        t_finish = wall_ns();
    }
    if pending_order != 0 { ORDER_PRESENT_LEN.store(pending_order, Ordering::Relaxed); }
    let t_serial = wall_ns();
    struct PublishUnit<'a>(&'a Unit);
    // Each worker writes its own slots' entries, records and words and reads no other entry.
    unsafe impl Sync for PublishUnit<'_> {}
    let me = PublishUnit(&*up);
    let n = batch.slots.len();
    let per = n.div_ceil(crate::cache::image_workers()).max(1);
    let parts: Vec<(u64, u64)> = std::thread::scope(|scope| {
        let me = &me;
        let handles: Vec<_> = batch.slots.chunks_mut(per).map(|part| scope.spawn(move || {
            let _thread = crate::zone_alloc::compiler_thread();
            let _slots = crate::zone_alloc::slots();
            let u = me.0;
            let (mut bytes, mut borrows) = (0u64, 0u64);
            for s in part {
                let id = s.id;
                {
                    let f = &mut *u.fns.element_ptr(id as usize);
                    f.code = s.at;
                    f.code_len = s.len;
                    f.meta_mut().pc_map = std::mem::take(&mut s.pc).into_slots();
                    f.set_compiled(true);
                    f.version += 1;
                    if f.take_borrowed() { borrows += 1; }
                }
                u.note_first_code_prelink(id, now_unix_ns);
                bytes += u64::from(s.len);
                if s.counted() { mark_running(u, id, s.at, s.len, crate::inspect::tierlog::ARM_IMAGE); }
                SlotWord::of(&u.slots, id).store(s.at, Ordering::Release);
            }
            (bytes, borrows)
        })).collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let t_publish = wall_ns();
    let u = &mut *up;
    if crate::inspect::patches::has_watchers(u) {
        for s in &batch.slots { crate::inspect::patches::code_installed(u, s.id); }
    }
    for (bytes, borrows) in parts {
        u.stats.code_bytes += bytes;
        if borrows != 0 { SPECV_BORROWS_OWN.fetch_add(borrows, Ordering::Relaxed); }
    }
    for &id in &plain_ids { u.follow_twin(id); }
    let twins_n = hot_twins.len();
    for t in hot_twins { twin_stored_at_startup(up, t); }
    let t_twins = wall_ns();
    let u = &mut *up;
    let armed = counted.len();
    crate::zone_alloc::kept_with(|| PRELINKED_AHEAD.lock().unwrap_or_else(|e| e.into_inner()).extend(counted));
    if armed != 0 {
        crate::inspect::tierlog::init();
        u.register_tier_unit();
    }
    std::sync::atomic::fence(Ordering::SeqCst);
    FusedTimes { serial: t_serial - t0, serial_parts: [t_loop - t0, t_finish - t_loop], publish: t_publish - t_serial, twins: t_twins - t_publish, twins_n, armed }
}

/// The times (wall ns) and counts of `publish_prelinked_serial`, for the boot trace.
struct SerialTimes {
    publish: u64, copies: u64, twins: u64, arm: u64,
    twins_n: usize, armed: usize,
}

/// A prelinked batch's install on the owner, in batch order, where `publish_prelinked_fused`
/// does not take it (`fused_publish_ok`): publish_prelinked_slot per slot, the copies' finish,
/// the hot twins, then the tier records.
unsafe fn publish_prelinked_serial(up: *mut Unit, batch: crate::cache::PrelinkBatch, mut copy_batch: PrelinkCopyBatch,
    notes: &mut Vec<u32>, gandalf: bool, now_unix_ns: u64, order_open: bool, perf: bool, trace: bool, flags: crate::jit::PublishFlags) -> SerialTimes {
    let u = &mut *up;
    let t0 = wall_ns();
    let mut counted = Vec::with_capacity(batch.slots.len());
    let mut hot_twins = Vec::new();
    let mut pending_order = 0;
    let _slots = crate::zone_alloc::slots();
    for s in batch.slots {
        if s.o3 && matches!(*u.fns[s.id as usize].key(), FnKey::Plain(_)) { hot_twins.push(s.id); }
        if gandalf && s.kind == Some(crate::cache::KeyKind::Inst) { notes.push(s.id); }
        if s.counted() { counted.push((s.id, s.at)); }
        let inlined = &batch.inlined_pool[s.inlined.0 as usize..s.inlined.1 as usize];
        let kept = &batch.kept_pool[s.kept.0 as usize..s.kept.1 as usize];
        publish_prelinked_slot(u, s, inlined, kept, &mut copy_batch, now_unix_ns, &mut pending_order, order_open, perf, trace, flags);
    }
    let t_publish = wall_ns();
    copy_batch.finish(u);
    drop(_slots);
    let t_copies = wall_ns();
    if pending_order != 0 { ORDER_PRESENT_LEN.store(pending_order, Ordering::Relaxed); }
    // A twin's base may come later in the same image.
    let twins = hot_twins.len();
    for t in hot_twins { twin_stored_at_startup(u, t); }
    let t_notes = wall_ns();
    u.arm_counters(&counted);
    crate::zone_alloc::kept_with(|| PRELINKED_AHEAD.lock().unwrap_or_else(|e| e.into_inner()).extend(counted.iter().map(|a| a.0)));
    SerialTimes { publish: t_publish - t0, copies: t_copies - t_publish, twins: t_notes - t_copies, arm: wall_ns() - t_notes, twins_n: twins, armed: counted.len() }
}

/// `twin_stored(up, t, true)` for a hot twin the startup image installed. Until the startup
/// releases the bases, twin_stored only queues the twin for `release_base`, which calls it again;
/// its stored-entry check (the base's slot key, which can digest a whole file: 12 ms on the
/// startup path for one twin) is left to that call. The checks before it are the same.
pub(crate) unsafe fn twin_stored_at_startup(up: *mut Unit, t: u32) {
    {
        let mut g = BASE.lock().unwrap_or_else(|e| e.into_inner());
        if !g.released {
            let u = &*up;
            if let FnKey::Plain(b) = *u.fns[t as usize].key() {
                if (b as usize) < u.fns.len() && !u.fns[b as usize].is_compiled() {
                    crate::zone_alloc::kept_with(|| g.twins.push((up as usize, t, true)));
                }
            }
            return;
        }
    }
    twin_stored(up, t, true);
}

/// The disk cache's startup image (cache.rs prelink): the code of the slots an earlier run of
/// the program installed before its first present, placed and linked as one block before main
/// and installed here -- instead of a key, a lookup, a link and an install per slot on its first
/// call. Slots whose crates changed, whose identities do not resolve or that have code already
/// stay lazy. RELAX_PRELINK=0 turns it off. Returns the slots installed.
pub unsafe fn prelink_startup(up: *mut Unit) -> usize {
    prelink_startup_report(up).prelinked
}

/// Startup cache statistics captured by the owner before it posts borrow-check notes.
#[derive(Default, Clone, Debug)]
pub struct PrelinkReport {
    pub prelinked: usize,
    pub has_startup_image: bool,
    pub image_rewrite: bool,
    pub stats: Option<crate::cache::CacheStats>,
}

/// What `prelink_startup_unit` installed from the startup image.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PrelinkStats {
    /// Slots the startup image installed.
    pub prelinked_slots: usize,
    /// Slots the startup manifest names whose cache entries are gone (a source edit made them
    /// stale): compiled again, by a lazy call or ahead.
    pub missed_slots: usize,
    /// The cache had a startup image and it installed slots.
    pub image_hit: bool,
}

/// The startup prelink of a unit an embedder built (`prelink_startup_report`): with a disk cache
/// attached whose startup manifest still holds, its image's code is installed in one block
/// before any call.
///
/// # Safety
/// `up` is a live unit; called off the owner thread.
pub unsafe fn prelink_startup_unit(up: *mut Unit) -> PrelinkStats {
    let report = prelink_startup_report(up);
    let missed = owner::load(|| (&*up).cache.as_ref().map_or(0, |c| c.manifest_missing));
    PrelinkStats { prelinked_slots: report.prelinked, missed_slots: missed, image_hit: report.has_startup_image && report.prelinked > 0 }
}

/// What `attach_disk_cache` opened.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CacheAttachStats {
    /// Code stores opened, and the entries in their indexes.
    pub code_stores: u64,
    pub index_entries: u64,
    /// The startup manifest of crate `root` is there and names entries of this cache.
    pub manifest_valid: bool,
}

/// Opens the disk cache in folder `root` (`<root>/cache/<crate>-<hex>.rcs`) for unit `up`, as
/// a run's start does, loads the startup manifest recorded for crate `manifest_root`, and
/// attaches it: from here on every install is recorded in it and every first call looks in it.
///
/// # Safety
/// `up` is a live unit; called off the owner thread, before its code runs.
pub unsafe fn attach_disk_cache(up: *mut Unit, root: std::path::PathBuf, manifest_root: u32) -> Result<CacheAttachStats, String> {
    owner::call(owner::Class::Program, || {
        let u = &mut *up;
        let mut c = crate::cache::Cache::open_in_collected_with_manifest(u, crate::cache::Mode::On, root, None, manifest_root)?;
        c.load_manifest(manifest_root);
        Ok(u.attach_startup_cache(c))
    })
}

/// What `record_startup_and_flush` wrote.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CacheFlushStats {
    /// Slots in the startup manifest recorded for the next start.
    pub manifest_slots: usize,
    /// Entries the flush wrote to the stores.
    pub flushed: usize,
}

// The embedded writers take records on the owner and finish I/O on their caller. A writer
// holds EMBEDDED_WRITES from its records to the end of its I/O: a later manifest never
// observes a drained batch before its stores reopen. MANIFEST_STATE covers the cache's
// manifest state: each record step of a writer, and the whole temporary manifest of a
// secondary prelink. A domain's start takes only MANIFEST_STATE, so it never waits for a
// writer's I/O, and a writer's record step gives way while it waits (writer_gives_way).
// Only workers take these locks, EMBEDDED_WRITES first.
static EMBEDDED_WRITES: relax_session::sync::Mutex<()> = relax_session::sync::Mutex::new(());
static MANIFEST_STATE: relax_session::sync::Mutex<()> = relax_session::sync::Mutex::new(());
static STATE_WANTED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

pub(super) fn embedded_writer() -> relax_session::sync::MutexGuard<'static, ()> {
    let _idle = JobIdle::enter();
    EMBEDDED_WRITES.lock().unwrap_or_else(|e| e.into_inner())
}

/// The cache's manifest state for a domain's start (its prelink, its crates' registration).
pub(crate) fn manifest_state() -> relax_session::sync::MutexGuard<'static, ()> {
    let _idle = JobIdle::enter();
    STATE_WANTED.fetch_add(1, Ordering::AcqRel);
    let state = MANIFEST_STATE.lock().unwrap_or_else(|e| e.into_inner());
    STATE_WANTED.fetch_sub(1, Ordering::AcqRel);
    state
}

/// A writer's record step stops for a domain's start that waits for the manifest state, and
/// after the first present for any waiting owner request; it goes on in its next step.
fn writer_gives_way() -> bool {
    STATE_WANTED.load(Ordering::Acquire) != 0 || FIRST_PRESENT.load(Ordering::Acquire) && owner::request_waiting()
}

/// How long a record step of an embedded writer runs at least before it gives way. A step that
/// gave way starts again with what it could not keep, so the next one runs twice as long: the
/// record ends however often the owner is asked for something else.
const RECORD_STEP: std::time::Duration = std::time::Duration::from_millis(2);

/// Runs an embedded writer's `record` in steps on the owner. A step returns None when it gave way,
/// which it does once the check it is handed holds.
unsafe fn record_in_steps<R>(up: *mut Unit, mut record: impl FnMut(&mut Unit, &dyn Fn() -> bool) -> Result<Option<R>, String>) -> Result<R, String> {
    let begun = std::time::Instant::now();
    let (mut least, mut steps, mut longest) = (RECORD_STEP, 0, std::time::Duration::ZERO);
    loop {
        let done = with_manifest_records(up, |u| {
            let since = std::time::Instant::now();
            let done = record(u, &|| since.elapsed() >= least && writer_gives_way());
            longest = longest.max(since.elapsed());
            done
        })?;
        steps += 1;
        if let Some(done) = done {
            if begun.elapsed().as_secs() != 0 {
                eprintln!("relax: recorded the startup in {steps} steps, {} ms, the longest step {} ms", begun.elapsed().as_millis(), longest.as_millis());
            }
            return Ok(done);
        }
        least *= 2;
        resume_manifest(up);
    }
}

/// A writer's step on the cache's manifest state: the record backlog drains first, without
/// the state, so a waiting domain start waits for one step at most.
unsafe fn with_manifest_records<R>(up: *mut Unit, finish: impl FnOnce(&mut Unit) -> R) -> R {
    with_cache_records(up, |_| ());
    let _state = {
        let _idle = JobIdle::enter();
        MANIFEST_STATE.lock().unwrap_or_else(|e| e.into_inner())
    };
    with_cache_records(up, finish)
}

pub(crate) struct BootSlots<T = u32> {
    pub main: T,
    pub lang: Option<T>,
    pub ctors: Vec<T>,
}

impl BootSlots {
    pub(crate) fn entries(&self) -> impl Iterator<Item = u32> + '_ {
        self.ctors.iter().copied().chain(self.lang).chain([self.main])
    }

    pub(crate) fn resolve(u: &mut Unit, root: u32) -> Result<Self, String> {
        let def = crate::run::find_main(&u.prog, root).ok_or("root has no main function")?;
        let main = u.fn_id(FnKey::Inst(def, vec![]));
        let lang = crate::run::lang_start_slot(u, def).map_err(|e| format!("unresolved lang start: {e}"))?;
        if u.cache_target_only && u.session.options.check_target != crate::options::CheckTarget::Host {
            return Ok(Self { main, lang, ctors: Self::linux_ctors(u, root)? });
        }
        let tables = crate::sections::constructors(u, root).map_err(|e| format!("unresolved constructors: {e}"))?;
        let ctors = tables.into_iter().map(|(def, a)| u.thunk_slot(a).ok_or_else(|| format!("constructor {def:?} is not a slot")))
            .collect::<Result<_, _>>()?;
        Ok(Self { main, lang, ctors })
    }

    // The host's constructor walker selects Mach-O, COFF or ELF at build
    // time. A target session always reads ELF initializer relocations. Any
    // sections from the provided libraries already belong to the resident.
    fn linux_ctors(u: &mut Unit, root: u32) -> Result<Vec<u32>, String> {
        use crate::syms::SymKind;
        let mut linked = vec![false; u.prog.crates.len()];
        let mut todo = vec![root];
        while let Some(k) = todo.pop() {
            let c = &u.prog.crates[k as usize];
            if c.proc_macro || std::mem::replace(&mut linked[k as usize], true) { continue; }
            todo.extend(c.deps.iter().map(|d| d.1));
        }
        for &(k, _) in &u.provided { linked[k as usize] = false; }
        let mut tables = Vec::new();
        for &d in &crate::sections::section_statics(&u.prog).1 {
            if !linked[u.prog.def(d).krate as usize] { continue; }
            let Some((name, None)) = u.section_place(d) else { continue };
            let order = match name.as_str() {
                ".preinit_array" => (0, 0),
                ".init_array" => (2, 0),
                _ if name.starts_with(".fini_array") || name.starts_with(".ctors") || name.starts_with(".dtors") =>
                    return Err(format!("unsupported target startup section {name}")),
                _ => match name.strip_prefix(".init_array.").and_then(|n| n.parse::<u32>().ok()) {
                    Some(n) => (1, n),
                    None => continue,
                },
            };
            tables.push((order, d));
        }
        tables.sort_unstable();
        let mut slots = Vec::new();
        for (_, d) in tables {
            let invalid = || format!("invalid target constructor table {d:?}");
            let ty = u.tcx.const_ty(&u.prog, d).ok_or_else(invalid)?;
            let element = match u.tcx.tys.kind(ty) { TyKind::Array(t, _) => *t, _ => ty };
            if !matches!(u.tcx.tys.kind(element), TyKind::FnPtr(ps, ..) if u.tcx.tys.list(*ps).is_empty()) {
                return Err(invalid());
            }
            if u.static_addr(d) == 0 {
                return Err(format!("could not evaluate {}: {:?}", u.prog.def_path(d), u.errors.last()));
            }
            let initial = u.snapshot_static_initial(d).and_then(|a| u.syms.data_at(a)).ok_or_else(invalid)?;
            let Some(SymKind::Data(i)) = u.syms.kind(initial.id) else { return Err(invalid()) };
            let words = crate::syms::obj_pointer_words(u, i).ok_or_else(invalid)?;
            if words.len() * 8 != u.layout_of(ty).size as usize { return Err(invalid()); }
            for (_, sym) in words {
                let Some(SymKind::Thunk(id)) = u.syms.kind(sym.id) else { return Err(invalid()) };
                slots.push(id);
            }
        }
        Ok(slots)
    }

    fn include_in_startup(&self, order: &mut Vec<u32>, present: &mut usize) -> bool {
        let mut missing: crate::fxhash::HashSet<_> = self.ctors.iter().copied().chain([self.main]).chain(self.lang).collect();
        for id in &order[..*present] {
            if missing.remove(id) && missing.is_empty() { return false; }
        }
        // Move late installs into the startup prefix. A slot absent from the install
        // trace (e.g. precompiled code) also belongs there when boot calls it directly.
        order.retain(|id| !missing.contains(id));
        let at = *present;
        *present += missing.len();
        let extra = self.ctors.iter().copied().chain([self.main]).chain(self.lang).filter(|id| missing.remove(id));
        order.splice(at..at, extra);
        true
    }
}

impl Unit {
    /// Previously observed calls, before any unobserved reachable bodies.
    pub fn observed_startup(&self) -> &[u32] {
        &self.start_order[..self.observed_startup_len.min(self.start_order.len())]
    }

    pub(crate) fn attach_startup_cache(&mut self, c: crate::cache::Cache) -> CacheAttachStats {
        let stats = CacheAttachStats { code_stores: c.stats.code_stores, index_entries: c.stats.index_entries, manifest_valid: c.startup_manifest_valid() };
        CODE_CACHE_EMPTY.store(c.stats.code_stores == 0, Ordering::Relaxed);
        self.set_cache(c);
        stats
    }

    /// An embedded app can have callbacks reached through host code alone. Preserve
    /// their observed order, then add the primary walk without absorbing child apps.
    pub(crate) fn primary_image_order(&self, present: usize) -> (Vec<u32>, usize) {
        let present = present.min(self.start_order.len());
        // A base borrowing a twin's body has no separate install event. Keep
        // its identity for verified callers and host callbacks using its thunk.
        let roots = self.start_order[..present].iter().chain(&self.primary_reached).copied();
        let mut borrowed = roots.clone().filter_map(|id| match *self.fns[id as usize].key() {
            FnKey::Plain(b) if self.fns[b as usize].is_borrowed() => Some(b),
            _ => None,
        }).peekable();
        if self.primary_reached.is_empty() && borrowed.peek().is_none() {
            return (self.start_order.clone(), present);
        }
        let mut order = Vec::with_capacity(self.start_order.len().max(self.primary_reached.len()));
        let mut seen = vec![false; self.fns.len()];
        let mut first = |&id: &u32| !std::mem::replace(&mut seen[id as usize], true);
        order.extend(roots.chain(borrowed).filter(&mut first));
        let count = order.len();
        order.extend(self.start_order[present..].iter().copied().filter(first));
        (order, count)
    }

    fn materialize_startup(&mut self, order: &[u32], cursor: &mut usize, primary: bool) -> Result<bool, String> {
        while *cursor < order.len() {
            let id = order[*cursor];
            let f = &self.fns[id as usize];
            let recover = f.is_borrowed() || f.alias_of().is_some() && matches!(*f.key(), FnKey::Glue(GLUE_DROP, _));
            if recover {
                crate::cache::Cache::materialize_startup_slot(self, id, primary)?;
            }
            *cursor += 1;
            if (recover || *cursor % 256 == 0) && writer_gives_way() {
                return Ok(false);
            }
        }
        Ok(true)
    }

    // The cache opener identifies the selected binary even when a host only
    // knows its package directory, which can contain several binary targets.
    pub(crate) fn primary_startup_root(&self, fallback: u32) -> Result<u32, String> {
        let c = self.cache.as_ref().ok_or("no disk cache attached")?;
        if fallback as usize >= self.prog.crates.len() { return Err(format!("invalid root crate {fallback}")); }
        let root = c.boot_root.unwrap_or(fallback);
        if root as usize >= self.prog.crates.len() { return Err(format!("invalid root crate {root}")); }
        Ok(root)
    }
}

/// Whether the code window has room to build apps nobody has opened: what is left is half as much
/// again as `Unit::code_lean` keeps. Their code is never freed, and the apps that are opened, the
/// rebuilds of hot code and live edits take theirs from the same window.
///
/// # Safety
/// `up` is a live unit.
pub unsafe fn prewarm_code_room(up: *mut Unit) -> bool {
    let u = &*up;
    let first = u.first_room();
    !u.lean_now() && u.code_end.saturating_sub(u.code_next.load(Ordering::Relaxed)) >= first + first / 2
}

/// Include the native startup calls and observed callbacks as roots of the
/// primary reachability walk. Resolving their identities requires the front
/// only while preparing the cache.
///
/// # Safety
/// The embedded unit must be live and hydrated. Call off the owner.
pub unsafe fn primary_prewarm_roots(up: *mut Unit, main: u32) -> Result<Vec<u32>, String> {
    owner::call(owner::Class::Program, || {
        let u = &mut *up;
        if main as usize >= u.fns.len() { return Err("unknown primary entry".into()); }
        let FnKey::Inst(def, _) = *u.fns[main as usize].key() else { return Err("invalid primary entry".into()) };
        let root = u.primary_startup_root(u.prog.def(def).krate)?;
        let boot = BootSlots::resolve(u, root)?;
        let mut roots = vec![main];
        if main != boot.main { roots.push(boot.main); }
        roots.extend(boot.lang);
        roots.extend(boot.ctors);
        roots.extend_from_slice(u.observed_startup());
        Ok(roots)
    })
}

/// Keep the completed graph for the first seal and subsequent tier refreshes.
/// A stopped or failed walk must never replace it. Returns the graph it
/// replaces, which the caller restores when the walk's seal is refused.
///
/// # Safety
/// The unit must be live and the slots from a successful walk of this unit.
pub unsafe fn retain_primary_prewarm(up: *mut Unit, reached: Vec<u32>) -> Vec<u32> {
    owner::call(owner::Class::Program, || std::mem::replace(&mut (*up).primary_reached, reached))
}

/// Embedded hosts don't have the command-line run monitor. Drain their backlog in
/// bounded owner turns, taking the write plan in the last turn so an install can't
/// slip between the drain and the manifest. The caller keeps the unit alive.
pub(crate) unsafe fn with_cache_records<R>(up: *mut Unit, finish: impl FnOnce(&mut Unit) -> R) -> R {
    cache_record_batches(up, CacheDrain::Load, finish)
}

/// Drain a resident's deferred builds in background turns. The final turn
/// takes the snapshot before another caller can install a new body.
///
/// # Safety
/// Call off the owner with a live, pinned unit until the last turn returns.
pub(crate) unsafe fn with_background_cache_records<R>(up: *mut Unit, finish: impl FnOnce(&mut Unit) -> R) -> R {
    debug_assert!(!owner::is_owner());
    cache_record_batches(up, CacheDrain::Background, finish)
}

/// Drain the records already queued for a delta. Concurrent tier and
/// speculative installs belong to a future burst.
///
/// # Safety
/// Keep the unit pinned and call off-owner until the last turn returns.
pub(crate) unsafe fn drain_pool_records(up: *mut Unit) {
    debug_assert!(!owner::is_owner());
    cache_record_batches(up, CacheDrain::Queued(None), |_| ())
}

enum CacheDrain { Load, Background, Queued(Option<u64>) }

unsafe fn cache_record_batches<R>(up: *mut Unit, mut drain: CacheDrain, finish: impl FnOnce(&mut Unit) -> R) -> R {
    let background = !matches!(drain, CacheDrain::Load);
    let mut finish = Some(finish);
    // A background caller can run the encoders itself even with just
    // one core. The owner must never wait for the encoding workers.
    let width = (!owner::is_owner()).then(crate::unit_cache::worker_cores).filter(|&n| background || n > 1);
    loop {
        let _job = width.map(|_| compile_job());
        let mut batch = width.map(crate::cache::pool_record::Batch::new);
        let step = || {
            // SAFETY: the caller pins this unit across all owner turns.
            let u = &mut *up;
            let end = match &mut drain {
                CacheDrain::Queued(tail) => u.queued_record_end(tail),
                _ => usize::MAX,
            };
            // Only a complete drain may finish the deferred constants.
            let more = if end < u.pending_cache_records.len() {
                u.record_cache_through(end, RECORD_BATCH_NS, true, batch.as_mut())
            } else {
                u.flush_cache_batch(RECORD_BATCH_NS, batch.as_mut())
            };
            if more { return None; }
            Some(finish.take().unwrap()(u))
        };
        let done = if background { owner::call(owner::Class::Background, step) } else { owner::load(step) };
        if let Some(result) = done { return result; }
        if let Some(batch) = batch { batch.run(); }
    }
}

/// Embedded hosts have no run monitor to reclaim the walk's scratch state. Hand
/// each batch back off the owner so a UI request waits for at most one step.
/// False means a reader, new work or a cache clear deferred part of the sweep. Retry when quiet.
///
/// # Safety
/// `up` is the live, hydrated runtime unit. Call off the owner thread.
pub unsafe fn reclaim_for_prewarm(up: *mut Unit) -> bool {
    reclaim_compiler(up, false)
}

/// Only an offline producer with every worker joined can keep the
/// collection pinned and reuse its generic checks across waves.
pub(super) unsafe fn reclaim_compiler(up: *mut Unit, keep_front: bool) -> bool {
    debug_assert!(!owner::is_owner());
    // The sweep drains queued records into the cache.
    let Some(_cache) = crate::cache::clear_gate().try_work() else { return false };
    // Leave room for the immutable image. Keep the inputs of real jobs,
    // without retaining speculative inline trees.
    let Some(mut sweep) = owner::call(owner::Class::Background, || {
        let u = &*up;
        // The tier queue and in-flight pins belong to the primary unit.
        if u.aux || u.keep_compile_state || !u.prog.session.runtime.settle_drop { return None; }
        if u.cache_target_only {
            // The unlinked backends own their RIR and have joined. Visit the
            // checked bodies from this wave without rescanning every prior
            // slot for installed code and active tier queues.
            return Some(SettleSweep { drops: take_completed_drops(), bodies: u.bodies.keys().copied().collect(),
                phase: SWEEP_BODIES, ..Default::default() });
        }
        Some(SettleSweep::default())
    }) else { return true };
    let _active = SettleSweepGuard::enter();
    loop {
        let done = owner::call(owner::Class::Background, || sweep.step(up, SETTLE_STEP));
        sweep.drops.release();
        if done { break; }
    }
    // Drain only the initial backlog. New installs need the type side until encoding.
    cache_record_batches(up, CacheDrain::Queued(None), |u| {
        if u.cache_target_only {
            if let Some(cache) = &mut u.cache { cache.retire_target_keys(); }
        }
    });
    let mut retired = Vec::new();
    let complete = reclaim_front(|| {
        // The wait can pump publishes. Borrow the unit and check the queue
        // only after it ends, with the owner and the front both exclusive.
        let u = &mut *up;
        if !u.pending_cache_records.is_empty() { return false; }
        // An unlinked walk joins every worker before retiring a wave.
        // Release speculative checks so their query values are unpinned.
        if u.cache_target_only {
            u.front.retire_memos();
            u.lay.retire_precompile_closure_history(&u.prog);
        }
        if keep_front {
            debug_assert!(u.cache_target_only);
            u.tcx.precompile_wave_checkpoint(crate::check::check_solver_cap_bytes());
            // Keep checked generic bodies across waves. The next
            // frontier starts with an empty goal cache.
            retired.push(u.tcx.retire_solver_cache());
        }
        // SAFETY: on the owner under an exclusive front. Free the
        // detached name-resolution tables back on the writer thread.
        unsafe { u.prog.detach_caches(&mut retired); }
        if !keep_front {
            u.tcx.retire_settled();
            u.tcx.retire_extra_memos();
        }
        true
    });
    drop(retired);
    if !keep_front { crate::memstat::release_unused_heap_pages(); }
    complete && !sweep.drops.front_pending
}

/// Advertise the writer while its request queues so overlapping background
/// checks yield. The owner pumps readers' questions and yields to UI demand.
fn reclaim_front(retire: impl FnOnce() -> bool) -> bool {
    let give_way = || owner::main_waiting() || owner::program_waiting() || crate::run::capture_running()
        || QUIT_SEEN.load(Ordering::Acquire) || crate::preempt::is_stopped();
    if give_way() { return false; }
    let _waiting = crate::preempt::WriterWaiting::new();
    owner::call_within(owner::Class::Background, 50, || {
        if give_way() { return false; }
        let Some(_front) = front_write_unless(50, &give_way) else { return false };
        !give_way() && retire()
    }).unwrap_or(false)
}

// A manifest can yield to a foreground request or to an unindexed spill.
// The embedded writer has no run monitor to reopen the latter for its retry.
unsafe fn resume_manifest(up: *mut Unit) {
    let dir = owner::call(owner::Class::Program, || {
        (&*up).cache.as_ref().map(|cache| cache.dir().to_owned())
    });
    if let Some(dir) = dir { crate::cache::open_written(&dir); }
    std::thread::sleep(std::time::Duration::from_millis(2));
}

/// Writes a flush off the owner, which then reads what was written in place of what it held.
unsafe fn write_flush(up: *mut Unit, write: impl FnOnce() -> Result<usize, String>) -> Result<usize, String> {
    let written = write();
    owner::call(owner::Class::Program, || {
        if let Some(cache) = (*up).cache.as_mut() { cache.adopt_flush(); }
    });
    written
}

/// Records unit `up`'s primary startup manifest (`root` if no boot root was specified) in install
/// order and writes every pending cache entry to the stores.
///
/// # Safety
/// `up` is a live unit with a disk cache attached; called off the owner thread.
pub unsafe fn record_startup_and_flush(up: *mut Unit, root: u32) -> Result<CacheFlushStats, String> {
    record_startup_and_flush_forced(up, root, false)
}

/// Refresh the image even when tier replacements are below the ordinary rewrite threshold.
/// Safety requirements are the same as for `record_startup_and_flush`.
pub unsafe fn record_startup_and_flush_forced(up: *mut Unit, root: u32, force_image: bool) -> Result<CacheFlushStats, String> {
    record_startup_and_flush_with_mode(up, root, force_image, force_image)
}

/// Flushes the startup manifest, optionally forcing an image rewrite even below the small
/// pre-present rewrite threshold while keeping the observed `present` window.
/// Safety requirements are the same as for `record_startup_and_flush`.
pub unsafe fn record_startup_and_flush_with_mode(up: *mut Unit, root: u32, force_image: bool, force_rewrite: bool) -> Result<CacheFlushStats, String> {
    let _writer = embedded_writer();
    let mut startup = None;
    let mut cursor = 0;
    let (manifest_slots, plan) = record_in_steps(up, |u, gives_way| {
        u.fold_linked_copies();
        let root = u.primary_startup_root(root)?;
        let (order, present) = startup.get_or_insert_with(|| {
            // Keep the observed window even after a late upgrade. Only a
            // completed primary walk extends it beyond that window.
            let observed = if force_image {
                ORDER_AT_PRESENT.load(Ordering::Relaxed).max(u.observed_startup_len)
            } else { u.start_order.len() };
            u.observed_startup_len = observed.min(u.start_order.len());
            let (mut order, mut present) = u.primary_image_order(u.observed_startup_len);
            // A library or an unsupported entry can still persist its ordinary
            // code cache. The snapshot writer reports why it cannot seal one.
            let added = BootSlots::resolve(u, root).is_ok_and(|slots| slots.include_in_startup(&mut order, &mut present));
            if added || force_image || force_rewrite {
                if let Some(c) = u.cache.as_mut() { c.force_image_rebuild(); }
            }
            (order, present)
        });
        if !u.materialize_startup(&order[..*present], &mut cursor, true)? { return Ok(None); }
        let Some(mut c) = u.cache.take() else { return Err("no disk cache is attached".to_string()) };
        let recorded = c.record_manifest(u, root, order, *present, gives_way);
        if !recorded {
            u.cache = Some(c);
            return Ok(None);
        }
        let plan = c.take_manifest_flush();
        u.cache = Some(c);
        Ok(Some((order.len(), plan)))
    })?;
    Ok(CacheFlushStats { manifest_slots, flushed: write_flush(up, plan)? })
}

/// Records a startup manifest for crate `root` covering the explicit slot list `slots` (for
/// example, a pre-warmed app's reached O3 slots) and flushes every pending cache entry to the
/// stores without disturbing the primary booted app's startup manifest state when `root` differs.
///
/// # Safety
/// `up` is a live unit with a disk cache attached; called off the owner thread.
pub unsafe fn record_slots_manifest_and_flush(up: *mut Unit, root: u32, slots: &[u32]) -> Result<CacheFlushStats, String> {
    let _writer = embedded_writer();
    let mut order: Vec<u32> = Vec::with_capacity(slots.len());
    let mut seen = crate::fxhash::HashSet::default();
    seen.reserve(slots.len());
    for &id in slots {
        if seen.insert(id) {
            order.push(id);
        }
    }
    let mut cursor = 0;
    let (manifest_slots, plan) = record_in_steps(up, |u, gives_way| {
        u.fold_linked_copies();
        if !u.materialize_startup(&order, &mut cursor, false)? { return Ok(None); }
        let Some(mut c) = u.cache.take() else { return Err("no disk cache is attached".to_string()) };
        if !c.covers_crate(root) {
            u.cache = Some(c);
            return Err(format!("crate {root} is not registered in the disk cache"));
        }
        let secondary = c.manifest_root().is_some_and(|r| r != root);
        let saved = secondary.then(|| c.take_manifest_state());
        c.force_image_rebuild();
        let recorded = c.record_manifest(u, root, &order, order.len(), gives_way);
        if let Some(saved) = saved {
            c.restore_manifest_state(saved);
        }
        if !recorded {
            u.cache = Some(c);
            return Ok(None);
        }
        let plan = c.take_manifest_flush();
        u.cache = Some(c);
        Ok(Some((order.len(), plan)))
    })?;
    Ok(CacheFlushStats { manifest_slots, flushed: write_flush(up, plan)? })
}

/// Loads crate `root`'s recorded startup manifest (if present in the attached disk cache) and
/// prelinks any uncompiled slots into unit `up` without disturbing already-compiled slots or
/// the primary booted app's manifest state.
///
/// # Safety
/// `up` is a live unit; called off the owner thread.
pub unsafe fn prelink_crate_startup(up: *mut Unit, root: u32) -> PrelinkStats {
    if up.is_null() {
        return PrelinkStats::default();
    }
    let _state = manifest_state();
    let snapshot = owner::load(|| {
        let c = (*up).cache.as_mut()?;
        if !c.covers_crate(root) { return None; }
        Some((c.get(), front_epoch(), patch_epoch(), c.manifest_read(root)?))
    });
    let Some((cache, front, patch, read)) = snapshot else { return PrelinkStats::default() };
    let Some(install) = read.load() else { return PrelinkStats::default() };
    let prepared = owner::load(|| {
        let c = (*up).cache.as_mut()?;
        if c.get() != cache || front_epoch() != front || patch_epoch() != patch { return None; }
        let secondary = c.manifest_root().is_some_and(|r| r != root);
        let saved = secondary.then(|| c.take_manifest_state());
        install(c);
        if !c.startup_manifest_valid() {
            if let Some(saved) = saved { c.restore_manifest_state(saved); }
            return None;
        }
        Some(saved)
    });
    let Some(saved) = prepared else { return PrelinkStats::default() };
    let stats = prelink_startup_unit(up);
    if let Some(saved) = saved {
        owner::load(|| {
            if let Some(c) = (&mut *up).cache.as_mut() {
                c.restore_manifest_state(saved);
            }
        });
    }
    stats
}

pub(crate) fn snapshot_foreign_addr(name: &str) -> Option<u64> {
    if name.as_bytes().contains(&0) { return None; }
    lookup_interposer(name).or_else(|| loader_symbol(name.as_bytes()).map(|p| p as u64))
        .or_else(|| crate::run::native_definition(name)).or_else(|| process_symbol(name))
}

/// Number of pre-present image slots with a tier replacement, including records
/// already queued by the tier workers when the owner handles this call. The unit must be live.
pub unsafe fn startup_tier_upgrades(up: *mut Unit) -> usize {
    with_cache_records(up, |u| {
        u.cache.as_ref().map_or(0, |c| c.startup_tier_upgrades())
    })
}

pub fn tier_queue_busy() -> bool {
    let s = crate::postframe::live_snapshot();
    s.o3_queued != 0 || s.o3_active != 0
}

/// What unit `up`'s next flush writes of its app's store in the code pool. None: its flushes write
/// only the cache's own stores.
///
/// # Safety
/// `up` is a live unit; called off the owner thread.
pub unsafe fn pool_write(up: *mut Unit) -> Option<crate::cache::pool_live::StoreWrite> {
    owner::call(owner::Class::Program, || (&*up).cache.as_ref()?.store_write())
}

/// Writes every pending cache entry of unit `up` to the stores (no manifest).
///
/// # Safety
/// `up` is a live unit; called off the owner thread.
pub unsafe fn flush_disk_cache(up: *mut Unit) -> Result<usize, String> {
    let _writer = embedded_writer();
    let flush = with_manifest_records(up, |u| u.cache.as_mut().map(|c| c.take_live_flush()));
    flush.map_or(Ok(0), |write| write_flush(up, write))
}

pub unsafe fn prelink_startup_report(up: *mut Unit) -> PrelinkReport {
    // (--check-first: every slot passes the borrow checker before its first code, cached or not)
    let enabled = !CHECK_FIRST.load(Ordering::Relaxed)
        && !std::env::var_os("RELAX_PRELINK").is_some_and(|v| v == "0");
    let source = if enabled {
        owner::load(|| {
            let c = (&*up).cache.as_ref()?;
            if c.mode == crate::cache::Mode::Verify || !c.prelinkable_startup_image() { return None; }
            c.prelink_source()
        })
    } else { None };
    let mut boot = Vec::new();
    let prelink = source.map(|source| source.decode(&mut boot));
    let (report, notes) = owner::load(|| {
        let mut n = 0;
        let mut notes = Vec::new();
        let valid = enabled && (&*up).cache.as_ref().is_some_and(|c| c.mode != crate::cache::Mode::Verify && c.prelinkable_startup_image());
        if valid { PRELINKED_ORDER[0].store((&*up).start_order.len(), Ordering::Relaxed); }
        if let Some(prelink) = prelink.filter(|_| valid) {
            let options = (&*up).prog.session.clone().options.clone();
            let gandalf = crate::borrowck::lazy::gandalf_enabled(&options);
            n = prelink(&mut *up, &mut |u, mut batch| {
                let orig_len = batch.slots.len();
                batch.slots.retain(|s| !u.fns[s.id as usize].is_compiled());
                if batch.slots.is_empty() { return; }
                let t_start = wall_ns();
                // Reachability may read the tables. Finish it before taking the write lock.
                if RT_ANY.load(Ordering::Acquire) {
                    for s in &batch.slots {
                        let _as = code_as(image_code_kind(s));
                        realtime_installed(u, s.id, batch.refs_of(s), std::panic::Location::caller());
                    }
                }
                let t_rt = wall_ns();
                u.code.write().unwrap_or_else(|e| e.into_inner())
                    .install_prelinked_batch(&batch, orig_len == batch.slots.len(), &u.fns);
                let t_index = wall_ns();
                let count = batch.slots.len();
                // The entire block is indexed before any table word can point into it.
                crate::zone_alloc::kept_with(|| u.start_order.reserve(batch.slots.len()));
                let now_unix_ns = Unit::first_code_timestamp();
                let order_open = !FIRST_PRESENT.load(Ordering::Acquire) || wall_ns() < ORDER_UNTIL_NS.load(Ordering::Relaxed);
                let perf = perf_map_on();
                let trace = crate::cache::trace_on();
                let copy_batch = PrelinkCopyBatch::new(u);
                let flags = crate::jit::PublishFlags::of(u);
                if fused_publish_ok(u, &batch.slots, perf, trace, flags) {
                    let up = u as *mut Unit;
                    let ft = publish_prelinked_fused(up, &mut batch, copy_batch, &mut notes, gandalf, now_unix_ns, order_open);
                    if crate::run::VERBOSE.load(Ordering::Relaxed) && std::env::var_os("RELAX_BOOT_TRACE").is_some() {
                        let ms = |a: u64, b: u64| b.saturating_sub(a) as f64 / 1e6;
                        eprintln!("relax cache: prelink install of {} slots (fused): real-time {:.1} ms, code index {:.1} ms, serial notes {:.1} ms (slots {:.1}, copies {:.1}), publish {:.1} ms, hot twins {} {:.1} ms, armed {}",
                            count, ms(t_start, t_rt), ms(t_rt, t_index), ft.serial as f64 / 1e6, ft.serial_parts[0] as f64 / 1e6, ft.serial_parts[1] as f64 / 1e6, ft.publish as f64 / 1e6,
                            ft.twins_n, ft.twins as f64 / 1e6, ft.armed);
                    }
                    return;
                }
                let st = publish_prelinked_serial(u, batch, copy_batch, &mut notes, gandalf, now_unix_ns, order_open, perf, trace, flags);
                if crate::run::VERBOSE.load(Ordering::Relaxed) && std::env::var_os("RELAX_BOOT_TRACE").is_some() {
                    let ms = |a: u64, b: u64| b.saturating_sub(a) as f64 / 1e6;
                    let ns = |d: u64| d as f64 / 1e6;
                    eprintln!("relax cache: prelink install of {} slots: real-time {:.1} ms, code index {:.1} ms, publish {:.1} ms, copies {:.1} ms, hot twins {} {:.1} ms, arm {} {:.1} ms",
                        count, ms(t_start, t_rt), ms(t_rt, t_index), ns(st.publish), ns(st.copies),
                        st.twins_n, ns(st.twins), st.armed, ns(st.arm));
                }
            });
        }
        if valid { PRELINKED_ORDER[1].store((&*up).start_order.len(), Ordering::Relaxed); }
        let (has_startup_image, image_rewrite, stats) = (&*up).cache.as_ref()
            .map_or((false, false, None), |c| (c.has_startup_image(), c.image_rewrite(), Some(c.stats.clone())));
        (PrelinkReport { prelinked: n, has_startup_image, image_rewrite, stats }, notes)
    });
    // the background borrow checker learns of them after the start (each note computes a
    // verdict key: per slot work the start does not wait for)
    if !notes.is_empty() {
        struct P(*mut Unit);
        unsafe impl Send for P {}
        let p = P(up);
        { let _k = crate::zone_alloc::kept();
        let _ = crate::run_threads::spawn("run-prelink-notes", move || { let _z = crate::zone_alloc::compiler_thread();
            let p = p;
            let up = p.0;
            set_worker(true);
            while startup_phase() || !FIRST_PRESENT.load(Ordering::Acquire) && wall_ns() < ORDER_UNTIL_NS.load(Ordering::Relaxed) {
                if SPEC_STOP.load(Ordering::SeqCst) {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            for chunk in notes.chunks(256) {
                if SPEC_STOP.load(Ordering::SeqCst) {
                    return;
                }
                owner::publish(|| {
                    for &id in chunk {
                        (&mut *up).note_first_borrowck(id, None);
                    }
                });
            }
        });
        }
    }
    report
}

// ------------------------------------------------------------ pipelined lazy compile
//
// A slot's compile has a front end (type check, lower, the inline candidates' RIR) that needs
// the unit lock, and a back end (inlining, optimisation, code generation) that works on a
// snapshot (`Prep`) and needs no lock. compile_split runs the back end unlocked, so other
// threads' front ends overlap it.
//
// Speculation: when a slot gets code, its direct callees that remain calls are queued
// (depth 1; their callees depth 2, up to RELAX_SPEC_DEPTH). Worker threads build them with
// compile_split, taking the lock only while nobody waits for it (lock_bg), and keep the
// code in `FnEntry::spec`. The first call installs it (compile_slot_locked). A call that
// meets a build still in flight waits for it instead of building twice. Code built ahead
// and never called is the waste (RELAX_COMPILE_REPORT column `spec`: 1 unused, 2 used).

pub enum Split {
    Installed(u64),
    Spec,
    Failed(String),
    /// a live patch landed while the back end ran: build again
    Restart,
}

/// The program presented a frame (`relax_first_present`): it is an app, never a batch program.
pub(crate) fn presented() -> bool {
    FIRST_PRESENT.load(Ordering::Acquire)
}

/// Whether the program was taken for a batch program (`batch_program`), or never presents a frame
/// (startup_main of a test harness or a program without the platform): no first present will come.
pub(crate) fn past_startup_headless() -> bool {
    HEADLESS.load(Ordering::Acquire)
}

/// Past startup: the first present, or the main of a headless program. Tier-up (O3 burst workers, O2
/// full builds, prebuilt callees) and the cheapest-code rule for lazy compiles follow it.
pub(crate) fn past_startup() -> bool {
    FIRST_PRESENT.load(Ordering::Acquire) || HEADLESS.load(Ordering::Acquire)
}

pub(crate) fn live_needs_present(needs_present: bool) {
    LIVE_NEEDS_PRESENT.store(needs_present, Ordering::Release);
}

/// A program that links makepad_platform takes live edits only after its first present, or once it
/// is a batch program; the quiet release of a headless start (startup_main) admits them only for
/// other programs.
pub(crate) fn live_startup_done() -> bool {
    FIRST_PRESENT.load(Ordering::Acquire)
        || LIVE_STARTUP_DONE.load(Ordering::Acquire) && !LIVE_NEEDS_PRESENT.load(Ordering::Acquire)
}

pub fn prelinked_start() {
    PRELINKED_START.store(true, Ordering::Release);
}

/// The watcher takes edits (reload.rs). Its gate holds them for the startup's speed only, not
/// for correctness: a patch is correct beside the program's compiles (a build whose snapshot
/// predates a patch is dropped, PATCH_EPOCH; installs hold the unit lock), as a live test
/// session's edits from its first moment show. Past the startup (live_startup_done: the first
/// present, or a cold start's 2 s of quiet) it is open; a program that takes edits without a
/// present opens it at once on a warm start, whose startup image is installed, while no demand
/// compile is in flight or queued for the owner (a cold start has no such event: it keeps the
/// quiet).
pub(crate) fn live_edits_open() -> bool {
    live_startup_done()
        || PRELINKED_START.load(Ordering::Acquire)
            && HEADLESS.load(Ordering::Acquire)
            && !LIVE_NEEDS_PRESENT.load(Ordering::Acquire)
            && DEMAND_COMPILES.load(Ordering::SeqCst) == 0
}

/// A program that never presents (no makepad_platform, or a batch program) reached the point a
/// present marks for an app: its startup went quiet (live_startup_done). Its warm record (crate
/// records and front graph, then the collected program: run.rs's mid-run writer) is written from
/// here, on the writers' threads, as an app's is after its first present, not only at its exit.
pub(super) fn headless_started() {
    if !FIRST_PRESENT.load(Ordering::Acquire) && live_startup_done() {
        let _ = QUIET_START_NS.compare_exchange(0, wall_ns().max(1), Ordering::AcqRel, Ordering::Relaxed);
        crate::store::note_checks("by the start's end");
        // A live test session's start ends at its first pass, whose first_test_pass_done wakes the
        // startup thread here while it starts the same write: one cause, one name, whichever of
        // the two writes them.
        crate::cache::start_deferred_front(if FIRST_TEST_PASS.load(Ordering::Acquire) { "the first test pass" } else { "a quiet start" });
    }
}

/// The program's start ended: its first present, or a program that never presents went quiet.
pub(crate) fn started() -> bool {
    FIRST_PRESENT.load(Ordering::Acquire) || QUIET_START_NS.load(Ordering::Acquire) != 0
}

/// The startup manifest's window has closed (run.rs's mid-run writer records it from here): the
/// start ended and the installs of its first seconds are in (ORDER_UNTIL_NS). A live test session's
/// window closes at its first pass (first_test_pass_done), as an app's at its first present: its
/// quiet start can come in a quiet stretch of its tests, and a manifest recorded there missed what
/// the rest of the pass ran (40503 slots of a cold pass's 69285, 11-19).
pub(crate) fn manifest_window_closed() -> bool {
    started()
        && wall_ns() >= ORDER_UNTIL_NS.load(Ordering::Relaxed)
        && (!LIVE_TESTS.load(Ordering::Acquire) || FIRST_TEST_PASS.load(Ordering::Acquire))
}

pub(crate) fn open_manifest_window() {
    // A one-shot harness records through the last test. quit_mark closes the window.
    let until = if test_harness_mode() { u64::MAX } else { wall_ns() + 5_000_000_000 };
    ORDER_UNTIL_NS.store(until, Ordering::Relaxed);
}

pub(crate) fn close_manifest_window() {
    ORDER_UNTIL_NS.fetch_min(wall_ns(), Ordering::Relaxed);
}

pub(crate) fn live_tests_session(on: bool) {
    LIVE_TESTS.store(on, Ordering::Release);
}

/// When the program's start ended (wall_ns): its first present, or a program that never presents
/// went quiet (QUIET_START_NS); 0 before.
pub(crate) fn started_ns() -> u64 {
    match FIRST_PRESENT_NS.load(Ordering::Acquire) {
        0 => QUIET_START_NS.load(Ordering::Acquire),
        p => p,
    }
}

/// A program that has not presented and made no demand compile for this long is headless:
/// its startup phase ends (startup_main).
pub(super) const STARTUP_QUIET_NS: u64 = 2_000_000_000;

/// The demand (foreground) compiles' last sign of progress: whether one runs now, and the ns since
/// the last one finished or the open stretch of them began, whichever is later (first_frame: a
/// start that is still compiling is not hung).
pub(crate) fn demand_compile_age() -> (bool, u64) {
    let running = DEMAND_COMPILES.load(Ordering::SeqCst) != 0;
    let last = DEMAND_LAST.load(Ordering::SeqCst).max(if running { DEMAND_SINCE.load(Ordering::SeqCst) } else { 0 });
    (running, wall_ns().saturating_sub(last))
}

/// What is left (ns) of the quiet that counts from `from` (a `wall_ns`): 0 once no demand compile
/// has run for STARTUP_QUIET_NS, nor main waited for the JIT's own work before its program (MainHeld).
pub(crate) fn quiet_left(from: u64) -> u64 {
    let held = MAIN_HELD.load(Ordering::SeqCst);
    if DEMAND_COMPILES.load(Ordering::SeqCst) != 0 || held == u64::MAX {
        return STARTUP_QUIET_NS;
    }
    STARTUP_QUIET_NS.saturating_sub(wall_ns().saturating_sub(DEMAND_LAST.load(Ordering::SeqCst).max(from).max(held)))
}

/// Main waits for the JIT's own work before its program runs: no quiet start counts meanwhile,
/// and the quiet counts from the wait's end. A live test session went quiet 2 s into its cold
/// 20 s dependency check, before its test ran: its startup manifest was recorded empty, and the
/// session, ended by a signal as sessions are, never wrote another, so the next session started
/// with no manifest to prelink (11-19).
pub(crate) struct MainHeld;

impl MainHeld {
    pub(crate) fn new() -> Self {
        MAIN_HELD.store(u64::MAX, Ordering::SeqCst);
        MainHeld
    }
}

impl Drop for MainHeld {
    fn drop(&mut self) {
        MAIN_HELD.store(wall_ns(), Ordering::SeqCst);
    }
}

/// A live test session's first pass is done (harness_live::complete), its present: the boot's
/// deferred records are written from here when no demand compile is in flight, as an app's are
/// after its first present. A session ends by a signal, which no exit writer survives, and its
/// quiet start (headless_started) came only once it had sat idle long enough. With a compile
/// still in flight the start's end (headless_started, which this wakes at once) writes them. Its
/// start ends here too (startup_main), and its startup manifest's window closes
/// (manifest_window_closed): the manifest is recorded now, as an
/// app's is after its first frame, not 2 s of idle later (a session stopped in between left the
/// next one no warm start). A large app's cold session's is on disk 2.1-2.7 s after its verdict (the mid
/// writer's next pass, its record and the spill after it).
pub(crate) fn first_test_pass_done() {
    if DEMAND_COMPILES.load(Ordering::SeqCst) == 0 {
        crate::cache::start_deferred_front("the first test pass");
    }
    close_manifest_window();
    FIRST_TEST_PASS.store(true, Ordering::Release);
    startup_wake();
}

/// The program links the platform and its main went quiet without starting an app
/// (first_frame::watch_app): a batch program. No present will come: it tiers as a program without
/// the platform does, and takes live edits as one.
pub(crate) fn batch_program() {
    HEADLESS.store(true, Ordering::Release);
    live_needs_present(false);
    realtime_resume_urgent();
    tier_wake_all();
    headless_started();
}

pub fn begin_startup_phase() {
    if std::env::var("RELAX_STARTUP_PHASE").map_or(true, |v| v != "0") {
        STARTUP_PHASE.store(1, Ordering::Release);
    }
}

pub(super) fn startup_phase() -> bool {
    STARTUP_PHASE.load(Ordering::Acquire) == 1
}

/// Only the live primary front shares the program's empty store and owner const drain.
pub(super) fn cold_start_front(f: &FrontShared) -> bool {
    if !startup_phase() || past_startup() || !CODE_CACHE_EMPTY.load(Ordering::Relaxed)
        || !pipelined() || f.linked_start.load(Ordering::Relaxed) { return false; }
    let up = f.unit.load(Ordering::Acquire);
    !up.is_null() && up == SPEC_UNIT.load(Ordering::Acquire)
}

/// A build for a program thread (not a speculative or tier-up worker's) past startup (the first
/// present, or a headless program's main).
/// Its lazy compiles are built as the startup's are (baseline code, no inline candidates but Relax
/// core's tiniest; hot code tiers up as startup code does): the cheapest code that runs, so a
/// first call -- a cold load's burst, or code a warm launch never ran before -- costs the least
/// wait (JITLOOP-B: the warm start hides such compiles, it does not chase them to zero).
pub(super) fn ahead_foreground() -> bool {
    let class = if owner::is_owner() { owner::serving().0 } else { owner::Class::Program };
    past_startup() && class == owner::Class::Program && !IS_WORKER.try_with(|w| w.get()).unwrap_or(false)
}

/// O3 waits for the startup's release: a headless program's never does (startup_main).
pub(super) fn startup_holds_tier1() -> bool {
    matches!(STARTUP_PHASE.load(Ordering::Acquire), 1 | 2) && !HEADLESS.load(Ordering::Acquire)
}

/// Whether the program has presented its first frame (the boot screen goes away then).
pub fn first_present_seen() -> bool { FIRST_PRESENT.load(Ordering::Acquire) }

/// A GUI embedder that guarantees a present can hold startup past the normal quiet period.
pub fn set_startup_awaits_present(wait: bool) {
    STARTUP_AWAITS_PRESENT.store(wait, Ordering::Release);
}

/// RELAX_SOLVER_WORK_TRACE in a run that never presents a frame: the counts at its end.
pub(crate) fn solver_work_report_at_exit() {
    if !FIRST_PRESENT.load(Ordering::Acquire) {
        crate::solver_work::report();
        relax_types::next_solver::search_graph::goal_hist_report();
    }
}

/// The program enters `app_main!`'s entry (platform): it is an app, whose first frame has a
/// deadline from here.
pub extern "C" fn relax_app_main() {
    crate::jit::host_boundary("relax_app_main", crate::first_frame::app_started)
}

/// The platform's first-present report to a launcher (`--report-to`), written by the loader: 1
/// when it wrote the lines (the platform then skips its own write), 0 when the platform is to
/// report as it always did (`run::report_present`). Called before `relax_first_present`, on the
/// presenting thread; it compiles nothing and asks the owner for nothing.
pub extern "C" fn relax_report_present() -> u32 {
    crate::jit::host_boundary("relax_report_present", || crate::run::report_present() as u32)
}

/// Notify the loader that the application or its embedder presented a frame.
pub extern "C" fn relax_first_present() {
    crate::jit::host_boundary("relax_first_present", move || {
        crate::domain::first_present();
        if !FIRST_PRESENT.swap(true, Ordering::AcqRel) {
            FIRST_PRESENT_NS.store(wall_ns(), Ordering::Release);
            queue::mark_present();
            crate::first_frame::presented();
            if EXEC_CHECK.load(Ordering::Relaxed) {
                exec_check_now("first frame");
            }
            crate::store::note_checks("by the start's end");
            // the queue holds O3 until the present
            tier_wake_all();
            for i in 0..8 { AHEAD_AT_PRESENT[i].store(AHEAD_STATS[i].load(Ordering::Relaxed), Ordering::Relaxed); }
            owner::pure_mark_present();
            if crate::run::VERBOSE.load(Ordering::Relaxed) {
                eprintln!("{}", crate::postframe::before_present_line(wall_ns().saturating_sub(crate::run::main_start_wall())));
            }
            startup_spec_report();
            crate::solver_work::report();
            relax_types::next_solver::search_graph::goal_hist_report();
            relax_codegen::exec_census::first_present();
            crate::tcx::Tcx::report_declaration_counters();
            if profile_path().is_some() { crate::exec_profile::first_present(); }
            // the startup manifest's window ends 1 s after the first present at the latest, so the
            // run's warm record is written soon after it (run.rs), not 5 s after main
            if !test_harness_mode() {
                ORDER_UNTIL_NS.fetch_min(wall_ns() + 1_000_000_000, Ordering::Relaxed);
            }
            crate::tui::finish(true);
            crate::tui::print_slowest();
            relax_codegen::fncost::mark("first present");
            queue::wake();
            realtime_resume_urgent();
            relax_codegen::warm::first_present();
            // the boot's crate records and front graph (cold front end: queued, not written, at load)
            crate::cache::start_deferred_front("the first present");
            if let Some(t) = STARTUP_THREAD.get() {
                t.unpark();
            }
            if let Some(t) = crate::first_frame::THREAD.get() { t.unpark(); }
            relax_codegen::exec_census::report();
            if profile_path().is_some() { crate::exec_profile::report(true); }
        }
    })
}

/// Deferred cache records that make a drain due (records_due).
pub(super) const RECORD_DUE: usize = 8;

/// A record batch's publish ends after this long, or as soon as a program thread asks the owner,
/// always after one record. A publish is not interrupted, so a program thread's next request waits
/// for the record that is encoding; the owner serves it between two batches. (A count of 8 records
/// assumed ~10 us each: a cold launch's records average ~25 us and one body's took 59-100 ms,
/// 11-19.)
pub(crate) const RECORD_BATCH_NS: u64 = 500_000;

/// Releases speculation, O1 inline candidates and O3 at the first present, never on wall
/// time (a large app needs 40-58 s from main to present; a clock released speculation in the middle
/// of startup, and main then waited seconds on the unit lock behind speculative builds). A
/// program that never presents (`presents` false: a test harness, a program without
/// makepad-platform) tiers up from its main on as an app past its first present (past_startup,
/// startup_holds_tier1): a busy cold test, bench or CLI tool held O3 for as long as it kept compiling.
/// Speculation stays lean: it is released, for any program that does not present, once its demand
/// compiles have been quiet for STARTUP_QUIET_NS. No unit pointer is retained: an exiting program
/// can retire its unit while this thread sleeps.
pub fn startup_main(presents: bool) {
    let main_at = wall_ns();
    if !presents {
        HEADLESS.store(true, Ordering::Release);
    }
    let release = move || {
        makepad_cpu_budget::set_thread_class(makepad_cpu_budget::BACKGROUND);
        let _ = STARTUP_THREAD.set(std::thread::current());
        crate::run_threads::on_end(startup_wake);
        while !FIRST_PRESENT.load(Ordering::Acquire) && !FIRST_TEST_PASS.load(Ordering::Acquire) {
            if crate::run_threads::ending() {
                STARTUP_PHASE.store(0, Ordering::Release);
                return;
            }
            if presents && STARTUP_AWAITS_PRESENT.load(Ordering::Acquire) {
                std::thread::park_timeout(std::time::Duration::from_millis(100));
                continue;
            }
            let left = quiet_left(main_at);
            // the live-edit gate (live_startup_done) waits for a present on its own: a
            // platform program that never presents (a headless bench, a hidden tool) still
            // releases speculation and O3 on quiet
            if left == 0 {
                break;
            }
            std::thread::park_timeout(std::time::Duration::from_nanos(left.max(50_000_000)));
        }
        // Clone the gate while the owner guards the runtime unit's lifetime.
        // Waiting on the release thread must leave the owner free to attach.
        if crate::run_threads::ending() {
            STARTUP_PHASE.store(0, Ordering::Release);
            return;
        }
        let gate = owner::publish(|| unsafe {
            startup_unit().as_ref().filter(|u| !u.hydrate.is_ready()).map(|u| u.hydrate.clone())
        });
        // The start settled whether or not a deferred front ever attaches: the run's monitor
        // arms its restored bodies now. Only the release below needs the front.
        LIVE_STARTUP_DONE.store(true, Ordering::Release);
        if gate.is_some_and(|gate| gate.wait(crate::run_threads::ending).is_err()) || crate::run_threads::ending() {
            STARTUP_PHASE.store(0, Ordering::Release);
            return;
        }
        headless_started();
        if !startup_phase() { return; }
        relax_codegen::fncost::mark(if FIRST_PRESENT.load(Ordering::Acquire) {
            "startup released: present"
        } else {
            "startup released: quiet"
        });
        relax_codegen::exec_census::startup_release(FIRST_PRESENT.load(Ordering::Acquire));
        STARTUP_PHASE.store(2, Ordering::Release);
        queue::wake();
        set_worker(true);
        // the cache entries of the installs made before the present; nothing of the unit is kept
        // in between
        drain_records_bounded();
        {
            let _job = compile_job();
            owner::publish(|| {
                let up = SPEC_UNIT.load(Ordering::Acquire);
                if !SPEC_STOP.load(Ordering::SeqCst) && !up.is_null() {
                    unsafe {
                        release_base(up);
                    }
                }
            });
        }
        STARTUP_PHASE.store(3, Ordering::Release);
        tier_wake_all();
        STARTUP_PHASE.store(0, Ordering::Release);
    };
    let _k = crate::zone_alloc::kept();
    if crate::run_threads::spawn("run-startup", release).is_err() {
        // Resource exhaustion must not leave a headless process gated forever.
        STARTUP_PHASE.store(0, Ordering::Release);
    }
}

fn startup_unit() -> *mut Unit {
    let up = SPEC_UNIT.load(Ordering::Acquire);
    if up.is_null() { cur_unit() } else { up }
}

/// A run's end: the startup thread stops waiting for a present.
pub(super) fn startup_wake() {
    if let Some(t) = STARTUP_THREAD.get() { t.unpark(); }
}

/// How many slots of the start order the startup image prelinked (prelink_startup_report).
pub(crate) fn prelinked_order_len() -> usize {
    let lo = PRELINKED_ORDER[0].load(Ordering::Relaxed);
    let hi = PRELINKED_ORDER[1].load(Ordering::Relaxed);
    hi.saturating_sub(lo)
}

pub(crate) fn test_harness_mode() -> bool {
    crate::run::TEST_HARNESS_MODE.load(Ordering::Relaxed)
}

/// A one-shot suite tiers up from main while its cold demand compiles still run ahead.
pub fn startup_test() {
    crate::run::TEST_HARNESS_MODE.store(true, Ordering::Relaxed);
    startup_main(false);
}

pub fn enable_pipelining(options: &crate::options::Options) {
    PIPELINE.store(options.spec, Ordering::SeqCst);
}

pub(super) fn pipelined() -> bool {
    PIPELINE.load(Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reclaim_waits_for_a_reader_and_retires_exclusively() {
        isolated_test!(reclaim_waits_for_a_reader_and_retires_exclusively);
        owner::start();
        let reader = front_read("reclaim test");
        std::thread::scope(|scope| {
            let writer = scope.spawn(|| reclaim_front(|| {
                assert!(owner::is_owner());
                assert!(FRONT_RW.try_read().is_err());
                true
            }));
            while !crate::preempt::writer_waiting() && !writer.is_finished() { std::thread::yield_now(); }
            drop(reader);
            assert!(writer.join().unwrap());
        });
        assert!(!crate::preempt::writer_waiting());
    }

    #[test]
    fn reclaim_defers_a_busy_front_and_can_retry() {
        isolated_test!(reclaim_defers_a_busy_front_and_can_retry);
        owner::start();
        let reader = front_read("reader waiting on the requester");
        assert!(!reclaim_front(|| panic!("retired during a read")));
        assert!(!crate::preempt::writer_waiting());
        drop(reader);
        assert!(!reclaim_front(|| false), "a new install still needs its memos");
        assert!(reclaim_front(|| true));
    }

    #[test]
    fn reclaim_defers_to_a_cache_clear() {
        isolated_test!(reclaim_defers_to_a_cache_clear);
        let (mut u, _) = crate::jit::tests::unit_of("reclaim_clear", "#![no_std] pub fn leaf() {}", &["leaf"], false);
        let up = &mut *u as *mut Unit;
        let clear = crate::cache::clear_gate().begin_clear().unwrap();
        // SAFETY: the test owns the live unit and calls off the owner thread.
        assert!(!unsafe { reclaim_for_prewarm(up) });
        drop(clear);
        // SAFETY: as above.
        assert!(unsafe { reclaim_for_prewarm(up) });
        assert!(crate::cache::clear_gate().begin_clear().is_some(), "a sweep that ended holds nothing");
    }

    #[test]
    fn boot_slots_move_into_the_present_prefix_once() {
        let slots = BootSlots { main: 400, lang: Some(901), ctors: vec![30, 30, 60] };
        let mut order = vec![2, 30, 4, 9, 901, 7];
        let mut present = 3;
        assert!(slots.include_in_startup(&mut order, &mut present));
        assert_eq!(&order[..present], &[2, 30, 4, 60, 400, 901]);
        assert_eq!(&order[present..], &[9, 7]);
        assert!(!slots.include_in_startup(&mut order, &mut present));
    }

    #[test]
    fn startup_awaits_present_suppresses_quiet_release_until_first_present() {
        isolated_test!(startup_awaits_present_suppresses_quiet_release_until_first_present);
        use std::time::{Duration, Instant};
        owner::start();
        begin_startup_phase();
        set_startup_awaits_present(true);
        startup_main(true);
        std::thread::sleep(Duration::from_millis(2550));
        assert!(STARTUP_THREAD.get().is_some(), "startup worker did not start");
        assert_eq!(DEMAND_COMPILES.load(Ordering::Acquire), 0);
        assert_eq!(STARTUP_PHASE.load(Ordering::Acquire), 1, "quiet released GUI startup");
        relax_first_present();
        let deadline = Instant::now() + Duration::from_secs(1);
        while STARTUP_PHASE.load(Ordering::Acquire) != 0 {
            assert!(Instant::now() < deadline, "present did not release startup");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(LIVE_STARTUP_DONE.load(Ordering::Acquire));
    }

    /// The two-phase fused publish (workers arm reading entries only, then write their own
    /// shares) installs a batch as the owner's serial path does: 1,100 closures first, then
    /// their 1,100 parents (a third marked `#[relax(O2)]`), so each closure's arming reads a
    /// parent's entry from another worker's share. Entries, slot words, tier records, the
    /// slots armed ahead (PRELINKED_AHEAD), the start order, the borrow-check notes
    /// and the copy hosts (`inlined_into`) agree, position by position. (Addresses are compared
    /// from each slot's own stub: the two units' slot tables differ.)
    #[test]
    fn publish_prelinked_fused_two_phase_matches_serial_with_closure_parents() {
        isolated_test!(publish_prelinked_fused_two_phase_matches_serial_with_closure_parents);
        use crate::cache::{KeyKind, PrelinkBatch, PrelinkedSlot};
        crate::borrowck::lazy::disable_gandalf();
        const N: usize = 1100;
        let mut src = String::from("#![no_std]\n");
        for i in 0..N {
            if i % 3 == 0 { src.push_str("#[relax(O2)] "); }
            src.push_str(&format!("pub fn p{i}() -> u32 {{ let c = || {i}u32; c() }}\n"));
        }
        let names: Vec<String> = (0..N).map(|i| format!("p{i}")).collect();
        let names: Vec<&str> = names.iter().map(|s| s.as_str()).collect();
        #[derive(Debug, PartialEq)]
        struct Seen {
            // per position: code - stub, code_len, compiled, version, borrowed, copy hosts (positions)
            entries: Vec<(u64, u32, bool, u32, bool, Vec<usize>)>,
            kept_users: Vec<Vec<usize>>,
            // per position: record code - stub, state, bytes
            tiers: Vec<(u64, u64, u64)>,
            ahead: Vec<usize>,
            code_bytes: u64,
            order: Vec<usize>,
            notes: Vec<usize>,
        }
        let run = |tag: &str, fused: bool| -> Seen {
            let (mut u, parents) = crate::jit::tests::unit_of(tag, &src, &names, true);
            queue::stop_workers(std::time::Duration::from_secs(1));
            owner::call(owner::Class::Program, || unsafe {
                let closures: Vec<u32> = parents.iter().map(|&p| {
                    let FnKey::Inst(d, _) = u.fns[p as usize].key().clone() else { unreachable!("p{p} is an Inst") };
                    let e = crate::program::closure_exprs(&u.prog, d)[0];
                    u.fn_id(FnKey::Closure(u.prog.def(d).file, e, p))
                }).collect();
                let mut batch = PrelinkBatch::default();
                let twin = u.plain_twin(parents[0]);
                let mut order: Vec<(u32, bool, usize)> = closures.iter().enumerate().map(|(i, &c)| (c, true, i))
                    .chain(parents.iter().enumerate().map(|(i, &p)| (p, false, i))).collect();
                order.push((twin, false, 0));
                for &(id, closure, i) in &order {
                    // a parent took its closure in; every fifth closure a parent 500 further on
                    let from = batch.inlined_pool.len() as u32;
                    if !closure { batch.inlined_pool.push(closures[i]); } else if i % 5 == 0 { batch.inlined_pool.push(parents[(i + 500) % N]); }
                    batch.inlined_pool.extend([parents[(i + 701) % N], closures[(i + 401) % N]]);
                    if !closure && i % 5 == 0 { batch.inlined_pool.push(twin); }
                    let o3 = !closure && id != twin && i % 16 == 0;
                    let kept = batch.kept_pool.len() as u32;
                    if o3 { batch.kept_pool.push(closures[(i + 1) % N]); }
                    batch.slots.push(PrelinkedSlot {
                        id, at: u.slots.stub(id) + 4, len: 16 + (i % 7) as u32, trailer: &[], part_trailer: None, trailer_crc32: None, part_trailer_crc32: None, pc: PcMap::default(),
                        refs_meta: crate::jit::RefsMeta::EMPTY, inlined: (from, batch.inlined_pool.len() as u32), kept: (kept, batch.kept_pool.len() as u32),
                        o3, o2: !o3 && i % 5 == 1, base: i % 4 == 2,
                        kind: Some(if closure { KeyKind::Closure } else if id == twin { KeyKind::Twin } else { KeyKind::Inst }),
                        digest: None,
                    });
                }
                let pos: crate::fxhash::HashMap<u32, usize> = order.iter().enumerate().map(|(k, o)| (o.0, k)).collect();
                let up: *mut Unit = &mut *u;
                let flags = crate::jit::PublishFlags::of(&u);
                assert!(u.tier1.is_some(), "tier-up on: the fused path arms tier records");
                assert_eq!(fused_publish_ok(&u, &batch.slots, false, false, flags), true, "a batch of {} distinct slots takes the fused path", 2 * N);
                let copies = PrelinkCopyBatch::new(&u);
                let ahead0 = std::mem::take(&mut *PRELINKED_AHEAD.lock().unwrap_or_else(|e| e.into_inner()));
                let (bytes0, order0) = (u.stats.code_bytes, u.start_order.len());
                let mut notes = Vec::new();
                let now = Unit::first_code_timestamp();
                if fused {
                    publish_prelinked_fused(up, &mut batch, copies, &mut notes, true, now, true);
                } else {
                    publish_prelinked_serial(up, batch, copies, &mut notes, true, now, true, false, false, flags);
                }
                let ahead = std::mem::replace(&mut *PRELINKED_AHEAD.lock().unwrap_or_else(|e| e.into_inner()), ahead0);
                let u = &*up;
                let mut seen = Seen {
                    entries: Vec::new(), tiers: Vec::new(), kept_users: Vec::new(),
                    ahead: ahead.iter().map(|id| pos[id]).collect(),
                    code_bytes: u.stats.code_bytes - bytes0,
                    order: u.start_order[order0..].iter().map(|id| pos[id]).collect(),
                    notes: notes.iter().map(|id| pos[id]).collect(),
                };
                seen.ahead.sort_unstable();
                for &(id, ..) in &order {
                    let (f, stub0) = (&u.fns[id as usize], u.slots.stub(id));
                    let hosts = u.copies_of(id).iter().map(|h| pos[h]).collect();
                    seen.kept_users.push(u.kept_users.get(&id).into_iter().flatten().map(|h| pos[h]).collect());
                    seen.entries.push((f.code.wrapping_sub(stub0), f.code_len, f.is_compiled(), f.version, f.is_borrowed(), hosts));
                    let rec = tier_rec(&u.slots, id);
                    let (code, state, bits) = ((*rec.add(1)).load(Ordering::Acquire),
                        (*rec.add(3)).load(Ordering::Acquire), (*rec.add(5)).load(Ordering::Acquire));
                    assert_eq!(slot_word(u, id), f.code, "slot {id}: its word is its code");
                    seen.tiers.push((if code == 0 { 0 } else { code.wrapping_sub(stub0) }, state, bits));
                }
                seen
            })
        };
        let serial = run("fused_vs_serial_a", false);
        let fused = run("fused_vs_serial_b", true);
        assert_eq!(serial.entries.len(), 2 * N + 1, "every parent, closure, and the twin was inspected");
        assert!(serial.tiers.iter().any(|t| t.1 == T_COUNTING), "the batch has tier records that run");
        assert!(serial.entries.iter().any(|e| !e.5.is_empty()), "the batch records copy hosts");
        assert!(!serial.kept_users[1].is_empty(), "the first O3 parent registers its kept closure");
        for k in 0..serial.entries.len() {
            assert_eq!(serial.entries[k], fused.entries[k], "entry at position {k}");
            assert_eq!(serial.tiers[k], fused.tiers[k], "slot word and tier record at position {k}");
            assert_eq!(serial.kept_users[k], fused.kept_users[k], "ordered O3 kept users at position {k}");
        }
        assert_eq!((serial.ahead.len(), serial.code_bytes), (fused.ahead.len(), fused.code_bytes), "counts");
        assert_eq!(serial.ahead, fused.ahead, "PRELINKED_AHEAD");
        assert_eq!(serial.order, fused.order, "the start order");
        assert_eq!(serial.notes, fused.notes, "the borrow-check notes");
    }

    #[test]
    fn manifest_list_roundtrip() {
        use crate::cache::ManifestList;
        let long = vec![7; 4096];
        let mut flat = ManifestList::default();
        for b in [&[][..], &long, &[]] { flat.push(b); }
        assert_eq!(flat.iter().collect::<Vec<_>>(), [&[][..], &long, &[]]);
        assert_eq!(flat.iter_range(1..2).next(), Some(long.as_slice()));
        assert!(flat.get(3).is_none());
    }

    #[test]
    fn startup_test_preserves_startup_phase_and_headless_without_disabling_ahead() {
        isolated_test!(startup_test_preserves_startup_phase_and_headless_without_disabling_ahead);
        let (u, _) = crate::jit::tests::unit_of("test_startup", "#![no_std] pub fn body() {}", &["body"], false);
        let fingerprint = u.prog.session.options.fingerprint();
        let _held = MainHeld::new();
        STARTUP_PHASE.store(1, Ordering::Release);
        startup_test();
        open_manifest_window();
        enable_pipelining(&u.prog.session.options);
        assert!(test_harness_mode() && past_startup() && past_startup_headless());
        assert!(!startup_holds_tier1() && startup_phase() && ahead_phase() && pipelined());
        assert_eq!(ORDER_UNTIL_NS.load(Ordering::Relaxed), u64::MAX);
        assert_eq!(u.prog.session.options.fingerprint(), fingerprint);
        let stayed = crate::run_threads::end_all(std::time::Duration::from_secs(5));
        assert!(stayed.is_empty(), "run-startup stayed alive: {stayed:?}");
        drop(_held);
    }

    #[test]
    fn prelinked_slots_count_calls_with_and_without_a_test_harness() {
        isolated_test!(prelinked_slots_count_calls_with_and_without_a_test_harness);
        crate::borrowck::lazy::disable_gandalf();
        queue::stop_workers(std::time::Duration::from_secs(1));
        let (mut u, ids) = crate::jit::tests::unit_of("suite_prelink",
            "#![no_std] pub fn harness() {} pub fn control() {}", &["harness", "control"], false);
        let _held = MainHeld::new();
        startup_test();
        set_ahead_level(crate::options::AheadLevel::AotMax);
        enable_pipelining(&u.prog.session.options);
        owner::call(owner::Class::Program, || unsafe {
            for (harness, id) in [(true, ids[0]), (false, ids[1])] {
                crate::run::TEST_HARNESS_MODE.store(harness, Ordering::Relaxed);
                let code = u.slots.stub(id);
                u.publish_prelinked_at(id, code, 16, PcMap::default(), 0);
                u.arm_counters(&[(id, code)]);
                assert_eq!((*tier_rec(&u.slots, id).add(3)).load(Ordering::Acquire), T_COUNTING, "harness={harness}");
                assert_eq!(slot_word(&u, id), code);
            }
        });
        let stayed = crate::run_threads::end_all(std::time::Duration::from_secs(5));
        assert!(stayed.is_empty(), "run threads stayed alive: {stayed:?}");
        drop(_held);
        drop(u);
    }

    #[test]
    fn oneshot_test_keeps_manifest_window_open_until_exit() {
        isolated_test!(oneshot_test_keeps_manifest_window_open_until_exit);
        let (mut u, ids) = crate::jit::tests::unit_of("suite_order", "#![no_std] pub fn early() {} pub fn late() {}", &["early", "late"], false);
        let _held = MainHeld::new();
        open_manifest_window();
        assert_ne!(ORDER_UNTIL_NS.load(Ordering::Relaxed), u64::MAX);
        startup_test();
        open_manifest_window();
        order_install(&mut u, ids[0]);
        relax_first_present();
        order_install(&mut u, ids[1]);
        assert_eq!(ORDER_UNTIL_NS.load(Ordering::Relaxed), u64::MAX);
        assert!(!manifest_window_closed());
        assert_eq!(ORDER_PRESENT_LEN.load(Ordering::Relaxed), 2, "the image includes tests after a present");
        close_manifest_window();
        assert!(manifest_window_closed(), "the exit writer must be able to record the suite");
        let stayed = crate::run_threads::end_all(std::time::Duration::from_secs(5));
        assert!(stayed.is_empty(), "run-startup stayed alive: {stayed:?}");
        drop(_held);
    }
}

/// Opens a reload transaction (unit lock held): builds whose snapshots predate it are stale.
pub fn open_patch() {
    PATCH_OPEN.store(true, Ordering::SeqCst);
    bump_patch_epoch();
}

/// Closes the reload transaction (unit lock held), installed or refused: every O3 build that
/// overlapped any part of it is dropped at its install.
pub fn close_patch() {
    if PATCH_OPEN.swap(false, Ordering::SeqCst) {
        bump_patch_epoch();
    }
}

/// The patch epoch: moves on every live edit, rollback and reload (a source text changed).
pub(crate) fn patch_epoch() -> u64 {
    PATCH_EPOCH.load(Ordering::SeqCst)
}

pub fn bump_patch_epoch() {
    PATCH_EPOCH.fetch_add(1, Ordering::SeqCst);
}
