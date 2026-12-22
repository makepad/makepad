//! Settling must be invisible to generated O1 code and to later closure rebuilds.
use super::*;

#[test]
fn warm_worthwhile_skips_quiet_warm_restore_and_triggers_on_growth_or_added_crates() {
    use settle_rebuild::{warm_worthwhile_counts, WARM_REBUILD_MIN_BUILDS};
    const MB: u64 = 1024 * 1024;
    assert!(!warm_worthwhile_counts(false, 250, 40 * MB, 38 * MB), "a quiet warm restore skips the rebuild");
    assert!(warm_worthwhile_counts(true, 0, 38 * MB, 38 * MB), "a runtime-added crate needs a new image");
    assert!(warm_worthwhile_counts(false, WARM_REBUILD_MIN_BUILDS, 38 * MB, 38 * MB), "enough fresh builds justify rebuilding");
    assert!(warm_worthwhile_counts(false, 10, 70 * MB, 38 * MB), "32 MiB of live compiler arena growth triggers a rebuild");
    assert!(!warm_worthwhile_counts(false, 10, 70 * MB, 0), "live compiler arena growth needs a first-present measurement");
}

/// Slot-owned allocations must never pin the front-end chunks replaced by a settle rebuild.
#[test]
fn settle_rebuild_segregates_slot_lifetimes() {
    isolated_test!(settle_rebuild_segregates_slot_lifetimes);
    std::env::set_var("RELAX_COMPILER_ARENA", "1");
    std::env::set_var("RELAX_CACHE", "on");
    crate::borrowck::lazy::disable_gandalf();
    let dir = std::env::temp_dir().join(format!("relax-slot-lifetimes-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    crate::dirs::set_relax_dir(dir.join("run"));
    let path = dir.join("lib.rs");
    std::fs::write(dir.join("Cargo.toml"), "[package]\nname = \"slot_lifetimes\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\npath = \"lib.rs\"\n").unwrap();
    let mut source = String::from("#![no_std]\n#[inline(never)] fn identity<T>(x: T) -> T { x }\nfn bad() -> u32 { false }\n");
    // Populate real cold parse/type-check state between slot creations, across many chunks.
    for i in 0..320 {
        source.push_str(&format!("fn slot_{i}(x: u32) -> u32 {{ {} identity::<u32>(x) ^ {i} }}\n", "let _ = x; ".repeat(128)));
    }
    std::fs::write(&path, source).unwrap();
    let mut session = crate::Session::default();
    session.options.ctfe = crate::options::Ctfe::Off;
    session.options.opt = vec!["-inline".into()];
    let session = std::sync::Arc::new(session);
    let cfg = crate::cfg::CfgSet::host(&session, &[]);
    let pre = vec![crate::preload::PreCrate {
        is_bin: false, harness: false,
        name: "slot_lifetimes".into(), root: path.to_string_lossy().into_owned(), edition: 2021,
        cfg: cfg.clone(), deps: vec![], proc_macro: false, image_deps: vec![], image_dep_names: vec![],
    }];
    settle_rebuild::remember_boot(&pre);
    let _compiler = crate::zone_alloc::compiler();
    assert!(crate::zone_alloc::compiler_arena_enabled());
    let mut prog = Program::new(&session);
    prog.record_front = true;
    prog.front_sink = Some(crate::cache::FrontSink::for_dir(&crate::dirs::cache_dir()));
    prog.preload(pre.clone());
    prog.load_crate("slot_lifetimes", path.to_str().unwrap(), 2021, cfg, vec![]).unwrap();
    prog.resolve_imports();
    assert!(prog.errors.is_empty(), "{:?}", prog.errors);
    crate::cache::ColdFront::default().finish_in(&mut prog, crate::dirs::cache_dir());
    let mut tcx = Tcx::new();
    tcx.collect(&prog);
    assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
    let mut u = Unit::new(prog, tcx, 0);
    let up = &mut *u as *mut Unit;
    crate::owner::call(crate::owner::Class::Program, || {
        let cache = crate::cache::Cache::open(&u, crate::cache::Mode::On).unwrap();
        u.cache = Some(Box::new(crate::cache::CacheCell::new(cache)));
        for i in 0..320 {
            let name = format!("slot_{i}");
            let def = u.prog.defs.iter().enumerate().find_map(|(d, _)| {
                (u.prog.name(DefId(d as u32)) == name).then_some(DefId(d as u32))
            }).unwrap();
            let id = u.fn_id(FnKey::Inst(def, vec![]));
            if i < 8 {
                assert!(unsafe { spec_build(up, id) });
                assert!(u.fns[id as usize].meta().spec.is_some(), "real speculative build for {name}");
            } else {
                let (code, map, relocs) = unsafe { compile_fn(up, id) }.unwrap();
                u.install(id, &code, &relocs, map.clone(), 0).unwrap();
                if i % 8 == 0 {
                    u.install(id, &code, &relocs, map, 1).unwrap();
                    u.restore_before(id, 1);
                }
            }
        }
        let bad = u.prog.defs.iter().enumerate().find_map(|(d, _)| {
            (u.prog.name(DefId(d as u32)) == "bad").then_some(DefId(d as u32))
        }).unwrap();
        let id = u.fn_id(FnKey::Inst(bad, vec![]));
        let error = unsafe { compile_fn(up, id) }.expect_err("invalid function must fail");
        unsafe { install_error(up, id, &error) };
    });
    let check_slots = |u: &Unit| {
        let check = |p: *const u8, n: usize, field: &str| {
            if n != 0 {
                let placement = crate::zone_alloc::placement(p);
                assert_ne!(placement, 0, "{field} pins an old compiler chunk");
                assert_eq!(placement, 4, "{field} must be allocated in slots");
            }
        };
        let mut populated = [false; 8];
        for f in u.fns.iter() {
            check((f as *const FnEntry).cast(), 1, "fns chunk");
            if let Some(m) = &f.meta {
                check((&**m as *const crate::jit::FnCompilerMeta).cast(), 1, "compiler state");
                if let Some(b) = &m.build { check((&**b as *const crate::jit::FnBuildState).cast(), 1, "build state"); }
            }
            check(f.name().as_ptr(), f.name().len(), "name");
            match f.key() {
                FnKey::Inst(_, args) | FnKey::Shim(ShimInstance { args, .. }) => {
                    populated[0] |= !args.is_empty();
                    check(args.as_ptr().cast(), args.capacity(), "key");
                }
                _ => {}
            }
            let map = |m: &PcMap| {
                if let Some(p) = m.own_ptr() { check(p, m.bytes(), "pc map"); }
            };
            populated[1] |= f.meta().pc_map.bytes() != 0;
            map(&f.meta().pc_map);
            if let Some(h) = &f.meta().history {
                populated[2] |= !h.prev.is_empty() || !h.retired.is_empty();
                check((&**h as *const SlotHistory).cast(), 1, "history");
                check(h.prev.as_ptr().cast(), h.prev.capacity(), "previous versions");
                check(h.retired.as_ptr().cast(), h.retired.capacity(), "retired versions");
                for (p, bytes) in h.copy_storage() { check(p, bytes, "inlining callers"); }
                for p in &h.prev { map(&p.2); }
                for p in &h.retired { map(&p.2); }
            }
            populated[3] |= !f.meta().calls.is_empty();
            populated[4] |= !f.meta().rir_refs.is_empty();
            check(f.meta().calls.as_ptr().cast(), f.meta().calls.len(), "calls");
            check(f.meta().rir_refs.as_ptr().cast(), f.meta().rir_refs.len(), "RIR refs");
            if let Some(e) = &f.meta().build_err {
                populated[5] = true;
                check(e.as_ptr(), e.len(), "build error");
            }
            if let Some(s) = &f.meta().spec {
                populated[6] |= !s.code.is_empty();
                populated[7] |= s.map.bytes() != 0 && !s.relocs.is_empty();
                check((&**s as *const SpecCode).cast(), 1, "spec");
                check(s.code.as_ptr(), s.code.capacity(), "spec code");
                if let Some(p) = s.map.own_ptr() { check(p, s.map.bytes(), "spec map"); }
                check(s.relocs.as_ptr().cast(), s.relocs.capacity(), "spec relocations");
            }
        }
        populated
    };
    let before_fields = crate::owner::call(crate::owner::Class::Program, || check_slots(&u));
    assert!(before_fields.into_iter().all(|p| p), "fixture must exercise each slot field: {before_fields:?}");
    crate::owner::call(crate::owner::Class::Program, crate::zone_alloc::compiler_hand_back);
    crate::zone_alloc::compiler_hand_back();
    crate::zone_alloc::compiler_mark_old();
    let before = crate::zone_alloc::arena_states().0;
    assert!(before[21] > 0 && before[22] > 0, "fixture must populate cold compiler chunks");
    let retired_front = u.front.clone();
    queue::queue().lock().unwrap().push(queue::Job::Ahead(retired_front.clone(), AheadWork::Slot(0)), wall_ns());
    assert_eq!(queue::counts()[0], 1, "fixture queues work against the old front");
    FIRST_PRESENT.store(true, Ordering::Release);
    match settle_rebuild::run(up, false) {
        settle_rebuild::Outcome::Done => {}
        o => panic!("settle rebuild did not replace: {}", o.why()),
    }
    assert_eq!(queue::counts()[0], 0, "settle discards jobs against the replaced front");
    queue::queue().lock().unwrap().push(queue::Job::Ahead(retired_front.clone(), AheadWork::Slot(0)), wall_ns());
    assert_eq!(queue::counts()[0], 0, "late producers cannot enqueue a retired front");
    drop(retired_front);
    crate::owner::call(crate::owner::Class::Program, || {
        let after_fields = check_slots(&u);
        assert!(!after_fields[5], "rebuild clears build errors");
        assert!(after_fields[..5].iter().chain(&after_fields[6..]).all(|p| *p));
        assert!(u.fns.iter().all(|f| f.meta().rir.is_none()), "replace drops disposable RIR");
        assert!(settle_rebuild::replaced_fronts_alive().is_empty(), "nothing may keep the replaced front state alive");
        crate::zone_alloc::compiler_hand_back();
    });
    crate::zone_alloc::compiler_hand_back();
    crate::zone_alloc::compiler_trim();
    let after = crate::zone_alloc::arena_states().0;
    eprintln!("slot segregation: old chunks {} -> {}, old live slot bytes {} -> {}", before[21], after[21], before[22], after[22]);
    assert!(after[22] < before[22] / 4, "old live bytes must fall below a quarter: {} -> {} (chunks {} -> {})", before[22], after[22], before[21], after[21]);
    assert!(after[21] < before[21], "empty cold chunks must be released");
    // the same program again: the store holds its image now, so the rebuild restores that and
    // encodes nothing (a warm launch's rebuild)
    let encodes = settle_rebuild::encodes();
    match settle_rebuild::run(up, false) {
        settle_rebuild::Outcome::Done => {}
        o => panic!("the second settle rebuild did not replace: {}", o.why()),
    }
    assert_eq!(settle_rebuild::encodes(), encodes, "a rebuild of a program the store holds encodes nothing");
    crate::owner::call(crate::owner::Class::Program, || {
        let fields = check_slots(&u);
        assert!(fields[..5].iter().chain(&fields[6..]).all(|p| *p), "slot fields survive a rebuild from the stored image");
        assert!(u.fns.iter().all(|f| f.meta().rir.is_none()));
    });
    // The isolated process owns the runtime globals; no workers survive the child.
    std::mem::forget(u);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A run that added a crate at run time (an app domain's: modules::add_crates) gets its settle
/// rebuild: the image covers the added crate, the rebuilt program is the running one (the
/// replace compares them), and the added crate's code compiles from it. It was refused for the
/// life of the process ("crates were added at run time").
#[test]
fn settle_rebuild_covers_a_crate_added_at_run_time() {
    isolated_test!(settle_rebuild_covers_a_crate_added_at_run_time);
    settle_rebuild_over_an_added_crate(false);
}

/// The same once a domain's load brought the crate under the open cache (register_for_domain
/// extends its tables): the rebuild records the image from the boot's prefix of those tables.
/// It was refused ("the cache does not describe the boot's crates").
#[test]
fn settle_rebuild_covers_a_crate_a_domain_registered() {
    isolated_test!(settle_rebuild_covers_a_crate_a_domain_registered);
    settle_rebuild_over_an_added_crate(true);
}

fn settle_rebuild_over_an_added_crate(registered: bool) {
    std::env::set_var("RELAX_CACHE", "on");
    crate::borrowck::lazy::disable_gandalf();
    let dir = std::env::temp_dir().join(format!("relax-added-crate-{}", std::process::id()));
    let (host, added) = (dir.join("host"), dir.join("added"));
    std::fs::create_dir_all(&host).unwrap();
    std::fs::create_dir_all(&added).unwrap();
    crate::dirs::set_relax_dir(dir.join("run"));
    let manifest = |name: &str| format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\npath = \"lib.rs\"\n");
    std::fs::write(host.join("Cargo.toml"), manifest("settle_host")).unwrap();
    std::fs::write(host.join("lib.rs"), "#![no_std]\npub fn host_value(x: u32) -> u32 { x * 3 }\n").unwrap();
    std::fs::write(added.join("Cargo.toml"), manifest("settle_added")).unwrap();
    std::fs::write(added.join("lib.rs"), "#![no_std]\nmod part;\npub use part::Part;\npub fn added_value(x: u32) -> u32 { settle_host::host_value(x) + Part { n: 4 }.n }\n").unwrap();
    std::fs::write(added.join("part.rs"), "pub struct Part { pub n: u32 }\n").unwrap();
    let mut session = crate::Session::default();
    session.options.ctfe = crate::options::Ctfe::Off;
    let session = std::sync::Arc::new(session);
    let cfg = crate::cfg::CfgSet::host(&session, &[]);
    let root = host.join("lib.rs").to_string_lossy().into_owned();
    let pre = vec![crate::preload::PreCrate {
        is_bin: false, harness: false,
        name: "settle_host".into(), root: root.clone(), edition: 2021,
        cfg: cfg.clone(), deps: vec![], proc_macro: false, image_deps: vec![], image_dep_names: vec![],
    }];
    settle_rebuild::remember_boot(&pre);
    let _compiler = crate::zone_alloc::compiler();
    let mut prog = Program::new(&session);
    prog.record_front = true;
    prog.front_sink = Some(crate::cache::FrontSink::for_dir(&crate::dirs::cache_dir()));
    prog.preload(pre.clone());
    prog.load_crate("settle_host", &root, 2021, cfg.clone(), vec![]).unwrap();
    prog.resolve_imports();
    assert!(prog.errors.is_empty(), "{:?}", prog.errors);
    crate::cache::ColdFront::default().finish_in(&mut prog, crate::dirs::cache_dir());
    let mut tcx = Tcx::new();
    tcx.collect(&prog);
    assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
    let mut u = Unit::new(prog, tcx, 0);
    let up = &mut *u as *mut Unit;
    fn named(u: &Unit, name: &str) -> Option<DefId> {
        (0..u.prog.defs.len()).map(|d| DefId(d as u32)).find(|&d| u.prog.name(d) == name)
    }
    crate::owner::call(crate::owner::Class::Program, || {
        let cache = crate::cache::Cache::open(&u, crate::cache::Mode::On).unwrap();
        u.cache = Some(Box::new(crate::cache::CacheCell::new(cache)));
        // the domain's crate, loaded into the running program
        let new = [crate::modules::NewCrate {
            name: "settle_added".into(), path: added.join("lib.rs").to_string_lossy().into_owned(), edition: 2021, cfg: cfg.clone(),
            deps: vec![("settle_host".into(), crate::modules::Dep::Existing(0))], proc_macro: false,
        }];
        let loaded = unsafe { crate::modules::add_crates(up, &new, false, None) }.unwrap_or_else(|e| panic!("the crate did not load: {e:?}"));
        assert!(loaded.errs.is_empty(), "{:?}", loaded.errs);
    });
    if registered {
        // (as a domain's load does, off the owner and before the crate's code is built)
        unsafe { crate::cache::register_dynamic_crate(up, 1) }.expect("the domain's crate registers");
        assert!(crate::owner::load(|| u.cache.as_ref().is_some_and(|c| c.covers_crate(1))), "the cache covers the added crate");
    }
    let slot = crate::owner::call(crate::owner::Class::Program, || {
        let id = u.fn_id(FnKey::Inst(named(&u, "added_value").expect("the added crate's fn"), vec![]));
        let (code, map, relocs) = unsafe { compile_fn(up, id) }.unwrap();
        u.install(id, &code, &relocs, map, 0).unwrap();
        id
    });
    FIRST_PRESENT.store(true, Ordering::Release);
    let encodes = settle_rebuild::encodes();
    match settle_rebuild::run(up, false) {
        settle_rebuild::Outcome::Done => {}
        o => panic!("settle rebuild did not replace: {}", o.why()),
    }
    assert_eq!(settle_rebuild::encodes(), encodes + 1, "the image of the whole program is recorded");
    crate::owner::call(crate::owner::Class::Program, || {
        assert_eq!(u.prog.crates.len(), 2, "the rebuilt program has the added crate");
        assert_eq!(u.prog.syms.str(u.prog.crates[1].name), "settle_added");
        assert!(named(&u, "Part").is_some_and(|d| u.prog.file_paths[u.prog.def(d).file as usize].ends_with("part.rs")));
        assert!(u.fns.iter().all(|f| f.meta().rir.is_none()), "replace drops disposable RIR");
        // the added crate's code compiles from the rebuilt program
        unsafe { compile_fn(up, slot) }.expect("the added crate's fn compiles after the rebuild");
    });
    // the same program again: the store holds the image of it, added crate included. A proc-macro
    // world is alive now (a run whose hosted macros ran after the load): the rebuild does not wait
    // for it, which it did for the rest of such a run ("the proc-macro world is alive")
    crate::pmhost::stand_in_world();
    match settle_rebuild::run(up, false) {
        settle_rebuild::Outcome::Done => {}
        o => panic!("the second settle rebuild did not replace: {}", o.why()),
    }
    assert_eq!(settle_rebuild::encodes(), encodes + 1, "a rebuild of a program the store holds encodes nothing");
    assert!(crate::pmhost::world_alive(), "the rebuild leaves the world alive");
    // The isolated process owns the runtime globals; no workers survive the child.
    std::mem::forget(u);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A settle rebuild keeps each crate's graph node: code built after the replace folds the TypeId
/// code built before it folded. A collected image holds no node (Program::restore_collected_batch)
/// and the restored crates had none, so their definitions' identities hashed the crates' names and
/// roots instead (stable::crate_ident): a value boxed as `dyn Any` before the rebuild failed
/// `downcast_mut` in code built after it (Cx::get_global's unwraps, tens of seconds into a run).
#[test]
fn settle_rebuild_keeps_crate_nodes_and_type_ids() {
    isolated_test!(settle_rebuild_keeps_crate_nodes_and_type_ids);
    std::env::set_var("RELAX_CACHE", "on");
    crate::borrowck::lazy::disable_gandalf();
    let dir = std::env::temp_dir().join(format!("relax-settle-node-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    crate::dirs::set_relax_dir(dir.join("run"));
    std::fs::write(dir.join("Cargo.toml"), "[package]\nname = \"settle_node\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\npath = \"lib.rs\"\n").unwrap();
    let id_of = "unsafe { intrinsics_mem::type_id::<Global>() ^ intrinsics_mem::type_id_hi::<Global>() }";
    std::fs::write(dir.join("lib.rs"), format!("#![no_std]\npub struct Global {{ pub n: u32 }}\n\
        mod intrinsics_mem {{ extern \"relax-intrinsic\" {{ pub fn type_id<T>() -> u64; pub fn type_id_hi<T>() -> u64; }} }}\n\
        pub fn before(out: &mut u64) {{ *out = {id_of}; }}\npub fn after(out: &mut u64) {{ *out = {id_of}; }}\n")).unwrap();
    let mut session = crate::Session::default();
    session.options.ctfe = crate::options::Ctfe::Off;
    let session = std::sync::Arc::new(session);
    let cfg = crate::cfg::CfgSet::host(&session, &[]);
    let root = dir.join("lib.rs").to_string_lossy().into_owned();
    let pre = vec![crate::preload::PreCrate {
        is_bin: false, harness: false,
        name: "settle_node".into(), root: root.clone(), edition: 2021,
        cfg: cfg.clone(), deps: vec![], proc_macro: false, image_deps: vec![], image_dep_names: vec![],
    }];
    settle_rebuild::remember_boot(&pre);
    let _compiler = crate::zone_alloc::compiler();
    let mut prog = Program::new(&session);
    prog.record_front = true;
    prog.front_sink = Some(crate::cache::FrontSink::for_dir(&crate::dirs::cache_dir()));
    // the crate's node, as a run's graph gives it (run.rs)
    const NODE: u128 = 0x5e77_1e00_0000_0000_0000_0000_0000_00de;
    prog.set_crate_env(pre[0].key(), std::sync::Arc::new(crate::crates::CrateEnv::from_recorded("settle_node", NODE, 7, &[])));
    prog.preload(pre.clone());
    prog.load_crate("settle_node", &root, 2021, cfg, vec![]).unwrap();
    prog.resolve_imports();
    assert!(prog.errors.is_empty(), "{:?}", prog.errors);
    crate::cache::ColdFront::default().finish_in(&mut prog, crate::dirs::cache_dir());
    let mut tcx = Tcx::new();
    tcx.collect(&prog);
    assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
    let mut u = Unit::new(prog, tcx, 0);
    let up = &mut *u as *mut Unit;
    fn named(u: &Unit, name: &str) -> DefId {
        (0..u.prog.defs.len()).map(|d| DefId(d as u32)).find(|&d| u.prog.name(d) == name).unwrap()
    }
    // what slot `name` returns, built from the program the unit has now
    let run = |name: &str| -> u64 {
        let entry = crate::owner::call(crate::owner::Class::Program, || unsafe {
            let u = &mut *up;
            let id = u.fn_id(FnKey::Inst(named(u, name), vec![]));
            let (code, map, relocs) = compile_fn(up, id).unwrap();
            u.install(id, &code, &relocs, map, 0).unwrap();
            u.entry(id)
        });
        let mut out = 0u64;
        unsafe { call_jit(up, entry, &mut out as *mut u64 as u64) }.unwrap_or_else(|p| panic!("JIT call panicked: {}", p.message));
        out
    };
    let folded = || crate::owner::call(crate::owner::Class::Program, || {
        let u = unsafe { &*up };
        let ty = u.tcx.tys.intern(TyKind::Adt(named(u, "Global"), u.tcx.tys.mk_list(&[]), crate::types::RegionArgsId::EMPTY));
        let h = crate::stable::type_hash(&u.prog, &u.tcx, ty);
        (h as u64 ^ (h >> 64) as u64, u.prog.crates[0].node())
    });
    crate::owner::call(crate::owner::Class::Program, || {
        let cache = crate::cache::Cache::open(&u, crate::cache::Mode::On).unwrap();
        u.cache = Some(Box::new(crate::cache::CacheCell::new(cache)));
    });
    let (id, node) = folded();
    assert_eq!(node, Some(NODE));
    assert_eq!(run("before"), id, "code folds the program's TypeId");
    FIRST_PRESENT.store(true, Ordering::Release);
    match settle_rebuild::run(up, false) {
        settle_rebuild::Outcome::Done => {}
        o => panic!("settle rebuild did not replace: {}", o.why()),
    }
    assert_eq!(folded(), (id, Some(NODE)), "the rebuilt program keeps the crate's node and its TypeIds");
    assert_eq!(run("after"), id, "code built after the rebuild folds the TypeId code built before it folded");
    // The isolated process owns the runtime globals; no workers survive the child.
    std::mem::forget(u);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A coroutine is still one after a settle rebuild. The slots keep their keys across the replace
/// (the new interner is topped up from the live one, so a key's types keep their ids), but which
/// closure types are coroutines is not in the collected image: Tcx::coroutines is filled by the
/// type check of the body that holds the async block and by a decoded cache key (dec_ty 28), and
/// neither comes again for a slot that exists. The restored context had no marks, so every such
/// type became a plain closure with no `Future` impl: an instance over it built after the
/// rebuild (a first call, a tier-up, the poll function lowered again for a coroutine's layout)
/// stopped with "failed to normalize body for codegen: NoSolution", and the slot's cache key
/// changed (enc_ty wrote 17 for 28), so its stored code was not found either.
#[test]
fn settle_rebuild_keeps_coroutines() {
    isolated_test!(settle_rebuild_keeps_coroutines);
    use crate::types::{ClosureArgs, FnHeader, List, RegionArgsId};
    std::env::set_var("RELAX_CACHE", "on");
    crate::borrowck::lazy::disable_gandalf();
    let dir = std::env::temp_dir().join(format!("relax-settle-coroutines-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    crate::dirs::set_relax_dir(dir.join("run"));
    let path = dir.join("lib.rs");
    std::fs::write(dir.join("Cargo.toml"), "[package]\nname = \"settle_coroutines\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\npath = \"lib.rs\"\n").unwrap();
    std::fs::write(&path, "#![no_std]\nfn method<T>() {}\nfn owner() { let _ = || 1u32; let _ = async { 2u32 }; }\n").unwrap();
    let mut session = crate::Session::default();
    session.options.ctfe = crate::options::Ctfe::Off;
    let session = std::sync::Arc::new(session);
    let cfg = crate::cfg::CfgSet::host(&session, &[]);
    let root = path.to_string_lossy().into_owned();
    let pre = vec![crate::preload::PreCrate {
        is_bin: false, harness: false,
        name: "settle_coroutines".into(), root: root.clone(), edition: 2021,
        cfg: cfg.clone(), deps: vec![], proc_macro: false, image_deps: vec![], image_dep_names: vec![],
    }];
    settle_rebuild::remember_boot(&pre);
    let _compiler = crate::zone_alloc::compiler();
    let mut prog = Program::new(&session);
    prog.record_front = true;
    prog.front_sink = Some(crate::cache::FrontSink::for_dir(&crate::dirs::cache_dir()));
    prog.preload(pre.clone());
    prog.load_crate("settle_coroutines", &root, 2021, cfg, vec![]).unwrap();
    prog.resolve_imports();
    assert!(prog.errors.is_empty(), "{:?}", prog.errors);
    crate::cache::ColdFront::default().finish_in(&mut prog, crate::dirs::cache_dir());
    let mut tcx = Tcx::new();
    tcx.collect(&prog);
    assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
    let mut u = Unit::new(prog, tcx, 0);
    let up = &mut *u as *mut Unit;
    let named = |u: &Unit, name: &str| (0..u.prog.defs.len()).map(|d| DefId(d as u32)).find(|&d| u.prog.name(d) == name).unwrap();
    let (method, owner) = (named(&u, "method"), named(&u, "owner"));
    let file = u.prog.def(owner).file;
    // the two types as the type check of `owner` makes them
    let closure_ty = |tcx: &Tcx, expr: u32| {
        let tys = &tcx.tys;
        let sig = tys.intern(TyKind::FnPtr(List::EMPTY, tys.u32_, FnHeader::RUST, 0));
        let parent = tys.intern(TyKind::FnDef(owner, List::EMPTY, RegionArgsId::EMPTY));
        tys.intern(TyKind::Closure(file, expr, ClosureArgs {
            parent_args: parent, closure_kind_ty: tys.prim(crate::program::Prim::I8), closure_sig_as_fn_ptr_ty: sig, tupled_upvars_ty: tys.unit,
        }))
    };
    let (exprs, types, slots) = crate::owner::call(crate::owner::Class::Program, || {
        let cache = crate::cache::Cache::open(&u, crate::cache::Mode::On).unwrap();
        u.cache = Some(Box::new(crate::cache::CacheCell::new(cache)));
        let exprs = crate::program::closure_exprs(&u.prog, owner);
        assert_eq!(exprs.len(), 2, "the closure, then the async block");
        // ... the async block's marked a coroutine, as that type check (typeck coroutine_type) and
        // a decoded cache key (dec_ty 28) do
        u.tcx.coroutines.insert((file, exprs[1]), ());
        let types = [closure_ty(&u.tcx, exprs[0]), closure_ty(&u.tcx, exprs[1])];
        // an instance over each, made before the rebuild and not built yet: its slot outlives the
        // context that knew what its type argument is
        let slots = types.map(|ty| u.fn_id(FnKey::Inst(method, vec![ty])));
        assert!(!u.tcx.is_coroutine(types[0]) && u.tcx.is_coroutine(types[1]));
        (exprs, types, slots)
    });
    FIRST_PRESENT.store(true, Ordering::Release);
    // the first rebuild records the image and restores it; the second restores the stored one (a
    // warm launch's rebuild): each replaces the type context
    for round in ["first", "second"] {
        match settle_rebuild::run(up, false) {
            settle_rebuild::Outcome::Done => {}
            o => panic!("the {round} settle rebuild did not replace: {}", o.why()),
        }
        crate::owner::call(crate::owner::Class::Program, || {
            let env = crate::tcx::TypingEnv::fully_monomorphized(&u.prog);
            for ((&ty, &slot), coroutine) in types.iter().zip(&slots).zip([false, true]) {
                assert_eq!(*u.fns[slot as usize].key(), FnKey::Inst(method, vec![ty]), "the slot keeps its key");
                assert_eq!(ty, closure_ty(&u.tcx, exprs[coroutine as usize]), "the key's type keeps its id in the new interner");
                assert_eq!(u.tcx.is_coroutine(ty), coroutine, "after the {round} rebuild: the {} type of a slot made before it", if coroutine { "coroutine's" } else { "closure's" });
                // a query that asks (Tcx::needs_drop: a coroutine always has its state to drop)
                assert_eq!(u.tcx.needs_drop(&u.prog, env, ty), coroutine, "after the {round} rebuild");
            }
        });
    }
    assert_eq!(settle_rebuild::rebuilds(), 2);
    // The isolated process owns the runtime globals; no workers survive the child.
    std::mem::forget(u);
    std::fs::remove_dir_all(dir).unwrap();
}

/// Independent cold loads of the same tiny crate, sharing one collected store.
fn settle_instance_loader() -> (std::path::PathBuf, impl Fn() -> (Program, Tcx)) {
    std::env::set_var("RELAX_CACHE", "on");
    crate::borrowck::lazy::disable_gandalf();
    let dir = std::env::temp_dir().join(format!("relax-settle-instances-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    crate::dirs::set_relax_dir(dir.join("run"));
    let path = dir.join("lib.rs");
    std::fs::write(dir.join("Cargo.toml"), "[package]\nname = \"settle_instances\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\npath = \"lib.rs\"\n").unwrap();
    std::fs::write(&path, "#![no_std]\npub fn value(x: u32) -> u32 { x * 3 }\n").unwrap();
    let mut session = crate::Session::default();
    session.options.ctfe = crate::options::Ctfe::Off;
    let session = std::sync::Arc::new(session);
    let cfg = crate::cfg::CfgSet::host(&session, &[]);
    let root = path.to_string_lossy().into_owned();
    let pre = vec![crate::preload::PreCrate {
        is_bin: false, harness: false,
        name: "settle_instances".into(), root: root.clone(), edition: 2021,
        cfg: cfg.clone(), deps: vec![], proc_macro: false, image_deps: vec![], image_dep_names: vec![],
    }];
    settle_rebuild::remember_boot(&pre);
    // an instance's program, as its load makes it
    let load = move || {
        let mut prog = Program::new(&session);
        prog.record_front = true;
        prog.front_sink = Some(crate::cache::FrontSink::for_dir(&crate::dirs::cache_dir()));
        prog.preload(pre.clone());
        prog.load_crate("settle_instances", &root, 2021, cfg.clone(), vec![]).unwrap();
        prog.resolve_imports();
        assert!(prog.errors.is_empty(), "{:?}", prog.errors);
        crate::cache::ColdFront::default().finish_in(&mut prog, crate::dirs::cache_dir());
        let mut tcx = Tcx::new();
        tcx.collect(&prog);
        assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
        (prog, tcx)
    };
    (dir, load)
}

/// Remember the first instance's boot image and return a writer for the same store.
fn store_settle_boot(prog: Program, tcx: Tcx) -> (Box<Unit>, impl FnOnce(&Program, &Tcx)) {
    use settle_rebuild::Outcome;
    let mut u = Unit::new(prog, tcx, 0);
    let up = &mut *u as *mut Unit;
    let inputs = crate::owner::call(crate::owner::Class::Program, || {
        let cache = crate::cache::Cache::open(&u, crate::cache::Mode::On).unwrap();
        let inputs = cache.collected_inputs();
        u.cache = Some(Box::new(crate::cache::CacheCell::new(cache)));
        inputs
    });
    FIRST_PRESENT.store(true, Ordering::Release);
    // this instance's image in the store, its counts remembered (as a warm start has them)
    match settle_rebuild::run(up, false) {
        Outcome::Done => {}
        o => panic!("settle rebuild did not replace: {}", o.why()),
    }
    let overwrite = move |other: &Program, other_tcx: &Tcx| {
        let stop = || false;
        match inputs.encode_now(other, other_tcx, &stop) {
            crate::cache::CollectedRecord::Ready(dest, payload) => assert!(crate::cache::Cache::commit_collected(None, dest, payload, &stop).is_some(), "the other instance's image is stored"),
            _ => panic!("the other instance's image was not encoded"),
        }
    };
    (u, overwrite)
}

fn retry_foreign_settle_image(up: *mut Unit, expected: &str) {
    use settle_rebuild::Outcome;
    // the tries as the run monitor makes them
    let encodes = settle_rebuild::encodes();
    let mut round = settle_rebuild::Round::default();
    let mut said = Vec::new();
    loop {
        round.tries += 1;
        match settle_rebuild::run(up, false) {
            Outcome::Done => break,
            o => {
                said.push(o.why().to_string());
                assert!(!matches!(o, Outcome::Refused(_)) && round.wait(&o).is_some(), "the round ended: {said:?}");
            }
        }
    }
    assert_eq!(round.tries, 2, "the other instance's image is restored once, then this one's encoded: {said:?}");
    assert!(said[0].starts_with(expected), "the image is checked before the replace: {said:?}");
    assert_eq!(settle_rebuild::encodes(), encodes + 1, "the second try encodes this instance's image");
}

#[test]
fn settle_rebuild_preserves_crate_node_identity() {
    isolated_test!(settle_rebuild_preserves_crate_node_identity);
    use crate::types::{List, RegionArgsId};
    let (dir, load) = settle_instance_loader();
    let _compiler = crate::zone_alloc::compiler();
    let (mut prog, tcx) = load();
    let value = (0..prog.defs.len()).map(|i| DefId(i as u32)).find(|&d| prog.name(d) == "value").unwrap();
    let ty = tcx.tys.intern(TyKind::FnDef(value, List::EMPTY, RegionArgsId::EMPTY));
    let ci = prog.def(value).krate as usize;
    let c = &prog.crates[ci];
    let name = prog.syms.str(c.name);
    let key = crate::preload::crate_key(name, c.root_path(), &c.cfg);
    let env = crate::crates::CrateEnv::from_recorded(name, 0x1234, 23, &[]);
    prog.set_crate_env(key, std::sync::Arc::new(env));
    assert_eq!(prog.crates[ci].node(), Some(0x1234));
    let type_hash = crate::stable::type_hash(&prog, &tcx, ty);
    let ident = crate::cache::cache_crate_ident(&prog, ci);
    let (u, _) = store_settle_boot(prog, tcx);
    crate::owner::call(crate::owner::Class::Program, || {
        assert_eq!(u.prog.crates[ci].node(), Some(0x1234));
        assert_eq!(crate::stable::type_hash(&u.prog, &u.tcx, ty), type_hash);
        assert_eq!(crate::cache::cache_crate_ident(&u.prog, ci), ident);
    });
    std::mem::forget(u);
    std::fs::remove_dir_all(dir).unwrap();
}

/// Two instances of a program on one cache: the store's collected image is the other instance's,
/// its interners grown otherwise (a game's second instance, warm: "regions running 69413,
/// restored 69438"). The settle rebuild took that image as this program's (the warm start's
/// counts were remembered), restored it, took the front write and failed its compare, each
/// second, a hundred times, and the game stalled. The image is checked against the program before
/// the front write and not taken again: the next try encodes this instance's own. A costly try
/// that fails as the last one did ends the round.
#[test]
fn settle_rebuild_takes_another_instances_image_once() {
    isolated_test!(settle_rebuild_takes_another_instances_image_once);
    use settle_rebuild::Outcome;
    let (dir, load) = settle_instance_loader();
    let _compiler = crate::zone_alloc::compiler();
    let (prog, tcx) = load();
    let (mut u, overwrite) = store_settle_boot(prog, tcx);
    // the other instance's over it: the same program, more region lists interned
    let (other, other_tcx) = load();
    let running = crate::owner::call(crate::owner::Class::Program, || u.tcx.tys.region_counts());
    for n in 1.. {
        if other_tcx.tys.region_counts().1 > running.1 { break; }
        other_tcx.tys.intern_region_args(&vec![crate::types::RegionId::ERASED; n]);
    }
    overwrite(&other, &other_tcx);
    retry_foreign_settle_image(&mut *u, "the store's image is not this program's");
    crate::owner::call(crate::owner::Class::Program, || {
        assert_eq!(u.tcx.tys.region_counts(), running, "the rebuilt interner is this program's");
    });
    // how the monitor paces a round: a try that paid for a restore waits longer each time, a
    // precondition is asked again in a second, and a failure that comes back ends the round (a
    // passing condition does not)
    let costly = |why: &str, passing| Outcome::Costly { why: why.into(), passing };
    let mut round = settle_rebuild::Round::default();
    let waits: Vec<_> = [costly("image: a", false), costly("yielded", true), costly("yielded", true), Outcome::Retry("starting".into()), costly("stores: b", false)]
        .iter().map(|o| { round.tries += 1; round.wait(o).map(|d| d.as_secs()) }).collect();
    assert_eq!(waits, [Some(1), Some(2), Some(4), Some(1), Some(8)]);
    assert_eq!(round.wait(&costly("stores: c", false)), None, "the same failure twice in a row ends the round");
    // The isolated process owns the runtime globals; no workers survive the child.
    std::mem::forget((u, other, other_tcx));
    std::fs::remove_dir_all(dir).unwrap();
}

/// A foreign boot with the same counts and two swapped IDs, both below the old live-table stride.
#[test]
fn settle_rebuild_rejects_foreign_boot_image_when_live_types_exceed_compare_stride() {
    isolated_test!(settle_rebuild_rejects_foreign_boot_image_when_live_types_exceed_compare_stride);
    let (dir, load) = settle_instance_loader();
    let _compiler = crate::zone_alloc::compiler();
    let (prog, tcx) = load();
    let ty_a0 = tcx.tys.intern(TyKind::Slice(tcx.tys.u8_));
    let ty_a1 = tcx.tys.intern(TyKind::Slice(tcx.tys.u32_));
    let (mut u, overwrite) = store_settle_boot(prog, tcx);
    let (boot, kinds) = crate::owner::call(crate::owner::Class::Program, || {
        let tys = &u.tcx.tys;
        let boot = tys.len();
        for n in 0..20_000 { tys.mk_array(tys.u8_, tys.const_usize(n)); }
        let kinds: Vec<_> = (0..tys.len()).map(|i| *tys.kind(TyId(i as u32))).collect();
        (boot, kinds)
    });
    assert!(kinds.len() / 96 > boot, "the old compare stride must skip the swapped rows");

    let (other, other_tcx) = load();
    assert_eq!(other_tcx.tys.intern(TyKind::Slice(other_tcx.tys.u32_)), ty_a0);
    assert_eq!(other_tcx.tys.intern(TyKind::Slice(other_tcx.tys.u8_)), ty_a1);
    assert_eq!(other_tcx.tys.len(), boot);
    overwrite(&other, &other_tcx);
    retry_foreign_settle_image(&mut *u, "the store's image is not this program's: interned prefix differs");
    crate::owner::call(crate::owner::Class::Program, || {
        let tys = &u.tcx.tys;
        assert!(tys.kind(ty_a0) == &TyKind::Slice(tys.u8_));
        assert!(tys.kind(ty_a1) == &TyKind::Slice(tys.u32_));
        assert_eq!(tys.len(), kinds.len());
        for (i, kind) in kinds.iter().enumerate() {
            assert!(tys.kind(TyId(i as u32)) == kind, "type {i} changed across the retry");
        }
    });
    std::mem::forget((u, other, other_tcx));
    std::fs::remove_dir_all(dir).unwrap();
}

// Rounds 49-50: restarting leaves the running solver answers and native code intact.
#[test]
fn round47_const_fn_body_invalidates_solver_answer() {
    const CHILD: &str = "RELAX_R47_CONST_FN_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "jit::settle_tests::round47_const_fn_body_invalidates_solver_answer", "--nocapture", "--test-threads=1"])
            .env(CHILD, "1").env("RELAX_CACHE", "off").env("RELAX_GANDALF", "0"));
        assert!(output.status.success(), "{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        return;
    }
    // rustc_const_eval/src/interpret/call.rs:805-823 loads the callee MIR:
    // CTFE and solver answers depend on const-fn bodies, not just const owners.
    crate::borrowck::lazy::disable_gandalf();
    let source = "#![no_std]\nconst fn width() -> u32 { 3 } const VALUE: u32 = width();";
    let path = std::env::temp_dir().join(format!("relax-r47-const-fn-{}.rs", std::process::id()));
    std::fs::write(&path, &source).unwrap();
    let mut session = crate::Session::default();
    session.options.ctfe = crate::options::Ctfe::Off;
    let session = std::sync::Arc::new(session);
    let mut prog = Program::new(&session);
    prog.load_crate("const_fn_edit", path.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
    let value = prog.defs.iter().enumerate().find_map(|(i, _)| (prog.name(DefId(i as u32)) == "VALUE").then_some(DefId(i as u32))).unwrap();
    let file = prog.def(value).file;
    let mut tcx = Tcx::new(); tcx.collect(&prog);
    let mut u = Unit::new(prog, tcx, 0);
    let up = &mut *u as *mut Unit;
    let accepts = |u: &Unit, bits| {
        use relax_types::next_solver::*;
        use crate::consts::{AliasConst, AliasConstKind, Const, ScalarInt, ValTree};
        let infcx = crate::infer::InferCtxt::new(&u.tcx, crate::tcx::TypingMode::PostAnalysis, Default::default());
        let expected = Const::new_value(&u.tcx.tys, ValTree::from_scalar_int(&u.tcx.tys, ScalarInt::try_from_uint(bits, 4).unwrap()), u.tcx.tys.u32_);
        let goal = Goal { param_env: ParamEnvId::EMPTY, predicate: Predicate::dummy(PredicateKind::Clause(ClauseKind::Projection(ProjectionClause {
            projection_term: AliasTerm::from_const(AliasConst::new(&u.tcx.tys, AliasConstKind::Free { def_id: value }, &[])), term: Term::Const(expected),
        }))) };
        infcx.evaluate_root_goal(&u.prog, goal, None).is_ok_and(|r| r.certainty.is_yes())
    };
    assert!(accepts(&u, 3));
    assert!(!accepts(&u, 4));
    assert!(u.stats.ctfe_code > 0, "must execute the real const function");
    let outcome = unsafe { crate::reload::apply(up, vec![crate::reload::Edit {
        file, path: path.to_string_lossy().into_owned(), src: source.replace("{ 3 }", "{ 4 }").into_bytes(),
    }]) };
    assert_eq!(outcome.rung, crate::reload::Rung::Restart, "{:?}", outcome.lines);
    assert!(accepts(&u, 3), "restart changed the running solver answer");
    assert!(!accepts(&u, 4), "restart published the candidate solver answer");
    std::fs::remove_file(path).unwrap();
}

// Round 50: both candidates restart without executing pending code. The invalid
// candidate is diagnosed separately by a cold check.
#[test]
fn round48_const_fn_tentative_check_uses_new_body() {
    const CHILD: &str = "RELAX_R48_CONST_FN_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "jit::settle_tests::round48_const_fn_tentative_check_uses_new_body", "--nocapture", "--test-threads=1"])
            .env(CHILD, "1").env("RELAX_CACHE", "off").env("RELAX_GANDALF", "0"));
        assert!(output.status.success(), "{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        let cold = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "jit::settle_tests::round48_const_fn_tentative_check_uses_new_body", "--nocapture", "--test-threads=1"])
            .env(CHILD, "cold").env("RELAX_CACHE", "off").env("RELAX_GANDALF", "0"));
        assert!(cold.status.success(), "{}\n{}", String::from_utf8_lossy(&cold.stdout), String::from_utf8_lossy(&cold.stderr));
        return;
    }
    crate::borrowck::lazy::disable_gandalf();
    let source = "#![no_std]\nconst fn width() -> usize { 3 }\nfn probe() { let _: [u8; width()] = [0; 3]; }\nfn read(out: *mut usize) { unsafe { *out = width(); } }";
    let cold = std::env::var(CHILD).unwrap() == "cold";
    let source = if cold { source.replace("{ 3 }", "{ 5 }").replace("[0; 3]", "[0; 4]") } else { source.into() };
    let path = std::env::temp_dir().join(format!("relax-r48-const-fn-{}.rs", std::process::id()));
    std::fs::write(&path, &source).unwrap();
    let mut session = crate::Session::default();
    session.options.ctfe = crate::options::Ctfe::Off;
    session.options.opt = vec!["-inline".into()];
    let session = std::sync::Arc::new(session);
    let mut prog = Program::new(&session);
    prog.load_crate("tentative_const_fn", path.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
    let probe = prog.defs.iter().enumerate().find_map(|(i, _)| (prog.name(DefId(i as u32)) == "probe").then_some(DefId(i as u32))).unwrap();
    let file = prog.def(probe).file;
    let mut tcx = Tcx::new(); tcx.collect(&prog);
    let mut u = Unit::new(prog, tcx, 0);
    let up = &mut *u as *mut Unit;
    let before = u.tcx.typeck(&u.prog, probe);
    if cold {
        assert!(before.errors.iter().any(|e| e.contains("mismatched types")), "{:?}", before.errors);
        std::fs::remove_file(path).unwrap();
        return;
    }
    assert!(before.errors.is_empty(), "{:?}", before.errors);
    assert!(u.stats.ctfe_code > 0, "must execute the real const function before reload");
    let read = u.prog.defs.iter().enumerate().find_map(|(i, _)| (u.prog.name(DefId(i as u32)) == "read").then_some(DefId(i as u32))).unwrap();
    let slot = u.fn_id(FnKey::Inst(read, vec![]));
    let entry = u.entry(slot);
    let mut running = 0usize;
    unsafe { call_jit(up, entry, &mut running as *mut usize as u64).unwrap_or_else(|p| panic!("{}", p.message)); }
    assert_eq!(running, 3);
    let executions = u.stats.ctfe_code;
    let outcome = unsafe { crate::reload::apply(up, vec![crate::reload::Edit {
        file, path: path.to_string_lossy().into_owned(), src: source.replace("{ 3 }", "{ 4 }").replace("[0; 3]", "[0; 4]").into_bytes(),
    }]) };
    assert_eq!(outcome.rung, crate::reload::Rung::Restart, "valid edit checked with stale const-fn code: {:?}", outcome.lines);
    assert_eq!(u.stats.ctfe_code, executions, "restart executed candidate CTFE");
    let after = u.tcx.typeck(&u.prog, probe);
    assert!(after.errors.is_empty(), "{:?}", after.errors);
    unsafe { call_jit(up, entry, &mut running as *mut usize as u64).unwrap_or_else(|p| panic!("{}", p.message)); }
    assert_eq!(running, 3, "restart published the candidate callable");
    eprintln!("round50 valid: {:?}, running={running}, CTFE executions unchanged", outcome.rung);
    let candidate = source.replace("{ 3 }", "{ 5 }").replace("[0; 3]", "[0; 4]")
        .replace("fn probe() {", "fn probe() { let _retry = 0;");
    let refused = unsafe { crate::reload::apply(up, vec![crate::reload::Edit {
        file: u.prog.def(probe).file, path: path.to_string_lossy().into_owned(), src: candidate.into_bytes(),
    }]) };
    unsafe { call_jit(up, entry, &mut running as *mut usize as u64).unwrap_or_else(|p| panic!("{}", p.message)); }
    assert_eq!(running, 3,
        "invalid edit published candidate const-fn code to the running program");
    assert_eq!(u.stats.ctfe_code, executions, "invalid edit executed candidate CTFE");
    eprintln!("round50 invalid: {:?}, running={running}, CTFE executions unchanged", refused.rung);
    std::fs::remove_file(path).unwrap();
    assert_eq!(refused.rung, crate::reload::Rung::Restart, "round50 requires restart of the CTFE-dependent invalid edit: {:?}", refused.lines);
}

#[test]
fn owner_front_write_serves_waiting_readers() {
    isolated_test!(owner_front_write_serves_waiting_readers);
    // A front reader waiting for the owner thread (a constant for its type check) holds its read
    // guard; the owner taking the front's write lock serves it meanwhile (front_write pumps), so
    // neither waits for the other.
    let session = std::sync::Arc::new(crate::Session::default());
    let prog = Program::new(&session);
    let mut tcx = Tcx::new();
    tcx.collect(&prog);
    let _u = Unit::new(prog, tcx, 0);
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        let _reader = front_read("owner-test");
        ready_tx.send(()).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        crate::owner::call(crate::owner::Class::Job, || {});
    });
    ready_rx.recv().unwrap();
    // without the pump the two wait for each other forever (the test hangs, which the harness
    // reports); how long the serving takes is the machine's (a JIT-run test compiles on first use)
    crate::owner::call(crate::owner::Class::Program, || {
        let _writer = front_write();
    });
    reader.join().unwrap();
}

#[test]
fn allocator_swap_serves_background_finish() {
    isolated_test!(allocator_swap_serves_background_finish);
    // A background build's job (O2, speculation, O3) that reaches its finish while an allocator
    // swap pauses the jobs: the finish keeps the job running (Class::keeps_job), so the owner
    // serves it for the job's thread and the swap's wait ends. Held back, the swap waited forever.
    crate::owner::call(crate::owner::Class::Program, || {});
    let (began_tx, began_rx) = std::sync::mpsc::channel();
    let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
    let job = std::thread::spawn(move || {
        let _job = compile_job();
        began_tx.send(()).unwrap();
        go_rx.recv().unwrap();
        crate::owner::publish(|| {});
        crate::owner::call(crate::owner::Class::Job, || {});
    });
    began_rx.recv().unwrap();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let pauser = std::thread::spawn(move || {
        pause_compile_jobs("test pause", false);
        done_tx.send(()).unwrap();
        resume_compile_jobs(false);
    });
    while !BG_PAUSE.load(Ordering::SeqCst) {
        std::thread::yield_now();
    }
    go_tx.send(()).unwrap();
    assert!(done_rx.recv_timeout(std::time::Duration::from_secs(20)).is_ok(),
        "the allocator swap waits for a job whose finish the pause holds back");
    pauser.join().unwrap();
    job.join().unwrap();
}

#[test]
fn a_pause_waits_for_a_request_the_owner_picked() {
    isolated_test!(a_pause_waits_for_a_request_the_owner_picked);
    static PAUSE_DONE: AtomicBool = AtomicBool::new(false);
    owner::start();
    let (picked_tx, picked_rx) = std::sync::mpsc::channel();
    let (go_tx, go_rx) = std::sync::mpsc::channel();
    let requester = std::thread::spawn(move || {
        let tid = crate::os::thread::current();
        *owner::PICKED_TEST.lock().unwrap() = Some((tid, Box::new(move || {
            picked_tx.send(()).unwrap();
            go_rx.recv().unwrap();
        })));
        owner::call(owner::Class::Program, || PAUSE_DONE.load(Ordering::SeqCst))
    });
    picked_rx.recv().unwrap();
    let busy_after_pick = owner::busy_for_other(crate::os::thread::current());
    let (looks, wake) = &PAUSE_LOOKS;
    *looks.lock().unwrap() = 0;
    let pauser = std::thread::spawn(move || {
        pause_compile_jobs("test: picked", false);
        {
            let _looks = looks.lock().unwrap();
            PAUSE_DONE.store(true, Ordering::SeqCst);
            wake.notify_all();
        }
        resume_compile_jobs(false);
    });
    let done_while_picked = {
        let _looks = wake.wait_while(looks.lock().unwrap(), |n| *n < 2 && !PAUSE_DONE.load(Ordering::SeqCst)).unwrap();
        PAUSE_DONE.load(Ordering::SeqCst)
    };
    go_tx.send(()).unwrap();
    let done_in_request = requester.join().unwrap();
    pauser.join().unwrap();
    assert!(busy_after_pick, "a pauser must see the owner busy once it has dequeued a request");
    assert!(!done_while_picked, "the pause ended while the owner held a picked request");
    assert!(!done_in_request, "the picked request body must run before the pause ends");
    assert!(PAUSE_DONE.load(Ordering::SeqCst), "the pause must end after the request");
}

#[test]
fn hot_o3_cache_roundtrip() {
    // Tiering is process-global: the second unit is a fresh launch, sharing only disk cache.
    const CHILD: &str = "RELAX_HOT_O3_CACHE_TEST";
    const DIR: &str = "RELAX_HOT_O3_CACHE_TEST_DIR";
    let Ok(phase) = std::env::var(CHILD) else {
        let dir = std::env::temp_dir().join(format!("relax-hot-o3-cache-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("input.rs"), r#"
pub fn hot(out: &mut u32) {
    let mut i = 0u32;
    let mut sum = 0u32;
    while i < 200 { sum = sum.wrapping_add(i); i += 1; }
    *out = sum;
}
fn main() {}
"#).unwrap();
        for phase in ["cold", "warm"] {
            let output = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "jit::settle_tests::hot_o3_cache_roundtrip", "--nocapture", "--test-threads=1"])
                .env(CHILD, phase).env(DIR, &dir).env("RELAX_SPEC", "0"));
            assert!(output.status.success(), "{phase}: {}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        }
        std::fs::remove_dir_all(dir).unwrap();
        return;
    };
    crate::borrowck::lazy::disable_gandalf();
    std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    let dir = std::path::PathBuf::from(std::env::var_os(DIR).unwrap());
    std::env::set_var("RELAX_CACHE_DIR", dir.join("cache"));
    let session = std::sync::Arc::new(crate::Session::default());
    let (prog, core, krate) = crate::load_with_std(&session, dir.join("input.rs").to_str().unwrap(), "hot_o3_cache", false).unwrap();
    let def = prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = DefId(i as u32);
        (d.krate == krate && prog.name(id) == "hot").then_some(id)
    }).unwrap();
    let mut tcx = Tcx::new();
    tcx.collect(&prog);
    assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
    let mut u = Unit::new(prog, tcx, core);
    let up = &mut *u as *mut Unit;
    let mut entry = None;
    let mut first_slot = None;
    let mut initial_slot = None;
    let id = crate::owner::call(crate::owner::Class::Program, || {
        let id = u.fn_id(FnKey::Inst(def, Vec::new()));
        assert!(relax_level(&u, id) < 3, "the fixture must be unmarked");
        let mut cache = crate::cache::Cache::open(&u, crate::cache::Mode::ReadOnly).unwrap();
        cache.mode = crate::cache::Mode::On;
        u.cache = Some(Box::new(crate::cache::CacheCell::new(cache)));
        if phase == "cold" {
            let first = unsafe { compile_fn_with_features(up, id) }.unwrap();
            let initial = u.install(id, &first.0, &first.2, first.1.clone(), 0).unwrap();
            let mut cache = u.cache.take().unwrap();
            cache.record_o2(&u, id, &first.0, &first.2, &first.1, first.3);
            assert!(cache.pending_bytes() > 0);
            u.cache = Some(cache);
            first_slot = Some(first);
            initial_slot = Some(initial);
        } else {
            entry = Some(unsafe { ready_code_locked(up, id) }.expect("hot O3 must link on the second launch"));
            assert!(u.fns[id as usize].is_o3(Ordering::Relaxed));
            assert_eq!(u.stats.tier1_cached, 1);
            assert_eq!(u.stats.tier1_installed, 0, "warm linking must not rebuild O3");
            assert!(u.fns[id as usize].meta().rir.is_none());
            assert_eq!(unsafe { (*tier_rec(&u.slots, id).add(3)).load(Ordering::Acquire) }, T_QUEUED);
            assert_eq!(queue::counts()[2], 0, "warm linking must not queue O3");
            assert_eq!(queue::counts()[1], 0, "warm linking must not queue O2");
        }
        id
    });
    if phase == "cold" {
        let (first, initial) = (first_slot.unwrap(), initial_slot.unwrap());
        let mut result = 0u32;
        unsafe { call_jit(up, initial, &mut result as *mut u32 as u64) }
            .unwrap_or_else(|p| panic!("JIT call panicked: {}", p.message));
        assert_eq!(result, 19900);
        assert!(unsafe { compile_tier1(up, id) });
        let recorded = crate::owner::call(crate::owner::Class::Program, || {
            // (an O3 install's record is encoded in the record batches)
            u.flush_cache_records();
            let recorded = u.cache.as_ref().unwrap().stats.recorded;
            // A retier replaces the first O3 entry too.
            recorded
        });
        assert!(unsafe { compile_tier1(up, id) });
        let spill = crate::owner::call(crate::owner::Class::Program, || {
            u.flush_cache_records();
            assert_eq!(u.cache.as_ref().unwrap().stats.recorded, recorded + 1);
            let mut cache = u.cache.take().unwrap();
            let recorded = cache.stats.recorded;
            let bytes = cache.pending_bytes();
            // Simulate an O2 build finishing after O3 has installed.
            cache.record_o2(&u, id, &first.0, &first.2, &first.1, first.3);
            assert_eq!(cache.stats.recorded, recorded);
            assert_eq!(cache.pending_bytes(), bytes);
            let spill = cache.spill_take().unwrap();
            u.cache = Some(cache);
            entry = Some(u.fns[id as usize].code);
            spill
        });
        assert!(spill.write().unwrap() > 0);
    }
    let entry = entry.unwrap();
    let mut result = 0u32;
    unsafe { call_jit(up, entry, &mut result as *mut u32 as u64) }
        .unwrap_or_else(|p| panic!("JIT call panicked: {}", p.message));
    assert_eq!(result, 19900);
    // As in the settling fixture, process exit owns the runtime's teardown.
    std::mem::forget(u);
}

/// A quit write's pass stays valid on its own: the exit's write may be skipped (the owner thread
/// held past its wait, a harness's kill after the quit), and the next launch links what the pass
/// wrote rather than build it again.
#[test]
fn the_next_launch_links_what_a_quit_writes_pass_stored_without_the_exits_write() {
    const CHILD: &str = "RELAX_QUIT_PASS_TEST";
    const DIR: &str = "RELAX_QUIT_PASS_TEST_DIR";
    let Ok(phase) = std::env::var(CHILD) else {
        let dir = std::env::temp_dir().join(format!("relax-quit-pass-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("input.rs"), r#"
pub fn hot(out: &mut u32) {
    let mut i = 0u32;
    let mut sum = 0u32;
    while i < 200 { sum = sum.wrapping_add(i); i += 1; }
    *out = sum;
}
fn main() {}
"#).unwrap();
        for phase in ["quit", "next"] {
            let output = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "jit::settle_tests::the_next_launch_links_what_a_quit_writes_pass_stored_without_the_exits_write", "--nocapture", "--test-threads=1"])
                .env(CHILD, phase).env(DIR, &dir).env("RELAX_SPEC", "0"));
            assert!(output.status.success(), "{phase}: {}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        }
        std::fs::remove_dir_all(dir).unwrap();
        return;
    };
    crate::borrowck::lazy::disable_gandalf();
    std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    let dir = std::path::PathBuf::from(std::env::var_os(DIR).unwrap());
    std::env::set_var("RELAX_CACHE_DIR", dir.join("cache"));
    let session = std::sync::Arc::new(crate::Session::default());
    let (prog, core, krate) = crate::load_with_std(&session, dir.join("input.rs").to_str().unwrap(), "quit_pass", false).unwrap();
    let def = prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = DefId(i as u32);
        (d.krate == krate && prog.name(id) == "hot").then_some(id)
    }).unwrap();
    let mut tcx = Tcx::new();
    tcx.collect(&prog);
    assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
    let mut u = Unit::new(prog, tcx, core);
    let up = &mut *u as *mut Unit;
    let (id, entry) = crate::owner::call(crate::owner::Class::Program, || {
        let id = u.fn_id(FnKey::Inst(def, Vec::new()));
        let mut cache = crate::cache::Cache::open(&u, crate::cache::Mode::ReadOnly).unwrap();
        cache.mode = crate::cache::Mode::On;
        u.cache = Some(Box::new(crate::cache::CacheCell::new(cache)));
        if phase == "quit" {
            let built = unsafe { compile_fn_with_features(up, id) }.unwrap();
            let entry = u.install(id, &built.0, &built.2, built.1.clone(), 0).unwrap();
            let mut cache = u.cache.take().unwrap();
            cache.record_o2(&u, id, &built.0, &built.2, &built.1, built.3);
            u.cache = Some(cache);
            (id, entry)
        } else {
            let entry = unsafe { ready_code_locked(up, id) }.expect("the next launch links the quit write's code");
            assert!(u.cache.as_ref().unwrap().stats.hits >= 1, "the code came from the quit write's store, not a build");
            (id, entry)
        }
    });
    if phase == "quit" {
        // the quit write's pass, and no exit write after it (the process ends here)
        let written = unsafe { crate::run::quit_write_pass(up) };
        assert!(matches!(written, Some((n, _)) if n > 0), "the quit write's pass stored nothing: {written:?}");
    }
    let _ = id;
    let mut result = 0u32;
    unsafe { call_jit(up, entry, &mut result as *mut u32 as u64) }
        .unwrap_or_else(|p| panic!("JIT call panicked: {}", p.message));
    assert_eq!(result, 19900);
    // As in the settling fixture, process exit owns the runtime's teardown.
    std::mem::forget(u);
}

/// The startup manifest is the install order as its window's close left it, whichever try
/// records it, and the quit write adds what the session installed later as its tail: a first try
/// that gives way while installs go on does not take them into the manifest (and its image), the
/// quit write records the tail and leaves the manifest as it was, and the next launch links both
/// from the cache. What the session compiles once it is quitting (its shutdown code) is cached
/// code but no part of the order: the next quit links it from the cache, and the quit write's
/// pass, before or after it, records the same tail.
#[test]
fn the_startup_manifest_keeps_its_windows_order_and_the_quit_adds_the_tail() {
    const CHILD: &str = "RELAX_MANIFEST_WINDOW_TEST";
    const DIR: &str = "RELAX_MANIFEST_WINDOW_TEST_DIR";
    let Ok(phase) = std::env::var(CHILD) else {
        let dir = std::env::temp_dir().join(format!("relax-manifest-window-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("input.rs"), r#"
pub fn first(out: &mut u32) { *out = 11; }
pub fn later(out: &mut u32) { *out = 22; }
pub fn after_quit(out: &mut u32) { *out = 33; }
fn main() {}
"#).unwrap();
        for phase in ["cold", "warm"] {
            let output = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "jit::settle_tests::the_startup_manifest_keeps_its_windows_order_and_the_quit_adds_the_tail", "--nocapture", "--test-threads=1"])
                .env(CHILD, phase).env(DIR, &dir).env("RELAX_SPEC", "0"));
            assert!(output.status.success(), "{phase}: {}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        }
        std::fs::remove_dir_all(dir).unwrap();
        return;
    };
    crate::borrowck::lazy::disable_gandalf();
    std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    let dir = std::path::PathBuf::from(std::env::var_os(DIR).unwrap());
    std::env::set_var("RELAX_CACHE_DIR", dir.join("cache"));
    let session = std::sync::Arc::new(crate::Session::default());
    let (prog, core, krate) = crate::load_with_std(&session, dir.join("input.rs").to_str().unwrap(), "manifest_window", false).unwrap();
    let def = |name: &str| prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = DefId(i as u32);
        (d.krate == krate && prog.name(id) == name).then_some(id)
    }).unwrap();
    let (first_def, later_def, after_quit_def) = (def("first"), def("later"), def("after_quit"));
    let mut tcx = Tcx::new();
    tcx.collect(&prog);
    assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
    let mut u = Unit::new(prog, tcx, core);
    let up = &mut *u as *mut Unit;
    let (first, later, after_quit) = crate::owner::call(crate::owner::Class::Program, || {
        let ids = (
            u.fn_id(FnKey::Inst(first_def, Vec::new())),
            u.fn_id(FnKey::Inst(later_def, Vec::new())),
            u.fn_id(FnKey::Inst(after_quit_def, Vec::new())),
        );
        let mut cache = crate::cache::Cache::open(&u, crate::cache::Mode::ReadOnly).unwrap();
        cache.mode = crate::cache::Mode::On;
        u.cache = Some(Box::new(crate::cache::CacheCell::new(cache)));
        ids
    });
    let compile = |id: u32| match crate::owner::call(crate::owner::Class::Program, || unsafe { compile_slot_locked(up, id, false) }) {
        Compiled::Code(c) => c,
        Compiled::Back(_) | Compiled::FirstO3 => panic!("a nested compile builds here"),
    };
    let run = |entry: u64| {
        let mut out = 0u32;
        unsafe { call_jit(up, entry, &mut out as *mut u32 as u64) }.unwrap_or_else(|p| panic!("JIT call panicked: {}", p.message));
        out
    };
    if phase == "cold" {
        assert_eq!(run(compile(first)), 11);
        // the start ends, and the manifest's window with it (ORDER_UNTIL_NS stays 0)
        QUIET_START_NS.store(wall_ns().max(1), Ordering::Release);
        // the first write past the window: its manifest gives way, as to a waiting request
        crate::run::MANIFEST_GIVES_WAY.store(1, Ordering::SeqCst);
        let gave_way = unsafe { crate::run::quit_write_pass(up) };
        assert_eq!(crate::run::MANIFEST_GIVES_WAY.load(Ordering::SeqCst), 0, "the first write past the window tried the manifest: {gave_way:?}");
        // the session installs on, then the next write records the manifest
        assert_eq!(run(compile(later)), 22);
        let recorded = unsafe { crate::run::quit_write_pass(up) };
        assert!(recorded.is_some(), "the write after it ran");
        // the quit write: the session's tail
        QUIT_SEEN.store(true, Ordering::Relaxed);
        assert_eq!(run(compile(after_quit)), 33);
        let quit = unsafe { crate::run::quit_write_pass(up) };
        assert!(quit.is_some(), "the quit write ran");
    } else {
        let held = crate::owner::call(crate::owner::Class::Program, || {
            let mut cache = u.cache.take().unwrap();
            cache.load_manifest(crate::layout::root_crate());
            let held = (cache.manifest_holds(&u, first), cache.manifest_holds(&u, later), cache.manifest_holds(&u, after_quit));
            u.cache = Some(cache);
            held
        });
        assert_eq!(held, (Some(true), Some(false), None), "the manifest holds the slot its window installed, the tail the one installed after it, and neither the one the quit compiled (manifest, tail, quit)");
        let entries = crate::owner::call(crate::owner::Class::Program, || unsafe {
            (ready_code_locked(up, first), ready_code_locked(up, later), ready_code_locked(up, after_quit))
        });
        let (Some(a), Some(b), Some(c)) = entries else { panic!("the next launch links all three from the cache: {entries:?}") };
        assert_eq!((run(a), run(b), run(c)), (11, 22, 33));
        assert!(u.cache.as_ref().unwrap().stats.hits >= 3, "all three came from the cache, not a build");
    }
    // As in the settling fixture, process exit owns the runtime's teardown.
    std::mem::forget(u);
}

#[test]
fn prebuild_link_needing_initializer_bails() {
    // Rule I-PUB (a remote-XR app on a node: "O3 build of slot N panicked: initializer inside a
    // publish"): an O3 replacement's prebuild_callees linked a callee's stored entry inside a
    // publish; the entry names a static whose value the cache does not hold, so the link ran its
    // initializer there. The link is a take now: it bails, and the program's own link (or a
    // later build) runs the initializer. A link inside a publish panics on every call.
    const CHILD: &str = "RELAX_PREBUILD_INIT_TEST";
    const DIR: &str = "RELAX_PREBUILD_INIT_TEST_DIR";
    let Ok(phase) = std::env::var(CHILD) else {
        let dir = std::env::temp_dir().join(format!("relax-prebuild-init-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("input.rs"), r#"
use std::sync::atomic::{AtomicU32, Ordering};
static COUNT: AtomicU32 = AtomicU32::new(5);
pub fn leaf(out: &mut u32) {
    *out = COUNT.fetch_add(1, Ordering::Relaxed);
}
fn main() {}
"#).unwrap();
        for phase in ["cold", "warm"] {
            let output = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "jit::settle_tests::prebuild_link_needing_initializer_bails", "--nocapture", "--test-threads=1"])
                .env(CHILD, phase).env(DIR, &dir).env("RELAX_SPEC", "0"));
            assert!(output.status.success(), "{phase}: {}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        }
        std::fs::remove_dir_all(dir).unwrap();
        return;
    };
    crate::borrowck::lazy::disable_gandalf();
    std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    let dir = std::path::PathBuf::from(std::env::var_os(DIR).unwrap());
    std::env::set_var("RELAX_CACHE_DIR", dir.join("cache"));
    let session = std::sync::Arc::new(crate::Session::default());
    let (prog, core, krate) = crate::load_with_std(&session, dir.join("input.rs").to_str().unwrap(), "prebuild_init", false).unwrap();
    let def = prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = DefId(i as u32);
        (d.krate == krate && prog.name(id) == "leaf").then_some(id)
    }).unwrap();
    let mut tcx = Tcx::new();
    tcx.collect(&prog);
    assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
    let mut u = Unit::new(prog, tcx, core);
    let up = &mut *u as *mut Unit;
    if phase == "cold" {
        let spill = crate::owner::call(crate::owner::Class::Program, || {
            let id = u.fn_id(FnKey::Inst(def, Vec::new()));
            // built under a read-only cache: COUNT's value is not recorded (record_static), only
            // the entry that names it, so the warm link has to run its initializer
            let cache = crate::cache::Cache::open(&u, crate::cache::Mode::ReadOnly).unwrap();
            u.cache = Some(Box::new(crate::cache::CacheCell::new(cache)));
            let built = unsafe { compile_fn_with_features(up, id) }.unwrap();
            let mut cache = u.cache.take().unwrap();
            cache.mode = crate::cache::Mode::On;
            cache.record_o2(&u, id, &built.0, &built.2, &built.1, built.3);
            let spill = cache.spill_take().unwrap();
            u.cache = Some(cache);
            spill
        });
        assert!(spill.write().unwrap() > 0);
        std::mem::forget(u);
        return;
    }
    let id = crate::owner::call(crate::owner::Class::Program, || {
        let mut cache = crate::cache::Cache::open(&u, crate::cache::Mode::ReadOnly).unwrap();
        cache.mode = crate::cache::Mode::On;
        u.cache = Some(Box::new(crate::cache::CacheCell::new(cache)));
        u.fn_id(FnKey::Inst(def, Vec::new()))
    });
    // an O3 replacement about to be installed calls `leaf`, an inline candidate whose code the
    // disk cache holds (`absent`): its entry is linked ahead, from this background thread
    FIRST_PRESENT.store(true, Ordering::Release);
    let bails = crate::owner::BAILS[1].load(Ordering::Relaxed);
    {
        let _job = compile_job();
        let relocs = [relax_backend::rir::RelocAt { at: 0, kind: relax_backend::rir::RelocKind::Pool64, target: relax_backend::rir::Reloc::Call(id) }];
        unsafe { prebuild_callees(up, &relocs, &[id]) };
    }
    assert!(crate::owner::BAILS[1].load(Ordering::Relaxed) > bails, "the link ahead must reach COUNT's initializer and bail there");
    // the program's own link runs the initializer the take bailed on, into the static's storage
    let entry = crate::owner::call(crate::owner::Class::Program, || unsafe { ready_code_locked(up, id) }).expect("the stored entry links on the program's call");
    let mut result = 0u32;
    unsafe { call_jit(up, entry, &mut result as *mut u32 as u64) }.unwrap_or_else(|p| panic!("JIT call panicked: {}", p.message));
    assert_eq!(result, 5, "COUNT must hold its initial value after the bailed link");
    // a link inside a publish is a bug whatever the slot (here: one with code already)
    let strict = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| crate::owner::publish(|| unsafe { ready_code_locked(up, id) })));
    assert!(strict.is_err(), "a warm-cache link inside a publish must panic (rule I-PUB)");
    std::mem::forget(u);
}

#[test]
fn prebuild_builds_callees_that_ran_before() {
    isolated_test!(prebuild_builds_callees_that_ran_before);
    // A warm session's startup image links baseline code that inlined tiny drop glue and core fns;
    // an O2 build over that code (the SETTLE-TIER sweep) calls
    // them. Those that ran in the image's session are built before the replacement's install, not
    // on the program's threads at its first call; a callee with no sign of having run stays lazy.
    crate::borrowck::lazy::disable_gandalf();
    std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    let dir = std::env::temp_dir().join(format!("relax-prebuild-ran-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("input.rs"), "pub fn ran(x: u32) -> u32 { x + 1 }\npub fn never(x: u32) -> u32 { x + 2 }\nfn main() {}\n").unwrap();
    let session = std::sync::Arc::new(crate::Session::default());
    let (prog, core, krate) = crate::load_with_std(&session, dir.join("input.rs").to_str().unwrap(), "prebuild_ran", false).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    let def = |name: &str| prog.defs.iter().enumerate().find_map(|(i, d)| (d.krate == krate && prog.name(DefId(i as u32)) == name).then_some(DefId(i as u32))).unwrap();
    let (ran, never) = (def("ran"), def("never"));
    let mut tcx = Tcx::new();
    tcx.collect(&prog);
    assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
    let mut u = Unit::new(prog, tcx, core);
    let up = &mut *u as *mut Unit;
    let (ran, never) = crate::owner::call(crate::owner::Class::Program, || {
        let ran = u.fn_id(FnKey::Inst(ran, Vec::new()));
        // (as the startup image's prelink marks the callees its code inlined)
        u.fns[ran as usize].set_ran_before(true, Ordering::Relaxed);
        (ran, u.fn_id(FnKey::Inst(never, Vec::new())))
    });
    FIRST_PRESENT.store(true, Ordering::Release);
    {
        let _job = compile_job();
        let call = |c| relax_backend::rir::RelocAt { at: 0, kind: relax_backend::rir::RelocKind::Pool64, target: relax_backend::rir::Reloc::Call(c) };
        unsafe { prebuild_callees(up, &[call(ran), call(never)], &[]) };
    }
    let (ran, never) = crate::owner::call(crate::owner::Class::Program, || (u.fns[ran as usize].is_compiled(), u.fns[never as usize].is_compiled()));
    assert!(ran, "a callee that ran in the image's session is built before the install");
    assert!(!never, "a callee with no sign of having run stays lazy");
    std::mem::forget(u);
}

#[test]
fn settle_rebuild_pins_tier1_and_closure_history() {
    // Unit installs process-global runtime state. Cache fixtures in the same harness can
    // leave a reentrant unit lock behind; run this fixture in its own runtime process.
    const CHILD: &str = "RELAX_SETTLE_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let status = crate::test_child::status(std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "jit::settle_tests::settle_rebuild_pins_tier1_and_closure_history", "--test-threads=1", "--nocapture"])
            .env(CHILD, "1").env("RELAX_ICE_BT", "1"));
        assert!(status.success());
        return;
    }
    crate::borrowck::lazy::disable_gandalf();
    if std::env::var_os("RELAX_STD").is_none() {
        std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    }
    let dir = std::env::temp_dir().join(format!("relax-settle-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::env::set_var("RELAX_CACHE_DIR", dir.join("cache"));
    let path = dir.join("input.rs");
    let source = r#"
const fn width() -> usize { 3 }
const WIDTH: usize = width();
#[inline(never)]
fn apply(x: u32) -> u32 {
    let a = [x; WIDTH];
    a.iter().map(|v| *v + 7).sum::<u32>()
}
fn main() { let _ = apply(4); }
fn unrelated(x: u32) -> u32 { x + 1 }
"#;
    std::fs::write(&path, source).unwrap();
    // The last closure reader can release its parent's RIR only when
    // O1 need not keep it for inlining. A lazy body can be one token.
    let mut session = crate::Session::default();
    session.options.inline_src = Some(0);
    let (prog, core, krate) = crate::load_with_std(&std::sync::Arc::new(session), path.to_str().unwrap(), "settle_test", false).unwrap();
    let def = prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = DefId(i as u32);
        (d.krate == krate && prog.name(id) == "apply").then_some(id)
    }).unwrap();
    let mut tcx = Tcx::new();
    tcx.collect(&prog);
    assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
    let mut u = Unit::new(prog, tcx, core);
    let up = &mut *u as *mut Unit;
    let (id, file, first, spill) = crate::owner::call(crate::owner::Class::Program, || {
        let id = u.fn_id(FnKey::Inst(def, Vec::new()));
        assert!(!inline_source_wanted(&u, id, false));
        let file = u.prog.def(def).file;
        // As in a run, the cache is there before anything is lowered: it decides which slots a
        // body calls (shape keys have no encoding).
        u.cache = Some(Box::new(crate::cache::CacheCell::new(crate::cache::Cache::open(&u, crate::cache::Mode::ReadOnly).unwrap())));
        let first = unsafe { compile_fn_with_features(up, id) }.unwrap();
        u.install(id, &first.0, &first.2, first.1.clone(), 0).unwrap();
        let mut cache = crate::cache::Cache::open(&u, crate::cache::Mode::On).unwrap();
        cache.record(&u, id, &first.0, &first.2, &first.1, first.3);
        if cache.pending_bytes() == 0 {
            use crate::types::fold::{TypeFolder, super_fold_ty};
            struct KeyAudit(std::collections::HashSet<TyId>);
            impl TypeFolder for KeyAudit {
                fn fold_ty(&mut self, tys: &crate::types::Types, ty: TyId, depth: u32) -> TyId {
                    if !self.0.insert(ty) { return ty; }
                    if !tys.is_concrete(ty) || matches!(tys.kind(ty), TyKind::FnPtr(..)) {
                        eprintln!("settle cache type: {ty:?} {:?}, flags {:?}, binder depth {depth}", std::mem::discriminant(tys.kind(ty)), tys.flags(ty));
                        if let TyKind::FnPtr(inputs, output, _, count) = tys.kind(ty) { eprintln!("settle cache signature: {inputs:?} -> {output:?}, {count} bound regions"); }
                    }
                    match tys.kind(ty) {
                        TyKind::Adt(_, _, rs) | TyKind::FnDef(_, _, rs) | TyKind::Alias(_, crate::types::AliasTy { regions: rs, .. }) if *rs != crate::types::RegionArgsId::EMPTY => eprintln!("settle cache region args: {ty:?} {:?}", tys.region_args(*rs)),
                        _ => {}
                    }
                    super_fold_ty(tys, ty, self, depth)
                }
                fn fold_region(&mut self, tys: &crate::types::Types, region: crate::types::RegionId, depth: u32) -> crate::types::RegionId {
                    if region != crate::types::RegionId::ERASED { eprintln!("settle cache region: {:?}, binder depth {depth}", tys.region_kind(region)); }
                    region
                }
            }
            for &(callee, _) in &u.fns[id as usize].meta().rir.as_ref().unwrap().nounwind_inputs {
                let entry = &u.fns[callee as usize];
                let types = match entry.key() { FnKey::Inst(_, args) => args.iter().map(|t| crate::typeck::ty_to_string(false, &u.prog, &u.tcx, *t)).collect::<Vec<_>>(), _ => Vec::new() };
                eprintln!("settle cache input: {} {:?} {:?}", entry.name(), entry.key(), types);
                if let FnKey::Inst(_, args) = entry.key() {
                    let mut audit = KeyAudit(Default::default());
                    for &ty in args {
                        eprintln!("settle cache arg: {ty:?}, monomorphic {}, erased {}, flags {:?}", u.tcx.tys.is_concrete(ty), u.tcx.tys.erase_regions(ty) == ty, u.tcx.tys.flags(ty));
                        audit.fold_ty(&u.tcx.tys, ty, 0);
                    }
                }
            }
        }
        assert!(cache.pending_bytes() > 0, "cache rejected fixture: {:?}", cache.why_unencodable);
        let spill = cache.spill_take().unwrap();
        assert_eq!(cache.pending_bytes(), 0);
        (id, file, first, spill)
    });
    assert!(spill.write().unwrap() > 0);
    let (mut verify, rir, calls, closure, closure_rir, mut dropped, retired) = crate::owner::call(crate::owner::Class::Program, || {
        let mut verify = crate::cache::Cache::open(&u, crate::cache::Mode::Verify).unwrap();
        assert!(matches!(verify.lookup(&mut u, id), Some(_)), "verification must have a real disk entry");
        let rir = u.fns[id as usize].meta().rir.as_ref().unwrap().dump();
        let calls = u.fns[id as usize].meta().calls.clone();
        let definition_body = u.tcx.typeck(&u.prog, def);
        let closure = u.fns.iter().enumerate().find_map(|(i, f)| {
            matches!(*f.key(), FnKey::Closure(_, _, p) if p == id).then_some(i as u32)
        }).unwrap();
        unsafe { build_rir(up, closure) }.unwrap();
        let closure_rir = u.fns[closure as usize].meta().rir.as_ref().unwrap().dump();
        let c = unsafe { compile_fn(up, closure) }.unwrap();
        u.install(closure, &c.0, &c.2, c.1, 0).unwrap();
        assert!(u.fns[id as usize].meta().rir.is_none(), "last closure reader releases its installed owner");
        assert!(!u.has_body(id, file));
        unsafe { build_rir(up, id) }.unwrap();
        assert!(std::sync::Arc::ptr_eq(&definition_body, &u.tcx.typeck(&u.prog, def)), "settling instance storage preserves the definition query");
        let unrelated_def = u.prog.defs.iter().enumerate().find_map(|(i, d)| {
            let id = DefId(i as u32);
            (d.krate == krate && u.prog.name(id) == "unrelated").then_some(id)
        }).unwrap();
        let unrelated = u.fn_id(FnKey::Inst(unrelated_def, Vec::new()));
        let code = unsafe { compile_fn(up, unrelated) }.unwrap();
        u.install(unrelated, &code.0, &code.2, code.1, 0).unwrap();
        let saved_refs = std::mem::replace(&mut u.fns[id as usize].meta_mut().rir_refs, crate::zone_alloc::slots_with(|| vec![unrelated].into_boxed_slice()));
        // Pending and popped/in-flight O3 jobs both pin their input slots.
        queue::queue().lock().unwrap().push(queue::Job::O3((id, Q_CALLS, wall_ns(), 0)), wall_ns());
        TIER_ACTIVE.lock().unwrap().push(closure);
        let active = TierActive(closure);
        let generation = reclaim_generation();
        drop_completed_body(&mut u, id);
        drop_completed_body(&mut u, closure);
        unsafe { settle_drop(up) };
        assert!(u.fns[id as usize].meta().rir.is_some());
        assert!(u.fns[closure as usize].meta().rir.is_some());
        assert!(u.fns[unrelated as usize].meta().rir.is_some(), "queued readers pin their known callee inputs too");
        u.fns[id as usize].meta_mut().rir_refs = saved_refs;
        queue::retain(|job| !matches!(job, queue::Job::O3(_)));
        drop(active);
        assert!(reclaim_generation() > generation, "finishing the last reader must wake reclamation without a new install");
        // A suspended O1 front must keep all of its not-yet-snapshotted candidates.
        u.fns[id as usize].set_building(true);
        let saved_calls = std::mem::replace(&mut u.fns[id as usize].meta_mut().calls, crate::zone_alloc::slots_with(|| vec![closure].into_boxed_slice()));
        let checking = FRONT_RW.read().unwrap();
        let partial = unsafe { settle_drop(up) };
        assert!(partial.front_pending, "a busy ahead checker postpones only shared memo removal");
        assert!(u.fns[id as usize].meta().rir.is_some());
        assert!(u.fns[closure as usize].meta().rir.is_some(), "a suspended front pins its inline candidate");
        assert!(u.fns[unrelated as usize].meta().rir.is_none(), "an unrelated completed body need not wait for that front");
        drop(checking);
        u.fns[id as usize].meta_mut().calls = saved_calls;
        u.fns[id as usize].set_building(false);
        u.fns[id as usize].set_inflight(true, Ordering::Release);
        unsafe { settle_drop(up) };
        assert!(u.fns[id as usize].meta().rir.is_some());
        u.fns[id as usize].set_inflight(false, Ordering::Release);
        drop_completed_body(&mut u, id);
        assert!(u.fns[id as usize].meta().rir.is_none(), "installation releases the completed slot immediately");
        assert!(!u.has_body(id, file));
        unsafe { build_rir(up, closure) }.unwrap();
        let retired = std::sync::Arc::downgrade(u.fns[closure as usize].meta().rir.as_ref().unwrap());
        let dropped = unsafe { settle_drop(up) };
        assert!(dropped.fns >= 1);
        assert!(u.fns[id as usize].meta().rir.is_none());
        assert!(u.fns[closure as usize].meta().rir.is_none());
        assert!(retired.upgrade().is_some(), "unlinking must defer destruction until after unlocking");
        (verify, rir, calls, closure, closure_rir, dropped, retired)
    });
    dropped.release();
    crate::owner::call(crate::owner::Class::Program, || {
        assert!(retired.upgrade().is_none(), "retired RIR must actually be released off the unit lock");
        assert_eq!(u.fns[id as usize].meta().calls, calls);
        assert!(!u.has_body(id, file));
        // Rebuild the closure FIRST: its compiled parent no longer has a checked body or RIR.
        unsafe { build_rir(up, closure) }.unwrap();
        assert_eq!(u.fns[closure as usize].meta().rir.as_ref().unwrap().dump(), closure_rir);
        let rebuilt = unsafe { compile_fn(up, id) }.unwrap();
        assert_eq!(u.fns[id as usize].meta().rir.as_ref().unwrap().dump(), rir);
        assert_eq!(rebuilt.0, first.0, "O1 machine code changed after settle");
        assert_eq!(verify.verify_entry(&u, id, &rebuilt.0, &rebuilt.2), Some(true), "cache verify after settle");
        unsafe { settle_drop(up) };
    });
    assert!(unsafe { compile_tier1(up, id) }, "O3 must rebuild settled RIR");
    crate::owner::call(crate::owner::Class::Program, || {
        unsafe { settle_drop(up) };
        assert!(!u.has_body(id, file));
    });
    // Apply a real edit after eviction; old compiled closures still rebuild from old text.
    let outcome = unsafe { crate::reload::apply(up, vec![crate::reload::Edit {
        file, path: path.to_str().unwrap().to_string(), src: source.replace("*v + 7", "*v + 9").into_bytes(),
    }]) };
    assert_eq!(outcome.rung, crate::reload::Rung::Patch, "{:?}", outcome.lines);
    crate::owner::call(crate::owner::Class::Program, || {
        assert!(u.has_body(id, file), "reload must preserve the old closure owner");
        u.fns[closure as usize].meta_mut().rir = None;
        unsafe { build_rir(up, closure) }.unwrap();
        assert_eq!(u.fns[closure as usize].meta().rir.as_ref().unwrap().dump(), closure_rir);
        // Unit normally lives to process exit; leak it here to avoid tearing down process-global
        // JIT workers from this test. The test process releases its executable reservation.
        std::mem::forget(u);
    });
    std::fs::remove_file(path).unwrap();
    // Keep the isolated cache for inspection; it lives under the OS temporary directory.
}

#[test]
fn round23_fnptr_keys_preserve_receiver_abi() {
    isolated_test!(round23_fnptr_keys_preserve_receiver_abi);
    use relax_types::instance::ShimKind;
    let tcx = Tcx::new();
    let pointer = tcx.tys.intern(TyKind::FnPtr(tcx.tys.mk_list(&[tcx.tys.u32_]), tcx.tys.u32_, crate::types::FnHeader::RUST, 0));
    let tuple = tcx.tys.intern(TyKind::Tuple(tcx.tys.mk_list(&[tcx.tys.u32_])));
    let key = |method| FnKey::Shim(ShimInstance { kind: ShimKind::FnPtr(DefId(method), pointer), args: vec![pointer, tuple] });
    let mut map = std::collections::HashMap::new();
    for method in 0..3 { assert!(map.insert(key(method), method).is_none()); }
    for method in 0..3 { assert_eq!(map[&key(method)], method); }
}

#[test]
fn round42_const_and_build_cancellation_are_retryable() {
    const CHILD: &str = "RELAX_CONST_PREEMPT_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let status = crate::test_child::status(std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "jit::settle_tests::round42_const_and_build_cancellation_are_retryable", "--test-threads=1"])
            .env(CHILD, "1"));
        assert!(status.success());
        return;
    }
    crate::borrowck::lazy::disable_gandalf();
    let dir = std::env::temp_dir().join(format!("relax-preempt-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("lib.rs");
    std::fs::write(&path, "#![no_std]\nconst fn width() -> u32 { 3 } const VALUE: u32 = width(); fn target() -> u32 { width() }").unwrap();
    let session = std::sync::Arc::new(crate::Session::default());
    let mut prog = Program::new(&session);
    prog.load_crate("preempt", path.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
    let mut tcx = Tcx::new(); tcx.collect(&prog);
    let mut u = Unit::new(prog, tcx, 0);
    let up = &mut *u as *mut Unit;
    let named = |name| u.prog.defs.iter().enumerate().find_map(|(i, _)| (u.prog.name(DefId(i as u32)) == name).then_some(DefId(i as u32))).unwrap();
    let value = named("VALUE"); let target = named("target");
    let env = crate::tcx::TypingEnv::fully_monomorphized(&u.prog);
    u.tcx.type_of(&u.prog, value).unwrap();
    // Enter the cancellation condition only after the query has reached the native provider.
    fn cancel_provider(context: usize, env: crate::tcx::TypingEnv, def: DefId, args: &[crate::consts::GenericArg]) -> crate::const_eval::EvalToValTreeResult {
        let _writer = crate::preempt::WriterWaiting::new();
        let _p = crate::preempt::Preemptible::on();
        const_eval_to_valtree(context, env, def, args)
    }
    let original = u.tcx.const_eval_provider.unwrap();
    u.tcx.const_eval_provider.as_mut().unwrap().evaluate = cancel_provider;
    for depth in [0, 2] {
        let body = || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| u.tcx.const_eval_resolve(&u.prog, env, value, &[])));
            assert!(result.is_err_and(|p| crate::preempt::is_preempted(&*p)));
            assert!(!u.tcx.const_was_evaluated(value));
            assert!(!u.consts.contains_key(&(value, vec![])));
            assert!(!u.const_failed.contains(&(value, vec![])));
            assert_eq!(u.tcx.dcx.err_count(), 0);
            assert!(u.errors.is_empty());
        };
        // depth 0: no unit call; depth 2: two nested ones
        if depth == 0 { body() } else { crate::owner::call(crate::owner::Class::Program, || crate::owner::call(crate::owner::Class::Program, body)) }
    }
    u.tcx.const_eval_provider = Some(original);
    let value = u.tcx.const_eval_resolve(&u.prog, env, value, &[]).unwrap();
    assert_eq!(value.try_to_leaf().unwrap().to_bits(4), 3);
    crate::owner::call(crate::owner::Class::Program, || {
        let id = u.fn_id(FnKey::Inst(target, vec![]));
        let writer = crate::preempt::WriterWaiting::new();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _p = crate::preempt::Preemptible::on();
            unsafe { build_rir_mode(up, id, RirMode::Tier0) }
        }));
        assert!(result.is_err_and(|p| crate::preempt::is_preempted(&*p)));
        assert!(!u.fns[id as usize].is_building());
        assert!(u.fns[id as usize].meta().build_err.is_none());
        assert!(u.fns[id as usize].meta().rir.is_none());
        assert!(BUILD_STACK.with(|s| s.borrow().is_empty()));
        drop(writer);
        unsafe { build_rir_mode(up, id, RirMode::Tier0) }.unwrap();
        assert!(u.fns[id as usize].meta().rir.is_some());
    });
}

