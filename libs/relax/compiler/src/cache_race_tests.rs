use super::*;
use crate::borrowck::lazy::StoredVerdict;
use crate::cache::{Cache, Mode};
use std::sync::{Arc, Barrier};

const SOURCE: &str = r#"
#![no_std]
#[inline(never)]
pub fn callee(a: &mut u32, b: &mut u32) {
    *a = *a + *b;
}
pub fn caller(a: &mut u32, b: &mut u32) {
    let _f = |x: &mut u32, y: &mut u32| callee(x, y);
    callee(a, b);
}
"#;

fn with_cache(tag: &str, test: impl FnOnce(&mut Unit, DefId, u32, u32)) {
    CHECK_FIRST.store(false, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("relax-cache-race-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("lib.rs");
    std::fs::write(&path, SOURCE).unwrap();
    let path = path.to_str().unwrap();
    crate::borrowck::event::set_app_scope(vec![path.to_owned()]);

    let sess = Arc::new(crate::Session::default());
    let mut prog = Program::new(&sess);
    let krate = prog.load_crate("cache_race", path, 2021, crate::cfg::CfgSet::host(&sess, &[]), vec![]).unwrap();
    let def = |name: &str| (0..prog.defs.len() as u32).map(DefId).find(|&d| {
        prog.def(d).krate == krate && prog.def(d).kind == DefKind::Fn && prog.name(d) == name
    }).unwrap();
    let (caller, callee) = (def("caller"), def("callee"));
    let mut tcx = Tcx::new();
    tcx.collect(&prog);
    assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
    let mut u = Unit::new(prog, tcx, krate);
    unsafe { UNIT = &mut *u };
    enable_pipelining(&u.prog.session.options);
    let (caller_id, closure_id) = owner::call(owner::Class::Program, || {
        let caller_id = u.fn_id(FnKey::Inst(caller, vec![]));
        u.fn_id(FnKey::Inst(callee, vec![]));
        let body = crate::typeck::try_codegen_body(&u.prog, &u.tcx, caller, &[]).expect("caller body");
        assert!(body.errors.is_empty(), "{:?}", body.errors);
        let ast = &u.prog.files[body.file as usize].ast;
        let closure = (0..body.expr_ty.len()).map(|i| body.expr_at(i)).find(|&e| {
            ast.has_expr(e) && matches!(ast.expr(e).kind(), crate::ast::ExprKind::Closure(_))
        }).expect("closure in caller");
        let closure_id = u.fn_id(FnKey::Closure(body.file, closure.0, caller_id));

        let root = dir.join("store");
        let epoch = u.tcx.collect_epoch.load(Ordering::SeqCst);
        let mut seed = Cache::open_in(&u, Mode::On, root.clone()).unwrap();
        let key = seed.owner_verdicts(epoch).lookup(&u.prog, caller, epoch).0.expect("owner verdict key");
        seed.record_borrowck(key, StoredVerdict::Clean);
        seed.flush().unwrap();
        drop(seed);
        let cache = Cache::open_in(&u, Mode::On, root).unwrap();
        assert_eq!(cache.owner_verdicts(epoch).lookup(&u.prog, caller, epoch).1, Some(StoredVerdict::Clean));
        u.set_cache(cache);
        (caller_id, closure_id)
    });
    test(&mut u, caller, caller_id, closure_id);
    // Each cache open schedules upkeep that may still write to this directory.
    let stayed = crate::run_threads::end_all(std::time::Duration::from_secs(5));
    assert!(stayed.is_empty(), "cache workers still running: {stayed:?}");
    std::mem::forget(u);
    std::fs::remove_dir_all(dir).unwrap();
}

#[derive(Clone)]
struct LookupBarriers {
    at_lookup: Arc<Barrier>,
    cache_out: Arc<Barrier>,
    reader_done: Arc<Barrier>,
    hook_entered: Arc<AtomicBool>,
}

struct FinishReader<'a>(&'a LookupBarriers);

impl Drop for FinishReader<'_> {
    fn drop(&mut self) {
        // Release the coordinator even if lowering bails or unwinds before the lookup.
        if !self.0.hook_entered.load(Ordering::SeqCst) {
            self.0.at_lookup.wait();
            self.0.cache_out.wait();
        }
        self.0.reader_done.wait();
    }
}