#[test]
fn round50_initializer_reload_policy() {
    const CHILD: &str = "RELAX_R50_INITIALIZER_CHILD";
    let Ok(case) = std::env::var(CHILD) else {
        // (R2, lead decision 52: a foldable const read only by an ordinary fn, and a static,
        // stay on the per-file path)
        for case in ["body", "refuse", "literal", "static", "static_unused"] {
            let result = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "jit::settle_tests::round50_initializer_reload_policy", "--nocapture", "--test-threads=1"])
                .env(CHILD, case).env("RELAX_CACHE", "off").env("RELAX_GANDALF", "0"));
            assert!(result.status.success(), "{case}: {}\n{}", String::from_utf8_lossy(&result.stdout), String::from_utf8_lossy(&result.stderr));
        }
        return;
    };
    crate::borrowck::lazy::disable_gandalf();
    let source = "#![no_std] const VALUE: u32 = 3; static TABLE: [u32; 2] = [5, 6]; static UNUSED: u32 = compute(); const fn compute() -> u32 { 4 } fn read(out: *mut u32) { unsafe { *out = VALUE; } } fn table(out: *mut u32) { unsafe { *out = TABLE[0]; } }";
    let path = std::env::temp_dir().join(format!("relax-r50-init-{}.rs", std::process::id()));
    std::fs::write(&path, source).unwrap();
    let mut session = crate::Session::default();
    // R2 cases keep the default constant evaluation: a foldable initializer is folded, never
    // executed (with CTFE off every initializer runs as code, which is T11's subject)
    if !matches!(case.as_str(), "literal" | "static" | "static_unused") { session.options.ctfe = crate::options::Ctfe::Off; }
    session.options.opt = vec!["-inline".into()];
    let session = std::sync::Arc::new(session);
    let mut prog = Program::new(&session);
    prog.load_crate("reload_init", path.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
    let other_path = path.with_extension("other.rs");
    std::fs::write(&other_path, "#![no_std] fn unrelated() { let _x = 0u32; }").unwrap();
    prog.load_crate("unrelated", other_path.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
    std::fs::remove_file(other_path).unwrap();
    let named = |name| prog.defs.iter().enumerate().find_map(|(i, _)| (prog.name(DefId(i as u32)) == name).then_some(DefId(i as u32))).unwrap();
    let (value, read, unrelated, table) = (named("VALUE"), named("read"), named("unrelated"), named("table"));
    let mut tcx = Tcx::new(); tcx.collect(&prog);
    let mut u = Unit::new(prog, tcx, 0);
    let up = &mut *u as *mut Unit;
    let other_before = u.tcx.typeck(&u.prog, unrelated);
    assert!(other_before.errors.is_empty(), "{:?}", other_before.errors);
    let entry = u.entry(u.fn_id(FnKey::Inst(read, vec![])));
    let mut result = 0u32;
    unsafe { call_jit(up, entry, &mut result as *mut u32 as u64).unwrap_or_else(|p| panic!("{}", p.message)); }
    assert_eq!(result, 3);
    // TABLE's storage exists from here on (R2: its initializer is never run again)
    let table_entry = u.entry(u.fn_id(FnKey::Inst(table, vec![])));
    unsafe { call_jit(up, table_entry, &mut result as *mut u32 as u64).unwrap_or_else(|p| panic!("{}", p.message)); }
    assert_eq!(result, 5);
    let old_addr = u.const_addr(value, vec![]).unwrap();
    let runs = u.stats.ctfe_code;
    let (candidate, expected) = match case.as_str() {
        "literal" => (source.replace("= 3;", "= 2 + 2;"), crate::reload::Rung::Patch),
        // a placed static holds the value its old initializer made (it runs once): the restart
        // rung (5917e451a0, live: initializer edits take effect or restart in place)
        "static" => (source.replace("[5, 6]", "[7, 8]"), crate::reload::Rung::Restart),
        "static_unused" => (source.replace("UNUSED: u32 = compute();", "UNUSED: u32 = compute() + 1;"), crate::reload::Rung::Patch),
        "nonfoldable" => (source.replace("= 3;", "= compute();"), crate::reload::Rung::Restart),
        "body" => (source.replace("unsafe {", "let _x = 1u32; unsafe {"), crate::reload::Rung::Patch),
        "refuse" => (source.replace("unsafe {", "let _x: u8 = true; unsafe {"), crate::reload::Rung::Refuse),
        "inline" => (source.replace("*out = VALUE", "*out = const { compute() }"), crate::reload::Rung::Restart),
        "inline_literal" => (source.replace("*out = VALUE", "*out = const { 3u32 }"), crate::reload::Rung::Patch),
        _ => unreachable!(),
    };
    let outcome = unsafe { crate::reload::apply(up, vec![crate::reload::Edit { file: u.prog.def(read).file, path: path.to_string_lossy().into_owned(), src: candidate.into_bytes() }]) };
    assert_eq!(outcome.rung, expected, "{:?}", outcome.lines);
    assert_eq!(u.stats.ctfe_code, runs, "transaction executed pending code");
    unsafe { call_jit(up, entry, &mut result as *mut u32 as u64).unwrap_or_else(|p| panic!("{}", p.message)); }
    assert_eq!(result, if case == "literal" { 4 } else { 3 });
    if case == "body" || case == "refuse" {
        assert_eq!(u.const_addr(value, vec![]), Some(old_addr), "ordinary body edit invalidated constant storage");
    }
    if matches!(case.as_str(), "body" | "refuse" | "literal" | "static") {
        assert!(std::sync::Arc::ptr_eq(&other_before, &u.tcx.typeck(&u.prog, unrelated)), "other-file typeck recomputed");
    }
    if case == "static_unused" {
        // no storage, not literal, no scalar fold: the round-51 CTFE-relevant path (full publication)
        assert!(!std::sync::Arc::ptr_eq(&other_before, &u.tcx.typeck(&u.prog, unrelated)), "an unfoldable static without storage took the per-file path");
    }
    if let Some(undo) = outcome.undo { unsafe { crate::reload::rollback(up, undo, "test") }.unwrap(); }
    unsafe { call_jit(up, entry, &mut result as *mut u32 as u64).unwrap_or_else(|p| panic!("{}", p.message)); }
    assert_eq!(result, 3);
    assert_eq!(u.const_addr(value, vec![]), Some(old_addr));
    if matches!(case.as_str(), "body" | "refuse" | "literal" | "static") {
        assert!(std::sync::Arc::ptr_eq(&other_before, &u.tcx.typeck(&u.prog, unrelated)), "rollback recomputed other-file typeck");
    }
    std::fs::remove_file(path).unwrap();
}

/// Live edits grow the compiler arena by what each version keeps (the edited file's text, tokens
/// and tree stay for the code and closures of that version), never by more per edit as edits
/// pile up: a patch's working state goes when it is installed.
#[test]
fn edit_cost_does_not_grow_with_edits() {
    const CHILD: &str = "RELAX_EDIT_COST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "jit::settle_tests::edit_cost_does_not_grow_with_edits", "--nocapture", "--test-threads=1"])
            .env(CHILD, "1").env("RELAX_CACHE", "off").env("RELAX_GANDALF", "0"));
        assert!(output.status.success(), "{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        return;
    }
    crate::borrowck::lazy::disable_gandalf();
    let source = |n: u32| format!("#![no_std] fn helper(x: u32) -> u32 {{ x * 3 + 1 }} fn read(out: *mut u32) {{ unsafe {{ *out = helper({n}); }} }}");
    let path = std::env::temp_dir().join(format!("relax-edit-cost-{}.rs", std::process::id()));
    std::fs::write(&path, source(0)).unwrap();
    let mut session = crate::Session::default();
    session.options.opt = vec!["-inline".into()];
    let session = std::sync::Arc::new(session);
    let mut prog = Program::new(&session);
    prog.load_crate("edit_cost", path.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
    let read = prog.defs.iter().enumerate().find_map(|(i, _)| (prog.name(DefId(i as u32)) == "read").then_some(DefId(i as u32))).unwrap();
    let mut tcx = Tcx::new(); tcx.collect(&prog);
    let mut u = Unit::new(prog, tcx, 0);
    let up = &mut *u as *mut Unit;
    let entry = u.entry(u.fn_id(FnKey::Inst(read, vec![])));
    let mut result = 0u32;
    unsafe { call_jit(up, entry, &mut result as *mut u32 as u64).unwrap_or_else(|p| panic!("{}", p.message)); }
    assert_eq!(result, 1);
    // the compiler arena's live bytes after edit k (the calling thread's chunks handed back)
    let live = || {
        crate::zone_alloc::compiler_hand_back();
        crate::owner::call(crate::owner::Class::Program, crate::zone_alloc::compiler_hand_back);
        crate::zone_alloc::compiler_stats().1
    };
    let mut at = Vec::new();
    for k in 1..=40u32 {
        let file = u.prog.def(read).file;
        let outcome = unsafe { crate::reload::apply(up, vec![crate::reload::Edit { file, path: path.to_string_lossy().into_owned(), src: source(k).into_bytes() }]) };
        assert_eq!(outcome.rung, crate::reload::Rung::Patch, "{:?}", outcome.lines);
        unsafe { call_jit(up, entry, &mut result as *mut u32 as u64).unwrap_or_else(|p| panic!("{}", p.message)); }
        assert_eq!(result, k * 3 + 1, "edit {k} runs");
        at.push(live());
    }
    // after the first edits warm the reload machinery up, edits 25-40 may not add more than
    // edits 10-25 did (with slack for one chunk's rounding): a cost per edit that grows with
    // the edits before it (state copied or re-kept per edit) shows here
    let (earlier, later) = (at[24].saturating_sub(at[9]), at[39].saturating_sub(at[24]));
    eprintln!("compiler arena live after edits 10/25/40: {} / {} / {} bytes", at[9], at[24], at[39]);
    assert!(later <= earlier + (64 << 10), "the compiler arena grows faster with every edit: +{earlier} bytes over edits 10-25, +{later} over edits 25-40");
    std::fs::remove_file(path).unwrap();
}

#[test]
fn round50_opaque_body_invalidates_solver_answer() {
    const CHILD: &str = "RELAX_R50_OPAQUE_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "jit::settle_tests::round50_opaque_body_invalidates_solver_answer", "--nocapture", "--test-threads=1"])
            .env(CHILD, "1").env("RELAX_CACHE", "off").env("RELAX_GANDALF", "0"));
        assert!(output.status.success(), "{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        return;
    }
    crate::borrowck::lazy::disable_gandalf();
    let source = "#![no_std] trait Marker {} impl Marker for u8 {} impl Marker for u32 {} fn owner() -> impl Marker { 1u8 }";
    let path = std::env::temp_dir().join(format!("relax-r50-opaque-{}.rs", std::process::id()));
    std::fs::write(&path, source).unwrap();
    let session = std::sync::Arc::new(crate::Session::default());
    let mut prog = Program::new(&session);
    let krate = prog.load_crate("reload_opaque", path.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
    let owner = prog.defs.iter().enumerate().find_map(|(i, _)| (prog.name(DefId(i as u32)) == "owner").then_some(DefId(i as u32))).unwrap();
    let opaque = prog.opaque_types_defined_by[&owner][0];
    let (module, name) = (prog.crates[krate as usize].root_mod, prog.def(owner).name);
    let mut tcx = Tcx::new(); tcx.collect(&prog);
    let mut u = Unit::new(prog, tcx, 0);
    let up = &mut *u as *mut Unit;
    let hidden = |u: &Unit, opaque: DefId| {
        let alias = u.tcx.alias_ty_with_args(crate::types::AliasTyKind::Opaque { def_id: opaque }, &[]);
        u.tcx.try_normalize_erasing_regions(&u.prog, crate::tcx::TypingEnv::fully_monomorphized(&u.prog), alias).unwrap()
    };
    // the opaque type of the `owner` the program names now
    let current = |u: &Unit| u.prog.opaque_types_defined_by[&u.prog.mods[module as usize].values[&name]][0];
    assert_eq!(hidden(&u, opaque), u.tcx.tys.u8_);
    let outcome = unsafe { crate::reload::apply(up, vec![crate::reload::Edit { file: u.prog.def(owner).file, path: path.to_string_lossy().into_owned(), src: source.replace("1u8", "2u32").into_bytes() }]) };
    assert_eq!(outcome.rung, crate::reload::Rung::Patch, "{:?}", outcome.lines);
    // a fn returning an opaque type is replaced when its body changes (its callers' code is built
    // for the type the body makes): the new one's opaque reveals the new body's type, the old
    // one's (the code built before the edit) its own
    let replaced = current(&u);
    assert_ne!(replaced, opaque);
    assert_eq!(hidden(&u, replaced), u.tcx.tys.u32_);
    assert_eq!(hidden(&u, opaque), u.tcx.tys.u8_);
    unsafe { crate::reload::rollback(up, outcome.undo.unwrap(), "test") }.unwrap();
    assert_eq!(current(&u), opaque);
    assert_eq!(hidden(&u, opaque), u.tcx.tys.u8_);
    std::fs::remove_file(path).unwrap();
}

// T11: reload evaluates candidates with running native code; owner: codegen2.
#[test]
fn round50_foldable_const_with_native_dependent() {
    const CHILD: &str = "RELAX_R50_FOLDED_DEPENDENT_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "jit::settle_tests::round50_foldable_const_with_native_dependent", "--nocapture", "--test-threads=1"])
            .env(CHILD, "1").env("RELAX_CACHE", "off").env("RELAX_GANDALF", "0"));
        assert!(output.status.success(), "{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        return;
    }
    crate::borrowck::lazy::disable_gandalf();
    let source = "#![no_std] const BASE: usize = 3; const fn width() -> usize { BASE } const VALUE: usize = width(); fn probe() { let _: [u8; VALUE] = [0; 3]; }";
    let path = std::env::temp_dir().join(format!("relax-r50-folded-dependent-{}.rs", std::process::id()));
    std::fs::write(&path, source).unwrap();
    let mut session = crate::Session::default();
    session.options.ctfe = crate::options::Ctfe::Off;
    session.options.opt = vec!["-inline".into()];
    let session = std::sync::Arc::new(session);
    let mut prog = Program::new(&session);
    prog.load_crate("folded_dependent", path.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
    let probe = prog.defs.iter().enumerate().find_map(|(i, _)| (prog.name(DefId(i as u32)) == "probe").then_some(DefId(i as u32))).unwrap();
    let mut tcx = Tcx::new(); tcx.collect(&prog);
    let mut u = Unit::new(prog, tcx, 0);
    let up = &mut *u as *mut Unit;
    let before = u.tcx.typeck(&u.prog, probe);
    assert!(before.errors.is_empty(), "{:?}", before.errors);
    let runs = u.stats.ctfe_code;
    assert!(runs > 0);
    let outcome = unsafe { crate::reload::apply(up, vec![crate::reload::Edit { file: u.prog.def(probe).file, path: path.to_string_lossy().into_owned(), src: source.replace("= 3;", "= 4;").replace("[0; 3]", "[0; 4]").into_bytes() }]) };
    eprintln!("foldable dependency: {:?}: {:?}; native executions {} -> {}", outcome.rung, outcome.lines, runs, u.stats.ctfe_code);
    assert_eq!(outcome.rung, crate::reload::Rung::Restart, "RELOAD' must protect the type sized by the native dependent: {:?}", outcome.lines);
    assert_eq!(u.stats.ctfe_code, runs, "pending initializer executed during reload");
    assert!(u.tcx.typeck(&u.prog, probe).errors.is_empty());
    std::fs::remove_file(path).unwrap();
}

// T11: new inline constants reach native CTFE during the reload transaction.
// Owner: codegen2; retained separately so ordinary body checks remain enabled.
#[test]
fn round50_inline_const_reload() {
    let result = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "jit::settle_tests::round50_initializer_reload_policy", "--nocapture", "--test-threads=1"])
        .env("RELAX_R50_INITIALIZER_CHILD", "inline_literal").env("RELAX_CACHE", "off").env("RELAX_GANDALF", "0"));
    assert!(result.status.success(), "{}\n{}", String::from_utf8_lossy(&result.stdout), String::from_utf8_lossy(&result.stderr));
}

#[test]
fn live_reentry_rebuilds_an_inlined_chain_without_guards() {
    isolated_test!(live_reentry_rebuilds_an_inlined_chain_without_guards);
    crate::borrowck::lazy::disable_gandalf();
    let source = "#![no_std]
        #[inline(always)] fn leaf(x: u32) -> u32 { x ^ 42 }
        #[inline(always)] fn middle(x: u32) -> u32 { leaf(x) ^ 1 }
        pub fn run(out: &mut u32) { *out = middle(*out); }";
    let mut session = crate::Session::default();
    session.options.live = true;
    session.options.ctfe = crate::options::Ctfe::Off;
    let (mut u, ids) = tests::unit_of_session("live_reentry", source, &["leaf", "middle", "run"], session);
    let [leaf, middle, host] = ids[..] else { unreachable!() };
    let up = &mut *u as *mut Unit;
    // SAFETY: this isolated test owns the runtime through every build, call and edit.
    unsafe { set_runtime_unit(up); }
    owner::call(owner::Class::Program, || {
        for &id in &ids {
            assert!(u.patchable(id));
            assert!(patch_flag(&u, id).is_none() && copy_ver(&u, id).is_none());
            // SAFETY: the owner holds the pinned unit for the entire build.
            let (code, pc, relocs) = unsafe { compile_fn(up, id) }.unwrap();
            assert_eq!(guard_reads(&u, guard_symbols(&relocs)), (Vec::new(), Vec::new()));
            u.install(id, &code, &relocs, pc, 0).unwrap();
        }
    });
    // SAFETY: no other build is in flight on this test's unit.
    for id in [middle, host] { assert!(unsafe { compile_tier1(up, id) }); }
    assert!(u.copies_of(leaf).contains(&middle));
    assert!(u.copies_of(middle).contains(&host));
    assert!(u.copy_hosts_of(leaf).is_empty() && u.copy_hosts_of(middle).is_empty());
    let entry = u.entry(host);
    let run = || {
        let mut x = 1u32;
        // SAFETY: the entry has the fixture's single mutable reference ABI.
        unsafe { call_jit(up, entry, &mut x as *mut u32 as u64) }.unwrap_or_else(|p| panic!("{}", p.message));
        x
    };
    assert_eq!(run(), 42);
    let before = [middle, host].map(|id| u.fns[id as usize].code);
    let file = u.fns[leaf as usize].file;
    let edit = crate::reload::Edit {
        file, path: u.prog.file_paths[file as usize].clone(), src: source.replace("42", "73").into_bytes(),
    };
    // SAFETY: both calls use the same live unit and the edit is synchronous.
    let outcome = unsafe { crate::reload::apply(up, vec![edit]) };
    assert_eq!(outcome.rung, crate::reload::Rung::Patch, "{:?}", outcome.lines);
    for (id, old) in [middle, host].into_iter().zip(before) {
        assert_ne!(u.fns[id as usize].code, old, "stale host {id}");
    }
    assert_eq!(u.entry(host), entry);
    assert_eq!(run(), 73);
    // SAFETY: all synchronous calls above have returned.
    unsafe { clear_runtime_unit_for_test(up); }
}