fn lower_with_cache_taken(u: &mut Unit, target: u32) {
    let front = u.front.clone();
    let sync = LookupBarriers {
        at_lookup: Arc::new(Barrier::new(2)),
        cache_out: Arc::new(Barrier::new(2)),
        reader_done: Arc::new(Barrier::new(2)),
        hook_entered: Arc::new(AtomicBool::new(false)),
    };
    let hook_sync = sync.clone();
    *STORED_OWNER_VERDICT_HOOK.lock().unwrap() = Some(Arc::new(move || {
        if !hook_sync.hook_entered.swap(true, Ordering::SeqCst) {
            hook_sync.at_lookup.wait();
            hook_sync.cache_out.wait();
        }
    }));
    let reader_sync = sync.clone();
    let reader_front = front.clone();
    let reader = std::thread::spawn(move || {
        let _finish = FinishReader(&reader_sync);
        assert!(!owner::is_owner());
        prefront_slot(&reader_front, target)
    });
    // The closure path asks the owner for its parent's body before it reaches the hook.
    sync.at_lookup.wait();
    owner::call(owner::Class::Program, || {
        let taken = u.cache.take();
        assert!(u.cache.is_none());
        sync.cache_out.wait();
        sync.reader_done.wait();
        u.cache = taken;
    });
    let made = reader.join();
    *STORED_OWNER_VERDICT_HOOK.lock().unwrap() = None;
    assert!(sync.hook_entered.load(Ordering::SeqCst), "reader missed the stored owner lookup");
    assert!(made.unwrap(), "reader failed to lower the slot");
    let lowered = front.lowered.lock().unwrap();
    let Some(LoweredState::Ready(l)) = lowered.get(&target) else { panic!("expected a ready lowering") };
    assert!(!l.func.plain_calls(), "the stored clean verdict must select verified lowering");
    assert!(!l.callees.iter().any(|k| matches!(k, FnKey::Plain(_))), "verified lowering called a plain twin");
}

#[test]
fn off_owner_lower_ahead_does_not_race_owner_cache_take() {
    isolated_test!(off_owner_lower_ahead_does_not_race_owner_cache_take);
    with_cache("caller", |u, _, caller, _| lower_with_cache_taken(u, caller));
}

#[test]
fn off_owner_prefront_closure_does_not_race_owner_cache_take() {
    isolated_test!(off_owner_prefront_closure_does_not_race_owner_cache_take);
    with_cache("closure", |u, _, _, closure| lower_with_cache_taken(u, closure));
}

#[test]
fn stored_owner_verdict_absent_epoch_returns_none_without_poisoning() {
    isolated_test!(stored_owner_verdict_absent_epoch_returns_none_without_poisoning);
    with_cache("unpublished", |u, caller, _, _| {
        let lookup = |front: &FrontShared, epoch| {
            assert!(!owner::is_owner());
            let r = front_read("stored owner verdict test");
            r.unit_of(front).stored_owner_verdict(caller, epoch)
        };
        let epoch = owner::call(owner::Class::Program, || {
            let epoch = u.tcx.collect_epoch.fetch_add(1, Ordering::SeqCst) + 1;
            let taken = u.cache.take();
            let front = u.front.clone();
            let first = std::thread::scope(|s| s.spawn(|| lookup(&front, epoch)).join());
            u.cache = taken;
            assert_eq!(first.unwrap(), None, "an unpublished epoch has no verdict");
            // With the cache back, a reader still sees only published verdicts.
            let present = std::thread::scope(|s| s.spawn(|| lookup(&front, epoch)).join());
            assert_eq!(present.unwrap(), None, "an unpublished epoch must not fall back to u.cache");
            assert!(!front.owner_verdicts.contains_key(&epoch), "reader published an epoch");
            assert!(!front.stored_owner.contains_key(&(epoch, caller)), "reader memoized an unpublished epoch's miss");
            u.publish_owner_verdicts();
            epoch
        });
        assert_eq!(lookup(&u.front, epoch), Some(StoredVerdict::Clean), "published epoch must see the stored verdict");
    });
}