#[test]
fn live_o3_split_keeps_the_saved_host_current() {
    const CHILD: &str = "RELAX_TEST_OUTLINE_OPT";
    let Ok(tokens) = std::env::var(CHILD) else {
        // Exercise both forms of the guarded path, in the host and outlined.
        for opt in ["+guard", "+guard,+outline"] {
            let result = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "jit::settle_tests::live_o3_split_keeps_the_saved_host_current", "--nocapture"])
                .env(CHILD, opt).env("RELAX_OPT", opt).env("RELAX_CACHE", "off").env("RELAX_O3_STATS", "1")
                .env("RELAX_DUMP_RIR", "split_live::caller")
                .env("RELAX_GANDALF", "0").env_remove("RELAX_OUTLINE_WHOLE"));
            let stderr = String::from_utf8_lossy(&result.stderr);
            let stdout = String::from_utf8_lossy(&result.stdout);
            assert!(result.status.success() && stdout.contains("1 passed"), "RELAX_OPT={opt}\n{stdout}\n{stderr}");
            if opt == "+guard,+outline" {
                assert!(stderr.contains("Call(Part(Some(0)),"), "O3 must pass exit zero as an immediate\n{stderr}");
            }
            for line in stderr.lines().filter(|l| l.starts_with("relax o3-stats: outline ")) { eprintln!("{line}"); }
        }
        return;
    };
    crate::borrowck::lazy::disable_gandalf();
    std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    let dir = std::env::temp_dir().join(format!("relax-outline-live-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("input.rs");
    // Only the range starts at zero. O3 used to keep that initializer live for exit zero.
    let source = "#[inline] pub fn leaf(x: u32) -> u32 { (x << 1) ^ (x >> 3) ^ 7 }\n\
        pub fn caller(out: &mut u32) { let n = *out; let mut s = 1u32; for i in 0..n { s = s.wrapping_add(leaf(i)); } *out = s; }\nfn main() {}";
    std::fs::write(&path, source).unwrap();
    let mut session = crate::Session::default();
    session.options.live = true;
    session.options.opt = tokens.split(',').filter(|s| !s.is_empty()).map(str::to_owned).collect();
    let (prog, core, krate) = crate::load_with_std(&std::sync::Arc::new(session), path.to_str().unwrap(), "split_live", false).unwrap();
    let [leaf, caller] = ["leaf", "caller"].map(|name| prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = DefId(i as u32);
        (d.krate == krate && prog.name(id) == name).then_some(id)
    }).unwrap());
    let file = prog.def(leaf).file;
    let mut tcx = Tcx::new();
    tcx.collect(&prog);
    assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
    let mut u = Unit::new(prog, tcx, core);
    let up = &mut *u as *mut Unit;
    unsafe { UNIT = up };
    let caller = crate::owner::call(crate::owner::Class::Program, || {
        let ids = [leaf, caller].map(|d| u.fn_id(FnKey::Inst(d, vec![])));
        for id in ids {
            let (code, map, relocs) = unsafe { compile_fn(up, id) }.unwrap();
            u.install(id, &code, &relocs, map, 0).unwrap();
        }
        ids[1]
    });
    assert!(unsafe { compile_tier1(up, caller) }, "the live O3 host installs");
    tier1_stats_report();
    let host = &u.fns[caller as usize];
    let saved = host.code;
    let end = saved + u64::from(host.code_len);
    {
        let tables = u.code.read().unwrap();
        assert!(crate::invalid::group_of(&u, caller, 0, &[]).is_none(), "the fresh host uses the hot code chunk");
        assert_eq!(tables.version_of(saved).map(|(v, n, _)| (v, n)), Some((2, 2)), "one baseline and one hot install");
        let part = tables.function_base(saved, end - 1);
        if tokens == "+guard,+outline" {
            assert!(part > saved && part < end, "the joined continuation has its own function base");
            assert_eq!(tables.function_base(saved, part - 1), saved);
            assert_eq!(tables.function_base(saved, part), part);
        } else {
            assert_eq!(part, saved, "the in-function build keeps its patched path in the function");
            let mut split = false;
            host.meta().pc_map.each(|off, pos| { split |= off != u32::MAX && relax_backend::rir::pos_patched(pos); true });
            assert!(split, "the in-function build has a patched path");
        }
    }
    let run_saved = || {
        let mut result = 100u32;
        unsafe { call_jit(up, saved, &mut result as *mut u32 as u64) }.unwrap_or_else(|p| panic!("{}", p.message));
        result
    };
    assert_eq!(run_saved(), 1 + 9984);
    let outcome = unsafe { crate::reload::apply(up, vec![crate::reload::Edit {
        file, path: path.to_string_lossy().into_owned(), src: source.replace("(x << 1) ^ (x >> 3) ^ 7", "((x << 1) ^ (x >> 3) ^ 7) + 1").into_bytes(),
    }]) };
    assert_eq!(outcome.rung, crate::reload::Rung::Patch, "{:?}", outcome.lines);
    assert_eq!(run_saved(), 1 + 10084, "the original host reaches the patched leaf");
    unsafe { UNIT = std::ptr::null_mut() };
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn outline_requested_needs_plus_outline_without_minus() {
    for (live, tokens, on) in [
        (true, "", false), (true, "+outline", false), (true, "+guard", false),
        (true, "+guard,+outline", true), (true, "+guard,+outline,-outline", false),
        (true, "-outline", false), (false, "+guard,+outline", false),
    ] {
        let mut session = crate::Session::default();
        session.options.live = live;
        session.options.opt = tokens.split(',').filter(|s| !s.is_empty()).map(str::to_owned).collect();
        assert_eq!(outline_requested(&session.options), on, "live={live} RELAX_OPT={tokens}");
    }
}