#[test]
fn owner_verdict_clean_survives_cache_take_and_epoch_bump() {
    isolated_test!(owner_verdict_clean_survives_cache_take_and_epoch_bump);
    with_cache("published", |u, _, caller, _| {
        owner::call(owner::Class::Program, || {
            u.tcx.collect_epoch.fetch_add(1, Ordering::SeqCst);
            u.publish_owner_verdicts();
            let taken = u.cache.take();
            let clean = u.verdict_clean(caller);
            u.cache = taken;
            assert!(clean, "taking the cache lost the published clean verdict");
        });
    });
}


mod pool_publish {
    use crate::cache::pool_gc::{CompactPolicy, GcPolicy};
    use crate::cache::pool_io::{self, PoolLayout};
    use crate::cache::pool_pack::{digest, tests::*, AppChange, MergeBatch, PackGoals, PoolOpError};
    use crate::cache::pool_publish::{PoolBackend, PoolPublisher, Publication, PublishOutcome, PublishRequest};
    use crate::store;
    use relax_pool_wire::{crc32_ieee, GenTuple, NeverCancel, PoolError, PoolFile, PoolFileKind, PoolPublisher as ComparePublish,
        PoolReader, PublishOutcome as Commit, SelectorV2, SourceFence, TierRank};
    use std::sync::{Arc, Barrier};

    impl PoolBackend for MemPool {
        fn compare(&self, expected: Option<&SelectorV2>, source: &SourceFence, _: u64, candidate: &SelectorV2) -> Result<Commit, PoolError> {
            self.compare_publish(expected, source, candidate)
        }
    }