#[test]
fn part_flag_misses_register_each_slot_once() {
    use relax_backend::rir::{part_trailer_words, unwind_info_words, Reloc, RelocAt, RelocKind};
    isolated_test!(part_flag_misses_register_each_slot_once);
    std::env::set_var("RELAX_O3_STATS", "1");
    let path = std::env::temp_dir().join(format!("relax-part-flags-{}.rs", std::process::id()));
    std::fs::write(&path, "#![no_std] fn early() {} fn late() {} fn listed() {} fn host() {}").unwrap();
    let mut session = crate::Session::default();
    session.options.live = true;
    session.options.opt.push("+guard".into());
    let session = std::sync::Arc::new(session);
    let mut prog = Program::new(&session);
    prog.load_crate("part_flags", path.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
    let defs = ["early", "late", "listed", "host"].map(|name| prog.defs.iter().enumerate()
        .find_map(|(i, _)| (prog.name(DefId(i as u32)) == name).then_some(DefId(i as u32))).unwrap());
    let mut tcx = Tcx::new();
    tcx.collect(&prog);
    let mut u = Unit::new(prog, tcx, 0);
    crate::owner::call(crate::owner::Class::Program, || {
        let [early, late, listed, host] = defs.map(|d| u.fn_id(FnKey::Inst(d, vec![])));
        let flag = |at, slot| RelocAt { at, kind: RelocKind::Pool64, target: Reloc::Sym(patch_flag(&u, slot).unwrap()) };
        let relocs = [flag(0, host), flag(16, early), flag(24, early), flag(32, late), flag(40, listed), flag(48, host)];
        let mut words = vec![0u32; 12];
        let trailer = unwind_info_words(&[], &[], &[], 16);
        words.extend(&trailer);
        words.extend(&trailer);
        words.extend(part_trailer_words(16, trailer.len()));
        let code: Vec<_> = words.into_iter().flat_map(u32::to_le_bytes).collect();
        let ver = |u: &Unit| unsafe { (*tier_rec(&u.slots, host).add((TIER_COPY / 8) as usize)).load(Ordering::Acquire) };
        set_patched(&mut u, early);
        let mut inlined = vec![listed];
        let n = append_part_flags(&u, &code, &relocs, &mut inlined);
        assert_eq!(n, 2, "only distinct missing flags in P's range");
        assert_eq!(inlined, [listed, early, late]);
        assert_eq!(ver(&u), 0, "checking a candidate does not register it");
        register_part_flags(&mut u, host, &inlined[inlined.len() - n..]);
        assert_eq!(TIER1_STATS.lock().unwrap().as_ref().unwrap().outline[&("flag miss", "absent from inlined")].0, 2);
        assert_eq!(ver(&u), 1, "a pre-set flag moves the host once");
        set_patched(&mut u, late);
        assert_eq!(ver(&u), 2, "a later patch moves the registered host");
        for c in [early, late] {
            assert_eq!(u.copy_hosts_of(c).as_ref(), [host]);
            assert_eq!(u.copies_of(c).as_ref(), [host]);
        }
    });
    std::fs::remove_file(path).unwrap();
}

#[test]
fn copy_versions_move_with_the_flags_their_code_reads() {
    isolated_test!(copy_versions_move_with_the_flags_their_code_reads);
    // Copy versions (note_guard_reads): code that reads patch flags notes the copy versions it
    // reads under each. A flag set before the install moves them at the install (a callee patched
    // before it is caught), one set after moves them at the patch (set_patched); a slot whose code
    // reads no flag that was set keeps its version. P's flag and the host exit's copy version
    // pair only when scanned in one relocation list, whether the patch precedes or follows
    // the scan. The disk cache never stores code naming a version that moved: a later session's
    // starts at 0 and would reach the value again while the code's copies may be stale.
    // Control: the same record naming a version at 0 is encoded.
    crate::borrowck::lazy::disable_gandalf();
    std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    let dir = std::env::temp_dir().join(format!("relax-copy-versions-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("input.rs"), concat!(
        "pub fn hot(out: &mut u32) { *out = 7; }\npub fn cool(out: &mut u32) { *out = 8; }\n",
        "pub fn early() {}\npub fn late() {}\npub fn split_leaf() {}\npub fn split_host() {}\n",
        "pub fn joined_leaf() {}\npub fn joined_host() {}\npub fn later_host() {}\nfn main() {}\n",
    )).unwrap();
    std::env::set_var("RELAX_CACHE_DIR", dir.join("cache"));
    let session = std::sync::Arc::new(crate::Session::default());
    let (prog, core, krate) = crate::load_with_std(&session, dir.join("input.rs").to_str().unwrap(), "copy_versions", false).unwrap();
    let def = |name: &str| prog.defs.iter().enumerate().find_map(|(i, d)| (d.krate == krate && prog.name(DefId(i as u32)) == name).then_some(DefId(i as u32))).unwrap();
    let defs = ["hot", "cool", "early", "late", "split_leaf", "split_host", "joined_leaf", "joined_host", "later_host"].map(def);
    let mut tcx = Tcx::new();
    tcx.collect(&prog);
    assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
    let mut u = Unit::new(prog, tcx, core);
    let up = &mut *u as *mut Unit;
    let (split, joined_before, joined_after, already_set) = crate::owner::call(crate::owner::Class::Program, || {
        let [hot, cool, early, late, split_leaf, split_host, joined_leaf, joined_host, later_host] =
            defs.map(|d| u.fn_id(FnKey::Inst(d, Vec::new())));
        let at = |u: &Unit, id: u32, off: i64| {
            let s = loop_counter_sym(u, id);
            relax_backend::rir::Sym { id: s.id, off: s.off + off }
        };
        let ver = |u: &Unit, id: u32| unsafe { (*tier_rec(&u.slots, id).add((TIER_COPY / 8) as usize)).load(Ordering::Acquire) };
        set_patched(&mut u, early);
        let reads = [at(&u, early, PATCH_FLAG_OFF), at(&u, late, PATCH_FLAG_OFF), at(&u, hot, COPY_VER_OFF)];
        note_guard_reads(&mut u, reads.into_iter());
        assert_eq!(ver(&u, hot), 1, "a callee patched before the install is caught at it");
        set_patched(&mut u, late);
        assert_eq!(ver(&u, hot), 2, "a callee patched after the install moves the version at the patch");
        let reads = [at(&u, cool, COPY_VER_OFF)];
        note_guard_reads(&mut u, reads.into_iter());
        assert_eq!(ver(&u, cool), 0, "code that reads no flag keeps its version");

        let flag = at(&u, split_leaf, PATCH_FLAG_OFF);
        let version = at(&u, split_host, COPY_VER_OFF);
        note_guard_reads(&mut u, [flag].into_iter());
        note_guard_reads(&mut u, [version].into_iter());
        set_patched(&mut u, split_leaf);
        let split = ver(&u, split_host);

        let flag = at(&u, joined_leaf, PATCH_FLAG_OFF);
        let version = at(&u, joined_host, COPY_VER_OFF);
        note_guard_reads(&mut u, [flag, version].into_iter());
        let joined_before = ver(&u, joined_host);
        set_patched(&mut u, joined_leaf);
        let joined_after = ver(&u, joined_host);

        let version = at(&u, later_host, COPY_VER_OFF);
        note_guard_reads(&mut u, [flag, version].into_iter());
        let already_set = ver(&u, later_host);

        let mut cache = crate::cache::Cache::open(&u, crate::cache::Mode::ReadOnly).unwrap();
        cache.mode = crate::cache::Mode::On;
        u.cache = Some(Box::new(crate::cache::CacheCell::new(cache)));
        for (id, stored) in [(cool, true), (hot, false)] {
            let built = unsafe { compile_fn_with_features(up, id) }.unwrap();
            // the code with a pool word naming the slot's copy version (unlinked: zero)
            let mut code = built.0.clone();
            let word = code.len() as u32;
            code.extend([0u8; 8]);
            let mut relocs = built.2.clone();
            relocs.push(relax_backend::rir::RelocAt { at: word, kind: relax_backend::rir::RelocKind::Pool64, target: relax_backend::rir::Reloc::Sym(at(&u, id, COPY_VER_OFF)) });
            let mut cache = u.cache.take().unwrap();
            let before = cache.stats.recorded;
            let pending = cache.defer_record(&u, id, &code, &relocs, &built.1, built.3, None).expect("a fresh install is deferrable");
            cache.record_pending(&u, &pending);
            assert_eq!(cache.stats.recorded > before, stored, "{}: a record naming a copy version at {} is {}", u.fns[id as usize].name(), ver(&u, id), if stored { "encoded" } else { "never encoded" });
            u.cache = Some(cache);
        }
        (split, joined_before, joined_after, already_set)
    });
    std::fs::remove_dir_all(&dir).unwrap();
    std::mem::forget(u);
    assert_eq!(split, 0, "two relocation sets scanned apart never pair; a joined payload must carry P's flags and the exit's version in one list");
    assert_eq!(joined_before, 0, "a joined scan with a clear flag keeps the host's version at install");
    assert_eq!(joined_after, 1, "a patch after a joined scan moves the host's version");
    assert_eq!(already_set, 1, "a joined scan with an already-set flag moves the new host's version at install");
}

#[test]
fn a_copy_that_reads_no_flag_moves_its_hosts_version() {
    isolated_test!(a_copy_that_reads_no_flag_moves_its_hosts_version);
    // A split build's fast half (relax_codegen::patched) holds copies that read no flag, only
    // its exits' copy version: the install notes each patchable body the code inlined
    // (note_inlined_copy), so a patch of one moves the host's version (set_patched), and a body
    // patched before the install moves it at the install. Control: a host of a copy of a body
    // that is not patched keeps its version.
    crate::borrowck::lazy::disable_gandalf();
    std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    let dir = std::env::temp_dir().join(format!("relax-copy-hosts-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("input.rs"), "pub fn leaf() {}\npub fn early() {}\npub fn calm() {}\npub fn host() {}\npub fn late_host() {}\npub fn calm_host() {}\nfn main() {}\n").unwrap();
    let mut session = crate::Session::default();
    session.options.live = true;
    session.options.opt.push("+guard".into());
    let session = std::sync::Arc::new(session);
    let (prog, core, krate) = crate::load_with_std(&session, dir.join("input.rs").to_str().unwrap(), "copy_hosts", false).unwrap();
    let def = |name: &str| prog.defs.iter().enumerate().find_map(|(i, d)| (d.krate == krate && prog.name(DefId(i as u32)) == name).then_some(DefId(i as u32))).unwrap();
    let defs = ["leaf", "early", "calm", "host", "late_host", "calm_host"].map(def);
    let mut tcx = Tcx::new();
    tcx.collect(&prog);
    assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
    let mut u = Unit::new(prog, tcx, core);
    crate::owner::call(crate::owner::Class::Program, || {
        let [leaf, early, calm, host, late_host, calm_host] = defs.map(|d| u.fn_id(FnKey::Inst(d, Vec::new())));
        let ver = |u: &Unit, id: u32| unsafe { (*tier_rec(&u.slots, id).add((TIER_COPY / 8) as usize)).load(Ordering::Acquire) };
        assert!(patch_flag(&u, leaf).is_some(), "the program's own fns are patchable in a live session");
        note_inlined_copy(&mut u, leaf, host);
        note_inlined_copy(&mut u, calm, calm_host);
        assert_eq!(ver(&u, host), 0);
        set_patched(&mut u, leaf);
        assert_eq!(ver(&u, host), 1, "a patch of a body the host holds a copy of moves its version");
        set_patched(&mut u, early);
        note_inlined_copy(&mut u, early, late_host);
        assert_eq!(ver(&u, late_host), 1, "a body patched before the install moves the version at it");
        assert_eq!(ver(&u, calm_host), 0, "a host of a copy of a body not patched keeps its version");
        assert!(u.copies_of(leaf).contains(&host));
    });
    std::fs::remove_dir_all(&dir).unwrap();
    std::mem::forget(u);
}

#[test]
fn deferred_cache_record_is_dropped_when_a_source_changed() {
    // A deferred record (Cache::defer_record) is encoded after the install; an edit, rollback or
    // reload in between (the patch epoch moves) must drop it, never key old code by new text.
    // Control: the same record with no change in between is encoded.
    const CHILD: &str = "RELAX_DEFERRED_RECORD_TEST";
    const DIR: &str = "RELAX_DEFERRED_RECORD_TEST_DIR";
    let Ok(phase) = std::env::var(CHILD) else {
        let dir = std::env::temp_dir().join(format!("relax-deferred-record-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("input.rs"), "pub fn hot(out: &mut u32) { *out = 7; }\nfn main() {}\n").unwrap();
        for phase in ["current", "stale"] {
            let output = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "jit::settle_tests::deferred_cache_record_is_dropped_when_a_source_changed", "--nocapture", "--test-threads=1"])
                .env(CHILD, phase).env(DIR, dir.join(phase)).env("RELAX_SPEC", "0"));
            assert!(output.status.success(), "{phase}: {}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        }
        std::fs::remove_dir_all(dir).unwrap();
        return;
    };
    crate::borrowck::lazy::disable_gandalf();
    std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    let dir = std::path::PathBuf::from(std::env::var_os(DIR).unwrap());
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.parent().unwrap().join("input.rs");
    std::env::set_var("RELAX_CACHE_DIR", dir.join("cache"));
    let session = std::sync::Arc::new(crate::Session::default());
    let (prog, core, krate) = crate::load_with_std(&session, src.to_str().unwrap(), "deferred_record", false).unwrap();
    let def = prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = DefId(i as u32);
        (d.krate == krate && prog.name(id) == "hot").then_some(id)
    }).unwrap();
    let mut tcx = Tcx::new();
    tcx.collect(&prog);
    let mut u = Unit::new(prog, tcx, core);
    let up = &mut *u as *mut Unit;
    crate::owner::call(crate::owner::Class::Program, || {
        let id = u.fn_id(FnKey::Inst(def, Vec::new()));
        let mut cache = crate::cache::Cache::open(&u, crate::cache::Mode::ReadOnly).unwrap();
        cache.mode = crate::cache::Mode::On;
        u.cache = Some(Box::new(crate::cache::CacheCell::new(cache)));
        let built = unsafe { compile_fn_with_features(up, id) }.unwrap();
        let mut cache = u.cache.take().unwrap();
        let pending = cache.defer_record(&u, id, &built.0, &built.2, &built.1, built.3, None).expect("a fresh install is deferrable");
        if phase == "stale" {
            bump_patch_epoch();
        }
        cache.record_pending(&u, &pending);
        match phase.as_str() {
            "current" => assert!(cache.pending_bytes() > 0 && cache.stats.recorded == 1, "the control record must be encoded"),
            _ => assert!(cache.pending_bytes() == 0 && cache.stats.recorded == 0, "a record from before an edit must not be encoded"),
        }
        u.cache = Some(cache);
    });
    std::mem::forget(u);
}

// INVALID2 (invalid.rs group_of): code built AFTER a patch that inlined patched code (here a lazy
// first compile of an unpatched caller that inlines an `#[inline(always)]` helper the patch
// changed, a helper that never had code of its own) is that patch generation's code: a rollback
// of the generation invalidates it (PROT_NONE, stale range) and the caller is built again from
// the restored source.
#[test]
fn invalid_inliner_built_after_patch_is_in_its_group() {
    const CHILD: &str = "RELAX_INVALID_INLINER_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "jit::settle_tests::invalid_inliner_built_after_patch_is_in_its_group", "--nocapture", "--test-threads=1"])
            .env(CHILD, "1").env("RELAX_CACHE", "off").env("RELAX_GANDALF", "0"));
        assert!(output.status.success(), "{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        return;
    }
    crate::borrowck::lazy::disable_gandalf();
    let source = "#![no_std] #[inline(always)] fn inl() -> u32 { 1 } #[inline(never)] fn late(out: *mut u32) { unsafe { *out = inl() * 100; } } fn early(out: *mut u32) { unsafe { *out = 7; } }";
    let path = std::env::temp_dir().join(format!("relax-invalid-inliner-{}.rs", std::process::id()));
    std::fs::write(&path, source).unwrap();
    let session = std::sync::Arc::new(crate::Session::default());
    let mut prog = Program::new(&session);
    prog.load_crate("invalid_inliner", path.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
    let named = |name| prog.defs.iter().enumerate().find_map(|(i, _)| (prog.name(DefId(i as u32)) == name).then_some(DefId(i as u32))).unwrap();
    let (late, early, inl) = (named("late"), named("early"), named("inl"));
    let mut tcx = Tcx::new();
    tcx.collect(&prog);
    let mut u = Unit::new(prog, tcx, 0);
    let up = &mut *u as *mut Unit;
    let mut result = 0u32;
    let early_entry = u.entry(u.fn_id(FnKey::Inst(early, vec![])));
    unsafe { call_jit(up, early_entry, &mut result as *mut u32 as u64).unwrap_or_else(|p| panic!("{}", p.message)) };
    assert_eq!(result, 7);
    let outcome = unsafe { crate::reload::apply(up, vec![crate::reload::Edit { file: u.prog.def(late).file, path: path.to_string_lossy().into_owned(), src: source.replace("{ 1 }", "{ 2 }").into_bytes() }]) };
    assert_eq!(outcome.rung, crate::reload::Rung::Patch, "{:?}", outcome.lines);
    // late's first code: built now, from the patched helper
    let late_id = u.fn_id(FnKey::Inst(late, vec![]));
    let late_entry = u.entry(late_id);
    unsafe { call_jit(up, late_entry, &mut result as *mut u32 as u64).unwrap_or_else(|p| panic!("{}", p.message)) };
    assert_eq!(result, 200);
    let inl_id = u.fn_id(FnKey::Inst(inl, vec![]));
    assert!(u.body_deps.get(&late_id).is_some_and(|d| d.contains(&inl_id)), "late inlined inl: {:?}", u.body_deps.get(&late_id));
    let code = u.fns[late_id as usize].code;
    assert!(u.fns[late_id as usize].is_compiled() && u.fns[late_id as usize].patch_gen() == 0);
    assert!(crate::stale::lookup(code).is_none());
    unsafe { crate::reload::rollback(up, outcome.undo.unwrap(), "test") }.unwrap();
    assert!(crate::stale::lookup(code).is_some(), "late's code (built after the patch, it inlined the patched helper) is invalidated by the rollback");
    assert!(!u.fns[late_id as usize].is_compiled(), "late is back at its lazy stub");
    unsafe { call_jit(up, late_entry, &mut result as *mut u32 as u64).unwrap_or_else(|p| panic!("{}", p.message)) };
    assert_eq!(result, 100, "late is built again from the restored helper");
    std::fs::remove_file(path).unwrap();
}

#[test]
fn preempted_check_under_a_front_read_gives_way() {
    isolated_test!(preempted_check_under_a_front_read_gives_way);
    // A type check ahead (typeck_ahead) that a waiting front writer preempts waits for the writer
    // and checks again -- it did so also when its thread held another front read (prefront_twin
    // held one around it). The writer waits for every read, so the two waited for each other for
    // good: the owner froze in its front write (an inspect `static` during a cold start) and the
    // program's main thread queued behind it. Under a held read the preempted check gives its
    // work up instead.
    crate::borrowck::lazy::disable_gandalf();
    std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    let dir = std::env::temp_dir().join(format!("relax_preempted_read_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("input.rs");
    std::fs::write(&path, "pub fn checked(x: u32) -> u32 { x + 1 }\nfn main() { let _ = checked(1); }\n").unwrap();
    let session = std::sync::Arc::new(crate::Session::default());
    let (prog, core, krate) = crate::load_with_std(&session, path.to_str().unwrap(), "preempted_read", false).unwrap();
    let def = prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = DefId(i as u32);
        (d.krate == krate && prog.name(id) == "checked").then_some(id)
    }).unwrap();
    let mut tcx = Tcx::new();
    tcx.collect(&prog);
    assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
    let u = Unit::new(prog, tcx, core);
    let front = u.front.clone();
    // a writer waits from the start: the check is preempted at its first point
    let writer = crate::preempt::WriterWaiting::new();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _outer = front_read("test: an outer read");
        let _preemptible = crate::preempt::Preemptible::on();
        typeck_ahead(&front, def, Vec::new(), 0, false, false);
        done_tx.send(()).unwrap();
    });
    let gave_way = done_rx.recv_timeout(std::time::Duration::from_secs(30)).is_ok();
    drop(writer);
    assert!(gave_way, "a preempted check holding another front read waited for the writer (the writer waits for that read)");
    drop(u);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A type check ahead that a waiting front writer preempts gives its work up once a pause of the
/// compile jobs waits for its job (a program's fork: `relax_fork` pauses them). It retried behind
/// the writer, every 5 ms, while the writer waited for a thread the pause held: the fork waited for
/// the job for good (a test's spawn, about 1 run in 8 under a full suite's load, 11-17).
#[test]
fn a_preempted_check_gives_way_to_a_pause() {
    isolated_test!(a_preempted_check_gives_way_to_a_pause);
    crate::borrowck::lazy::disable_gandalf();
    std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    let dir = std::env::temp_dir().join(format!("relax_preempted_pause_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("input.rs");
    std::fs::write(&path, "pub fn checked(x: u32) -> u32 { x + 1 }\nfn main() { let _ = checked(1); }\n").unwrap();
    let mut session = crate::Session::default();
    session.runtime.settle_drop = true;
    // (no slot is an inline candidate: a completed slot's lowered body is the settle's to drop,
    // so the fork child's drop_completed_body below would reach the tier queue and TIER_ACTIVE)
    session.options.inline_src = Some(0);
    let session = std::sync::Arc::new(session);
    let (prog, core, krate) = crate::load_with_std(&session, path.to_str().unwrap(), "preempted_pause", false).unwrap();
    let def = prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = DefId(i as u32);
        (d.krate == krate && prog.name(id) == "checked").then_some(id)
    }).unwrap();
    let mut tcx = Tcx::new();
    tcx.collect(&prog);
    assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
    let u = Unit::new(prog, tcx, core);
    let front = u.front.clone();
    // a writer waits from the start, and never takes the front: the check is preempted at its
    // first point, every time it is done again
    let writer = crate::preempt::WriterWaiting::new();
    let (running_tx, running_rx) = std::sync::mpsc::channel();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _job = compile_job();
        running_tx.send(()).unwrap();
        let _preemptible = crate::preempt::Preemptible::on();
        typeck_ahead(&front, def, Vec::new(), 0, false, false);
        done_tx.send(()).unwrap();
    });
    // the job runs: a fork pauses the jobs and waits for it
    running_rx.recv().unwrap();
    let pause = std::thread::spawn(|| {
        pause_compile_jobs("test: a fork", false);
        resume_compile_jobs(false);
    });
    let gave_way = done_rx.recv_timeout(std::time::Duration::from_secs(30)).is_ok();
    drop(writer);
    pause.join().unwrap();
    assert!(gave_way, "a preempted check waited for the writer while a pause waited for its job");
    #[cfg(unix)]
    {
        let mut u = u;
        let up = &mut *u as *mut Unit;
        // (said outside the owner's call: a panic in a request it serves is a silent compile error)
        let (id, built, state, droppable) = owner::call(owner::Class::Program, || unsafe {
            let id = u.fn_id(FnKey::Inst(def, Vec::new()));
            let built = compile_fn(up, id).map_err(|e| format!("compile: {e:?}"))
                .and_then(|c| u.install(id, &c.0, &c.2, c.1, 0).map(|_| ()).map_err(|e| format!("install: {e:?}")))
                .and_then(|_| build_rir(up, id).map(|_| ()).map_err(|e| format!("build_rir: {e:?}")));
            let f = &u.fns[id as usize];
            (id, built, (f.is_compiled(), f.is_building(), f.is_inflight(Ordering::Acquire)), f.meta().rir.is_some() && !inline_source_wanted(&u, id, false))
        });
        built.unwrap();
        assert_eq!(state, (true, false, false), "the slot is compiled, not building, not in flight");
        assert!(droppable, "its lowered body is the settle's to drop: drop_completed_body reaches the tier checks when jobs are enabled");
        let probe = |released: bool| {
            let (sites, code) = (u.sites.clone(), u.code.clone());
            std::thread::spawn(move || {
                let start = std::time::Instant::now();
                loop {
                    let jit = [sites.try_lock().is_ok(), if released { code.try_write().is_ok() } else { code.try_read().is_ok() },
                        queue::queue().try_lock().is_ok(), queue::AHEAD_INBOX.try_lock().is_ok(),
                        TIER_ACTIVE.try_lock().is_ok(), O2_SEEN.try_lock().is_ok(), crate::harness::reach::fork_lock_free()];
                    let vfs = crate::vfs::fork_locks_available(released);
                    if !released || (jit, vfs) == ([true; 7], [true; 7]) || start.elapsed().as_secs() >= 10 {
                        break (jit, vfs);
                    }
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
            }).join().unwrap()
        };
        fork_prepare();
        let during = probe(false);
        fork_parent();
        assert_eq!(during, ([false; 7], [false; 7]), "prepare must hold every JIT and VFS lock");
        assert_eq!(probe(true), ([true; 7], [true; 7]), "parent must release every JIT and VFS lock");

        let (stage, progress) = std::sync::mpsc::channel();
        let address = up as usize;
        queue::fork_child();
        let q = queue::queue().lock().unwrap();
        let active = TIER_ACTIVE.lock().unwrap();
        let worker = std::thread::spawn(move || {
            let empty = queue::tiers().is_empty();
            stage.send(empty).unwrap();
            owner::call(owner::Class::Program, || unsafe { drop_completed_body(&mut *(address as *mut Unit), id) });
            stage.send(true).unwrap();
        });
        let bound = std::time::Duration::from_secs(10);
        let tiers = progress.recv_timeout(bound);
        let dropped = tiers.is_ok() && progress.recv_timeout(bound).is_ok();
        drop(active);
        drop(q);
        let joined = worker.join();
        queue::leave_child_for_test();
        joined.unwrap();
        assert!(tiers.expect("fork-child tiers blocked on QUEUE"), "fork-child tiers must be empty");
        assert!(dropped, "fork-child drop_completed_body blocked on TIER_ACTIVE");
        assert!(u.fns[id as usize].meta().rir.is_some(), "a fork child keeps the completed slot's lowered body");
        drop(u);
    }
    #[cfg(not(unix))]
    drop(u);
    std::fs::remove_dir_all(dir).unwrap();
}

/// The run monitor's settle sweep runs in steps, one owner request each (JITOWNER: one request
/// over every slot held the owner 10-50 ms while a large app's UI dragged on a cold start): a main-thread
/// request that comes during a step is served when that step ends, while the sweep still has steps to go,
/// and the stepped sweep still ends with every eligible slot's RIR and body taken (freed by its
/// requester, not on the owner).
#[test]
fn a_settle_sweep_lets_main_through_between_steps() {
    isolated_test!(a_settle_sweep_lets_main_through_between_steps);
    use std::sync::atomic::{AtomicBool, AtomicU32};
    let mut source = String::from("#![no_std]\n");
    // (the first four with a closure: a slot keeps its checked body for its closures)
    for i in 0..200 {
        let body = if i < 4 { format!("let _g = |y: u32| y ^ {i}; x") } else { format!("x ^ {i}") };
        source.push_str(&format!("fn f{i}(x: u32) -> u32 {{ {body} }}\n"));
    }
    let path = std::env::temp_dir().join(format!("relax-settle-steps-{}.rs", std::process::id()));
    std::fs::write(&path, &source).unwrap();
    let mut session = crate::Session::default();
    session.options.ctfe = crate::options::Ctfe::Off;
    let session = std::sync::Arc::new(session);
    let mut prog = Program::new(&session);
    prog.load_crate("settle_steps", path.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
    std::fs::remove_file(&path).unwrap();
    let defs: Vec<DefId> = (0..200).map(|i| {
        let name = format!("f{i}");
        (0..prog.defs.len() as u32).map(DefId).find(|&d| prog.name(d) == name).unwrap()
    }).collect();
    let mut tcx = Tcx::new();
    tcx.collect(&prog);
    assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
    let mut u = Unit::new(prog, tcx, 0);
    let up = &mut *u as *mut Unit;
    // 200 slots; four compiled and installed, with their RIR kept (and the bodies they hold)
    let (built, bodies, rir_kept) = crate::owner::call(crate::owner::Class::Program, || {
        let ids: Vec<u32> = defs.iter().map(|&d| u.fn_id(FnKey::Inst(d, Vec::new()))).collect();
        let built: Vec<u32> = ids[..4].to_vec();
        for &id in &built {
            let c = unsafe { compile_fn(up, id) }.unwrap();
            u.install(id, &c.0, &c.2, c.1, 0).unwrap();
            unsafe { build_rir(up, id) }.unwrap();
        }
        let bodies = built.iter().filter(|&&id| u.bodies.contains_key(&id)).count();
        let rir_kept = built.iter().all(|&id| u.fns[id as usize].meta().rir.is_some());
        (built, bodies, rir_kept)
    });
    assert!(rir_kept && bodies > 0, "the fixture's compiled slots have RIR ({rir_kept}) and checked bodies ({bodies})");
    // this thread is the program's main thread; the sweep's driver plays the run monitor
    crate::jit::MAIN_TID.store(crate::os::thread::current(), Ordering::SeqCst);
    static STEPS: AtomicU32 = AtomicU32::new(0);
    static ASK: AtomicBool = AtomicBool::new(false);
    let upn = up as usize;
    let driver = std::thread::spawn(move || {
        let mut sweep = SettleSweep::default();
        while !crate::owner::call(crate::owner::Class::Program, || {
            let n = STEPS.fetch_add(1, Ordering::SeqCst) + 1;
            if n == 3 {
                // main asks while this step runs on the owner
                ASK.store(true, Ordering::SeqCst);
                let t = std::time::Instant::now();
                while !crate::owner::program_waiting() {
                    assert!(t.elapsed().as_secs() < 10, "main's request never queued");
                    std::hint::spin_loop();
                }
            }
            unsafe { sweep.step(upn as *mut Unit, 16) }
        }) {}
        sweep.drops
    });
    while !ASK.load(Ordering::SeqCst) {
        std::thread::yield_now();
    }
    let served_after = crate::owner::call(crate::owner::Class::Program, || STEPS.load(Ordering::SeqCst));
    let mut drops = driver.join().unwrap();
    let steps = STEPS.load(Ordering::SeqCst);
    assert_eq!(served_after, 3, "main's request waited for more than the step it came in");
    assert!(steps > 6, "the sweep of 200 slots took {steps} steps of 16 slots");
    assert_eq!(drops.fns, built.len(), "the stepped sweep took the RIR of every compiled slot");
    crate::owner::call(crate::owner::Class::Program, || {
        for &id in &built {
            assert!(u.fns[id as usize].meta().rir.is_none() && !u.bodies.contains_key(&id), "slot {id} kept its RIR or body");
        }
    });
    assert!(drops.retired_bodies.len() == bodies && drops.retired_rir.len() == built.len(), "the bodies and RIR are freed by the requester");
    drops.release();
    assert!(drops.retired_bodies.is_empty() && drops.retired_rir.is_empty());
    drop(u);
}

/// SPEC-V: an O3 build of verified code that meets a twin among its candidates keeps the call and
/// waits for nothing. The twin comes in with a callee whose body was lowered before its verdict and
/// still names it. A twin's flag never clears, so the wait the build took for it never ended:
/// `makepad live`'s settle (o3_settled) never came, and why-tier said the root waited for an
/// "unverifiable" callee (an app's live simulation, 11-18: its stepper waited for 3 all session).
#[test]
fn a_twin_left_out_of_a_verified_build_holds_no_settle() {
    const CHILD: &str = "RELAX_TWIN_SETTLE_TEST";
    if std::env::var_os(CHILD).is_none() {
        let output = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "jit::settle_tests::a_twin_left_out_of_a_verified_build_holds_no_settle", "--nocapture", "--test-threads=1"])
            .env(CHILD, "1").env("RELAX_GANDALF_ALL", "0"));
        assert!(output.status.success(), "{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        return;
    }
    CHECK_FIRST.store(false, Ordering::Relaxed);
    SPECV_HOLD.store(1, Ordering::Relaxed);
    std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    let dir = std::env::temp_dir().join(format!("relax-twin-settle-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("app/src")).unwrap();
    std::fs::write(dir.join("Cargo.toml"), "[workspace]\nmembers = [\"app\"]\n").unwrap();
    std::fs::write(dir.join("app/Cargo.toml"), "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    std::fs::write(dir.join("app/src/lib.rs"), "#[inline(never)] pub fn leaf(a: &mut u32, b: &u32) -> u32 { *a += *b; *a }\n\
        pub fn inner(out: &mut u32) { let mut x = 1u32; let y = 2u32; *out = leaf(&mut x, &y); }\n\
        pub fn outer(out: &mut u32) { inner(out); *out += 1; }\n").unwrap();
    let app = dir.join("app/src/lib.rs").to_string_lossy().into_owned();
    let session = std::sync::Arc::new(crate::Session::default());
    let (prog, core, app_crate) = crate::load_with_std(&session, &app, "twin_settle", false).unwrap();
    let graph = format!(r#"{{"units":[{{"pkg_id":"path+file://{}/app#app@0.1.0","target":{{"name":"app","src_path":{}}}}}]}}"#, dir.display().to_string().replace('\\', "\\\\"), crate::diag::quote(&app));
    let roots = crate::reload::gandalf_app_roots(&crate::unitgraph::Units::from_json(graph.as_bytes()).unwrap(), dir.join("app").to_str().unwrap());
    let find = |name: &str| prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = DefId(i as u32);
        (d.krate == app_crate && prog.name(id) == name).then_some(id)
    }).unwrap();
    let (leaf_def, inner_def, outer_def) = (find("leaf"), find("inner"), find("outer"));
    let mut tcx = Tcx::new();
    tcx.collect(&prog);
    crate::borrowck::event::set_app_scope(roots);
    let mut u = Unit::new(prog, tcx, core);
    let up = &mut *u as *mut Unit;
    crate::syms::set_unit(up);
    let (leaf, inner, outer, inner_entry) = crate::owner::call(crate::owner::Class::Program, || {
        let (l, i, o) = (u.fn_id(FnKey::Inst(leaf_def, vec![])), u.fn_id(FnKey::Inst(inner_def, vec![])), u.fn_id(FnKey::Inst(outer_def, vec![])));
        (l, i, o, u.entry(i))
    });
    let call = |entry: u64, want: u32, label: &str| {
        let mut result = 0u32;
        unsafe { call_jit(up, entry, &mut result as *mut u32 as u64) }.unwrap_or_else(|p| panic!("JIT call panicked: {}", p.message));
        assert_eq!(result, want, "{label}");
    };
    // held verdicts: `inner` is lowered as unverified code, its call going to leaf's twin
    call(inner_entry, 3, "inner, unverified");
    let twin = u.plain_twin_of(leaf).expect("inner's call made leaf's twin");
    assert!(u.fns[inner as usize].meta().rir.as_ref().is_some_and(|r| r.plain_calls), "inner's lowering calls the twin");
    // every verdict comes clean (outer never ran: its check is asked for); inner's flag clears, its
    // lowering still names the twin
    specv_release();
    crate::owner::call(crate::owner::Class::Program, || unsafe { prioritize_verdicts(up, &[outer]) });
    let t0 = std::time::Instant::now();
    while ![leaf, inner, outer].iter().all(|&i| u.verdict_clean(i)) {
        crate::borrowck::settle().recv().unwrap();
        assert!(t0.elapsed().as_secs() < 20, "no clean verdicts");
    }
    assert!(u.refresh_verified(inner));
    assert!(u.fns[inner as usize].meta().rir.as_ref().is_some_and(|r| r.plain_calls), "the test needs inner's lowering from before its verdict");
    assert!(u.fns[twin as usize].is_unverified(Ordering::Relaxed), "a twin stays flagged");
    // outer runs as verified code. Its O3 snapshot meets the twin among its candidates (in an app, a
    // callee whose body was lowered before its verdict still names it): the twin stays a call, and
    // the build waits for no verdict
    let outer_entry = crate::owner::call(crate::owner::Class::Program, || u.entry(outer));
    call(outer_entry, 4, "outer, verified");
    assert!(!u.fns[outer as usize].is_unverified(Ordering::Relaxed), "outer is verified code");
    let rir = u.fns[outer as usize].meta().rir.clone().expect("outer's RIR");
    let views: std::collections::HashMap<u32, O3View> = [(twin, o3_view(&u, twin, None))].into_iter().collect();
    let mut a = crate::owner::call(crate::owner::Class::Program, || unsafe { o3_assemble(up, owner_front(up), outer, &rir, &[twin], &views, false) });
    assert!(!a.snap.iter().any(|x| x.0 == twin), "verified code never inlines a twin");
    crate::owner::call(crate::owner::Class::Program, || unsafe { o3_assemble_owner(up, &unit_session(up).options, &mut a) });
    assert!(a.unverified_left.is_empty(), "the build waits for no verdict: {:?}", a.unverified_left);
    let left: Vec<u32> = UNVERIFIED_LEFT.lock().unwrap_or_else(|e| e.into_inner()).iter().filter(|x| x.0 == up as usize && x.2 == outer).map(|x| x.1).collect();
    assert!(left.is_empty(), "outer waits for no verdict (o3_settled reads this): {left:?}, twin #{twin}");
    std::mem::forget(u);
    std::fs::remove_dir_all(dir).unwrap();
}

/// SPEC-V: a twin that turns hot asks for its base's verdict then: the base's check is the next one
/// the background checker runs (RANK_HOT, no check ahead of it), from the pool worker's pick after
/// its inbox drain (prioritize_hot_verdicts). A twin has no owner of its own, so it asked for
/// nothing, and an unverified slot asked only when its O3 build started: a large app's hot UI fns (cold)
/// ran twin code for the whole run, their bases' checks behind a 13.6k-job queue. The checker is
/// held here (the startup phase: it runs live edits' checks only), so its queue reads as the hot
/// push left it.
#[test]
fn hot_twin_asks_for_its_base_verdict() {
    const CHILD: &str = "RELAX_HOT_TWIN_VERDICT_TEST";
    if std::env::var_os(CHILD).is_none() {
        let output = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "jit::settle_tests::hot_twin_asks_for_its_base_verdict", "--nocapture", "--test-threads=1"])
            .env(CHILD, "1").env("RELAX_GANDALF_ALL", "0").env("RELAX_SPEC", "0"));
        assert!(output.status.success(), "{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        return;
    }
    CHECK_FIRST.store(false, Ordering::Relaxed);
    SPECV_HOLD.store(1, Ordering::Relaxed);
    begin_startup_phase();
    std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    let dir = std::env::temp_dir().join(format!("relax-hot-twin-verdict-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("app/src")).unwrap();
    std::fs::write(dir.join("Cargo.toml"), "[workspace]\nmembers = [\"app\"]\n").unwrap();
    std::fs::write(dir.join("app/Cargo.toml"), "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    std::fs::write(dir.join("app/src/lib.rs"), "#[inline(never)] pub fn mid(a: &mut u32, b: &u32) -> u32 { *a += *b; *a }\n\
        pub fn root(out: &mut u32) { let mut x = 1u32; let y = 2u32; *out = mid(&mut x, &y); }\n").unwrap();
    let app = dir.join("app/src/lib.rs").to_string_lossy().into_owned();
    let session = std::sync::Arc::new(crate::Session::default());
    let (prog, core, app_crate) = crate::load_with_std(&session, &app, "hot_twin_verdict", false).unwrap();
    let graph = format!(r#"{{"units":[{{"pkg_id":"path+file://{}/app#app@0.1.0","target":{{"name":"app","src_path":{}}}}}]}}"#, dir.display().to_string().replace('\\', "\\\\"), crate::diag::quote(&app));
    let roots = crate::reload::gandalf_app_roots(&crate::unitgraph::Units::from_json(graph.as_bytes()).unwrap(), dir.join("app").to_str().unwrap());
    let find = |name: &str| prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = DefId(i as u32);
        (d.krate == app_crate && prog.name(id) == name).then_some(id)
    }).unwrap();
    let (mid_def, root_def) = (find("mid"), find("root"));
    let mut tcx = Tcx::new();
    tcx.collect(&prog);
    crate::borrowck::event::set_app_scope(roots);
    let mut u = Unit::new(prog, tcx, core);
    let up = &mut *u as *mut Unit;
    crate::syms::set_unit(up);
    let (mid, root_entry) = crate::owner::call(crate::owner::Class::Program, || {
        let m = u.fn_id(FnKey::Inst(mid_def, vec![]));
        let r = u.fn_id(FnKey::Inst(root_def, vec![]));
        (m, u.entry(r))
    });
    let mut result = 0u32;
    unsafe { call_jit(up, root_entry, &mut result as *mut u32 as u64) }.unwrap_or_else(|p| panic!("JIT call panicked: {}", p.message));
    assert_eq!(result, 3);
    // (read on the owner, asserted here: a panic on the owner prints nothing)
    let (twin, state, epoch) = crate::owner::call(crate::owner::Class::Program, || {
        let twin = u.plain_twin_of(mid);
        let state = twin.map(|t| unsafe { (*tier_rec(&u.slots, t).add(3)).load(Ordering::Acquire) });
        (twin, state, u.tcx.collect_epoch.load(Ordering::SeqCst))
    });
    let twin = twin.expect("root's call runs mid's twin (verdicts held)");
    assert_eq!(state, Some(T_COUNTING), "the twin's code counts its calls");
    let checker = u.front.checker_id;
    let place = || crate::borrowck::lazy::queue_place(checker, mid_def, epoch);
    assert!(place().is_none_or(|p| p.0 > crate::borrowck::lazy::RANK_HOT), "nothing asked for mid's verdict yet: {:?}", place());
    // the twin turns hot; this thread is the pool worker that picks it (the workers stopped)
    queue::start();
    queue::stop_workers(std::time::Duration::from_secs(10));
    assert!(unsafe { queue_counting(&u, twin, tier_rec(&u.slots, twin), Q_CALLS, 1) }, "the twin is queued hot");
    drain_tier_inbox();
    prioritize_hot_verdicts();
    assert_eq!(place(), Some((crate::borrowck::lazy::RANK_HOT, 0)), "mid's check is the checker's next");
    std::mem::forget(u);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A settle that comes while the collected program is captured gives way and takes no front
/// write: the capture holds its front read for seconds and starts over for a waiting writer, and
/// the monitor asks the settle again next round. Settles every 330 ms (RELAX_SETTLE_STRESS) had a
/// 2.6 s capture start over 183 times, and the settle rebuild, which waits for the run's
/// collected image, never ran.
#[test]
fn a_settle_gives_way_to_the_collected_capture() {
    isolated_test!(a_settle_gives_way_to_the_collected_capture);
    crate::borrowck::lazy::disable_gandalf();
    let dir = std::env::temp_dir().join(format!("relax-settle-capture-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("lib.rs");
    std::fs::write(&path, "#![no_std]\npub fn one() -> u32 { 1 }").unwrap();
    let session = std::sync::Arc::new(crate::Session::default());
    let mut prog = Program::new(&session);
    prog.load_crate("settle_capture", path.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
    let mut tcx = Tcx::new();
    tcx.collect(&prog);
    let mut u = Unit::new(prog, tcx, 0);
    let up = &mut *u as *mut Unit;
    let epoch = front_epoch();
    {
        let _capture = crate::run::CaptureLive::enter();
        assert!(!unsafe { crate::run::settle_pass(up) }, "a settle during the capture gives way");
        assert_eq!(front_epoch(), epoch, "a settle during the capture took no front write");
    }
    unsafe { crate::run::settle_pass(up) };
    assert!(front_epoch() > epoch, "with no capture under way the settle takes the front write");
    std::mem::forget(u);
    std::fs::remove_dir_all(dir).unwrap();
}