    fn request() -> PublishRequest<'static> {
        PublishRequest { source: SourceFence::default(), overlay_gen: 0, attempts: 4, cancel: &NeverCancel }
    }

    const SWEEP: GcPolicy = GcPolicy { sweep: true, measure_dead: false };

    fn done<T: std::fmt::Debug>(outcome: PublishOutcome<T>) -> T {
        match outcome {
            PublishOutcome::Committed(value) => value,
            other => panic!("pool operation failed: {other:?}"),
        }
    }

    fn add<B: PoolBackend>(pool: &PoolPublisher<B>, app: u32) -> Publication {
        let mut bodies = Bodies::default();
        bodies.add(app, shared_cert(app, 1), TierRank::O1, 900);
        let batch = MergeBatch { apps: vec![install(app, &[app], 1, &[])], functions: bodies.candidates(), data: vec![] };
        done(pool.publish_promotion(request(), &batch, &mut prove_fixture, &small_goals()))
    }

    // A real MKPJCP02 envelope. Deliberately give the sender an unrelated
    // generation number, and make the root and pack span several chunks.
    fn archive(app: u32) -> Vec<u8> {
        let mem = MemPool::default();
        let pool = PoolPublisher::new(mem.clone());
        let mut bodies = Bodies::default();
        let fns: Vec<_> = (100..116).collect();
        for &f in &fns { bodies.add(f, shared_cert(f, 1), TierRank::O1, 900); }
        let batch = MergeBatch { apps: vec![install(app, &fns, 2, &[])], functions: bodies.candidates(), data: vec![] };
        let s = done(pool.publish_promotion(request(), &batch, &mut prove_fixture, &small_goals())).selector;
        let (_, model) = check_closure(&pool);
        let root = model.encode(99).unwrap();
        let mut entries = vec![(1u16, s.current.index_id, Arc::new(root))];
        for id in model.packs.keys() {
            let state = mem.lock();
            let MemFile::Bytes(bytes) = &state.files[&PoolFile { kind: PoolFileKind::Pack, id: *id }] else { unreachable!() };
            entries.push((2, *id, bytes.clone()));
        }
        let mut out = b"MKPJCP02".to_vec();
        let total: u64 = entries.iter().map(|(_, _, bytes)| bytes.len() as u64).sum();
        for v in [2, entries.len() as u64, total, 4096, 99] { out.extend(v.to_le_bytes()); }
        out.extend(s.current.index_id.0);
        out.extend((entries[0].2.len() as u64).to_le_bytes());
        out.extend(digest(&entries[0].2).0);
        out.extend([0; 4]);
        out.extend(crc32_ieee(&out).to_le_bytes());
        for (kind, id, bytes) in &entries {
            out.extend(kind.to_le_bytes());
            out.extend([0; 6]);
            out.extend(id.0);
            out.extend((bytes.len() as u64).to_le_bytes());
            out.extend(digest(bytes).0);
        }
        out.extend(crc32_ieee(&out[112..]).to_le_bytes());
        for (_, _, bytes) in entries {
            for chunk in bytes.chunks(4096) {
                out.extend((chunk.len() as u32).to_le_bytes());
                out.extend(crc32_ieee(chunk).to_le_bytes());
                out.extend(chunk);
            }
        }
        let sha = digest(&out);
        out.extend(b"MKPJCPZ2");
        out.extend(sha.0);
        out
    }

    // The last cancellation point before CAS runs outside the backend lock.
    // Interleave another mount's writers only once the stage contains its root.
    struct AtCommit<'a> {
        mem: &'a MemPool,
        action: std::cell::RefCell<Option<Box<dyn FnOnce() + 'a>>>,
    }

    impl relax_pool_wire::Cancel for AtCommit<'_> {
        fn cancelled(&self) -> bool {
            let staged = self.mem.state.try_lock().is_ok_and(|state| {
                state.stages.values().flatten().any(|file| file.kind == PoolFileKind::Index)
            });
            if staged {
                if let Some(action) = self.action.borrow_mut().take() { action(); }
            }
            false
        }
    }

    #[test]
    fn import_rebases_over_promotion_and_sweep() {
        let bytes = archive(2);
        let mem = MemPool::default();
        let receiver = PoolPublisher::new(mem.clone());
        let other = PoolPublisher::new(mem.clone());
        add(&receiver, 1);
        let reader = receiver.pin_generation().unwrap().unwrap();
        let race = || {
            let barrier = Barrier::new(2);
            std::thread::scope(|s| {
                let collector = s.spawn(|| {
                    barrier.wait();
                    done(other.run_gc_and_compact(request(), &SWEEP, None))
                });
                barrier.wait();
                let mut promoted = Bodies::default();
                promoted.add(1, shared_cert(1, 3), TierRank::O3Baseline, 900);
                let batch = MergeBatch { apps: vec![AppChange::Upgrade { key: key(1) }, install(3, &[1], 1, &[])],
                    functions: promoted.candidates(), data: vec![] };
                let promotion = done(other.publish_promotion(request(), &batch, &mut prove_fixture, &small_goals()));
                assert_eq!(promotion.selector.current.generation, 2);
                let sweep = collector.join().unwrap();
                assert!(sweep.files.staged_orphan_bytes > 0 && sweep.files.removed.is_empty());
            });
        };
        let trigger = AtCommit { mem: &mem, action: std::cell::RefCell::new(Some(Box::new(race))) };
        let imported = done(receiver.publish_import(PublishRequest { cancel: &trigger, ..request() }, &bytes, |index, meta| {
            assert!(meta.is_none());
            index.app(key(2)).map(|_| ())
        }, &mut prove_fixture, &small_goals()));
        assert_eq!((imported.attempts, imported.selector.current.generation), (2, 3));
        let (selector, model) = check_closure(&receiver);
        assert_eq!(selector, imported.selector);
        for id in 1..=3 { assert!(model.apps.contains_key(&key(id))); }
        assert_eq!(model.functions[&(family(1), shared_cert(1, 3))].verdict.rank, TierRank::O3Baseline);
        let swept = done(receiver.run_gc_and_compact(request(), &SWEEP, None));
        assert!(swept.files.reclaimed_bytes > 0 && swept.files.leased_pinned_bytes > 0);
        assert_eq!(mem.lock().leases.len(), 1);
        drop(reader);
        assert!(mem.lock().leases.is_empty());
        assert!(mem.lock().stages.is_empty());
    }

    #[test]
    fn refused_import_and_moved_source_never_select_staged_files() {
        let mut bytes = archive(2);
        let mem = MemPool::default();
        let pool = PoolPublisher::new(mem.clone());
        let before = add(&pool, 1).selector;
        bytes[112] ^= 1;
        assert!(matches!(pool.publish_import(request(), &bytes, |_, _| Ok(()), &mut prove_fixture, &small_goals()),
            PublishOutcome::Failed { error: PoolOpError::Wire(_), committed: None }));
        bytes[112] ^= 1;
        assert!(matches!(pool.publish_import(request(), &bytes, |_, _| Ok(()), &mut |_, _| Ok(false), &small_goals()),
            PublishOutcome::Failed { error: PoolOpError::Wire(_), committed: None }));
        mem.lock().source += 2; // edit, revert
        assert!(matches!(pool.publish_import(request(), &bytes, |_, _| Ok(()), &mut prove_fixture, &small_goals()),
            PublishOutcome::Failed { error: PoolOpError::SourceMoved, committed: None }));
        assert_eq!(check_closure(&pool).0, before);
        assert!(mem.lock().leases.is_empty());
        assert!(mem.lock().stages.is_empty());
        assert!(done(pool.run_gc_and_compact(request(), &SWEEP, None)).files.reclaimed_bytes > 0);
    }

    #[test]
    fn contended_and_failed_writes_release_every_claim() {
        let mem = MemPool::default();
        let pool = PoolPublisher::new(mem.clone());
        let other = PoolPublisher::new(mem.clone());
        add(&pool, 1);
        let trigger = AtCommit { mem: &mem, action: std::cell::RefCell::new(Some(Box::new(|| { add(&other, 2); }))) };
        let req = PublishRequest { attempts: 1, cancel: &trigger, ..request() };
        assert!(matches!(pool.retire_app(req, key(1)), PublishOutcome::Contended { attempts: 1 }));
        assert!(!pool.is_frozen());
        let before = check_closure(&pool).0;
        for cut in [(1, false), (1, true), (2, false)] {
            mem.cut(Some(cut));
            assert!(matches!(pool.retire_app(request(), key(1)), PublishOutcome::Failed { error: PoolOpError::Pool(PoolError::Io), committed: None }));
            assert_eq!(check_closure(&pool).0, before);
            assert!(mem.lock().leases.is_empty());
            assert!(mem.lock().stages.is_empty());
        }
        mem.cut(None);
        assert!(done(pool.run_gc_and_compact(request(), &SWEEP, None)).files.reclaimed_bytes > 0);
        done(pool.retire_app(request(), key(1)));
        assert_eq!(check_closure(&pool).1.apps.keys().copied().collect::<Vec<_>>(), vec![key(2)]);
    }

    #[test]
    fn failed_cleanup_reports_the_committed_compaction() {
        let mem = MemPool::default();
        let pool = PoolPublisher::new(mem.clone());
        let mut initial = Bodies::default();
        for f in 1..=2 { initial.add(f, shared_cert(f, 1), TierRank::O1, 900); }
        let batch = MergeBatch { functions: initial.candidates(), apps: vec![install(1, &[1, 2], 1, &[])], data: vec![] };
        done(pool.publish_promotion(request(), &batch, &mut prove_fixture, &small_goals()));
        let mut upgrade = Bodies::default();
        upgrade.add(2, shared_cert(2, 3), TierRank::O3Baseline, 900);
        let batch = MergeBatch { functions: upgrade.candidates(), apps: vec![AppChange::Upgrade { key: key(1) }], data: vec![] };
        done(pool.publish_promotion(request(), &batch, &mut prove_fixture, &small_goals()));
        mem.cut(Some((4, false))); // new pack, root, selector, then the first orphan
        let policy = CompactPolicy { dead_ratio: (1, 4), goals: small_goals() };
        let outcome = pool.run_gc_and_compact(request(), &SWEEP, Some(&policy));
        let PublishOutcome::Failed { error: PoolOpError::Pool(PoolError::Io), committed: Some(selector) } = outcome else {
            panic!("lost the compaction result: {outcome:?}");
        };
        assert_eq!(selector.current.generation, 3);
        assert_eq!(check_closure(&pool).0, selector);
        assert!(mem.lock().leases.is_empty());
        assert!(mem.lock().stages.is_empty());
        mem.cut(None);
        assert!(done(pool.run_gc_and_compact(request(), &SWEEP, None)).files.reclaimed_bytes > 0);
        assert_eq!(check_closure(&pool).0, selector);
    }

    #[test]
    fn indeterminate_holds_both_durable_possibilities() {
        for swapped in [false, true] {
            let mem = MemPool::default();
            let pool = PoolPublisher::new(mem.clone());
            let old = add(&pool, 1).selector;
            mem.lock().unknown = Some(swapped);
            let PublishOutcome::Indeterminate { expected, candidate } = pool.retire_app(request(), key(1)) else { panic!("expected unknown") };
            assert_eq!(expected, Some(old));
            assert!(pool.is_frozen());
            assert!(matches!(pool.retire_previous(request()), PublishOutcome::Failed { error: PoolOpError::Frozen, committed: None }));
            assert!(matches!(pool.run_gc_and_compact(request(), &SWEEP, Some(&CompactPolicy::default())), PublishOutcome::Failed { error: PoolOpError::Frozen, committed: None }));
            assert_eq!(check_closure(&pool).0, if swapped { candidate } else { old });
            let file = |t: GenTuple| PoolFile { kind: PoolFileKind::Index, id: t.index_id };
            {
                let st = mem.lock();
                assert!(st.leases.values().any(|s| *s == old));
                assert!(st.stages.values().flatten().any(|f| *f == file(candidate.current)));
                assert!(st.files.contains_key(&file(old.current)) && st.files.contains_key(&file(candidate.current)));
            }
            mem.remount();
            let recovered = PoolPublisher::new(mem.clone());
            recovered.verify_mount(&pool, &NeverCancel).unwrap();
            done(recovered.retire_previous(request()));
            done(recovered.run_gc_and_compact(request(), &SWEEP, None));
            let unselected = file(if swapped { old.current } else { candidate.current });
            assert!(mem.has(unselected));
            drop(pool);
            assert!(mem.lock().leases.is_empty());
            assert!(mem.lock().stages.is_empty());
            assert!(done(recovered.run_gc_and_compact(request(), &SWEEP, None)).files.removed.contains(&unselected));
        }
    }

    #[test]
    fn active_apps_above_one_gib_survive_sweep() {
        let mem = MemPool::default();
        let pool = PoolPublisher::new(mem.clone());
        for app in 1..=5 { add(&pool, app); }
        let (s, mut model) = check_closure(&pool);
        let mut state = mem.lock();
        for p in model.packs.values_mut() {
            p.file_len = 300 << 20;
            state.files.insert(PoolFile { kind: PoolFileKind::Pack, id: p.pack_id }, MemFile::Sparse(p.file_len));
        }
        let bytes = model.encode(s.current.generation).unwrap();
        let tuple = GenTuple { root_sha256: digest(&bytes), root_len: bytes.len() as u64, ..s.current };
        state.files.insert(PoolFile { kind: PoolFileKind::Index, id: tuple.index_id }, MemFile::Bytes(Arc::new(bytes)));
        state.selector = Some(SelectorV2::new(tuple, None).unwrap());
        drop(state);
        let gc = done(pool.run_gc_and_compact(request(), &SWEEP, None));
        assert_eq!(gc.files.named_live_bytes, (1500 << 20) + tuple.root_len);
        assert_eq!((gc.files.retained_apps, gc.files.missing_files), (5, 0));
        let lease = pool.pin_generation().unwrap().unwrap();
        let after = read_model(&pool, &lease, tuple);
        assert_eq!(model, after);
        for id in after.packs.keys() { assert!(mem.has(PoolFile { kind: PoolFileKind::Pack, id: *id })); }
    }

    struct Root(std::path::PathBuf);

    impl Root {
        fn new() -> Self {
            Self(std::env::temp_dir().join(format!("relax-pool-{:x}", crate::pack::nonce())))
        }
    }

    impl Drop for Root {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
    }

    #[test]
    fn desktop_cold_lease_detached_handle_and_front_are_independent() {
        let root = Root::new();
        let pool = store::desktop_pool(&root.0).unwrap();
        let front_path = root.0.join("front.rcs");
        store::append(&front_path, vec![crate::pack::NewEntry { key: 1, kind: 1, payload: vec![17; 128] }], false).unwrap();
        let front = Arc::new(store::Store::open(&front_path).unwrap());
        let weak = Arc::downgrade(&front);
        let goals = PackGoals { frame_raw: 1024, pack_raw: 4096, dict: None };
        let mut bodies = Bodies::default();
        for f in 0..8 { bodies.add(f, shared_cert(f, 1), TierRank::O1, 900); }
        let batch = MergeBatch { functions: bodies.candidates(), apps: vec![install(1, &(0..8).collect::<Vec<_>>(), 2, &[])], data: vec![] };
        done(pool.publish_promotion(request(), &batch, &mut prove_fixture, &goals));
        let (_, model) = check_closure(&*pool);
        let id = model.functions[&(family(7), shared_cert(7, 1))].locator.pack_id;
        let file = PoolFile { kind: PoolFileKind::Pack, id };
        let lease = pool.pin_generation().unwrap().unwrap();
        let mut upgrades = Bodies::default();
        for f in 2..8 { upgrades.add(f, shared_cert(f, 3), TierRank::O3Baseline, 800); }
        let batch = MergeBatch { functions: upgrades.candidates(), apps: vec![AppChange::Upgrade { key: key(1) }], data: vec![] };
        done(pool.publish_promotion(request(), &batch, &mut prove_fixture, &goals));
        let gc = done(pool.run_gc_and_compact(request(), &SWEEP, Some(&CompactPolicy { dead_ratio: (1, 4), goals })));
        let p = gc.compaction.unwrap();
        assert!(p.report.packs_retired > 0 && gc.temporary_cow_bytes > p.selector.current.root_len);
        assert!(gc.files.superseded_previous_bytes > 0);
        done(pool.retire_previous(request()));
        let held = done(pool.run_gc_and_compact(request(), &SWEEP, None));
        assert!(held.files.leased_pinned_bytes >= model.packs[&id].file_len);
        assert!(!held.files.removed.contains(&file));
        let mut bytes = vec![0; model.packs[&id].file_len as usize];
        lease.read_at(file, 0, &mut bytes).unwrap();
        assert_eq!(digest(&bytes), model.packs[&id].sha256);
        let handle = pool.pin_file(&lease, file).unwrap();
        drop(lease);
        let swept = done(pool.run_gc_and_compact(request(), &SWEEP, None));
        assert!(swept.files.removed.contains(&file));
        assert_eq!(swept.unlinked_pinned_bytes, bytes.len() as u64);
        let mut copy = vec![0; bytes.len()];
        pool_io::read_exact_at(&handle, 0, &mut copy).unwrap();
        assert_eq!(copy, bytes);
        drop(handle);
        assert_eq!(done(pool.run_gc_and_compact(request(), &SWEEP, None)).unlinked_pinned_bytes, 0);
        assert_eq!(front.get(1).unwrap().1.as_ref(), &[17; 128]);
        drop(front);
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn desktop_uncertainty_survives_reopen_until_verified_recovery() {
        let root = Root::new();
        let layout = PoolLayout::new(&root.0);
        let pool = store::desktop_pool(&root.0).unwrap();
        add(&pool, 1);
        pool_io::cut_after(Some(pool_io::Step::SelectorRename));
        let result = pool.retire_app(request(), key(1));
        pool_io::cut_after(None);
        assert!(matches!(result, PublishOutcome::Indeterminate { .. }));
        drop(pool);
        let again = store::desktop_pool(&root.0).unwrap();
        assert!(again.is_frozen());
        assert!(matches!(again.run_gc_and_compact(request(), &SWEEP, None), PublishOutcome::Failed { error: PoolOpError::Frozen, committed: None }));
        let selector = std::fs::read(layout.selector()).unwrap();
        std::fs::remove_file(layout.selector()).unwrap();
        assert!(store::recover_desktop_pool(&root.0, &NeverCancel).is_err());
        std::fs::write(layout.selector(), b"broken").unwrap();
        assert!(store::recover_desktop_pool(&root.0, &NeverCancel).is_err());
        assert!(again.is_frozen());
        std::fs::write(layout.selector(), selector).unwrap();
        drop(again);
        let recovered = store::recover_desktop_pool(&root.0, &NeverCancel).unwrap();
        assert!(!recovered.is_frozen());
        assert_eq!(std::fs::read_dir(layout.leases()).unwrap().count(), 0);
        assert_eq!(std::fs::read_dir(layout.staging()).unwrap().count(), 0);
        add(&recovered, 2);
    }
}
