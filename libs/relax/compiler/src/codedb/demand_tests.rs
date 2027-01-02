use crate::jit::{demand_test_code, jit_obs};
use std::sync::atomic::AtomicBool;

fn demand_fixture(dir: &Dir, crates: &[(&str, &str, &[u32])]) -> (Program, Tcx) {
    let mut session = crate::Session::default();
    session.options.ctfe = crate::options::Ctfe::Off;
    let mut p = Program::new(&Arc::new(session));
    for (name, source, depends) in crates {
        let path = dir.write(&format!("{name}.rs"), source);
        let deps = depends.iter().map(|&k| (p.crates[k as usize].name, k)).collect();
        let cfg = CfgSet::host(&p.session, &[]);
        if *name == "demo" && crates.len() > 20 {
            let env = crate::crates::CrateEnv::from_recorded(name, 0x456789abcdef01234567, 23, &[("NAME".into(), "demo".into())]);
            p.set_crate_env(crate::preload::crate_key(name, &path, &cfg), Arc::new(env));
        }
        let krate = p.load_crate(name, &path, 2021, cfg, deps).unwrap();
        if *name == "core" { p.prelude_crate = Some(krate); }
    }
    p.resolve_imports();
    assert!(p.errors.is_empty(), "{:?}", p.errors);
    let mut t = Tcx::new();
    t.collect(&p);
    assert!(t.errors.is_empty(), "{:?}", t.errors);
    (p, t)
}

fn demand_code(d: PreparedDemand) -> (Vec<u8>, Box<crate::jit::Unit>) {
    demand_test_code(d.program, d.types, d.def, vec![], true)
}

#[test]
fn concurrent_demand_preserves_generation_bytes() {
    isolated_test!(concurrent_demand_preserves_generation_bytes);
    use crate::{jit, owner};
    crate::borrowck::lazy::disable_gandalf();
    crate::parser::LAZY_AUTO.store(true, SeqCst);
    let dir = Dir::new("concurrent");
    let load = || demand_fixture(&dir, &[
        ("api", "#![no_std] pub struct Pair(pub u32, pub u32);
            pub fn first() -> u32 { let _f = |x: u32| x ^ 1; 17 }", &[]),
        ("demo", "#![no_std] pub fn left(p: api::Pair) -> u32 { p.0 }
            pub fn second() -> u32 { let _f = |x: u32| x ^ 2; 23 }
            pub fn third() -> u32 { let _f = |x: u32| x ^ 3; 41 }", &[0]),
    ]);
    let (serial, concurrent) = (memory(), memory());
    let (p, t) = load();
    let recipe = make_recipe(&p, &t);
    let previous = write_generation(&*serial, &p, &t, recipe.clone()).unwrap();
    assert_eq!(write_generation(&*concurrent, &p, &t, recipe.clone()).unwrap(), previous);
    let expected = write_generation(&*serial, &p, &t, recipe).unwrap();

    // A fresh collection keeps the writer and the JIT racing on their first queries.
    let (p, t) = load();
    let defs = [named(&p, "api", "first"), named(&p, "demo", "second"), named(&p, "demo", "third")];
    let mut unit = jit::Unit::new(p, t, 0);
    let snapshot = WriteSnapshot::new(&unit.prog);
    let slots = owner::call(owner::Class::Program, || defs.map(|d| unit.fn_id(jit::FnKey::Inst(d, vec![]))));
    let front = unit.front.clone();
    let store = concurrent.clone();
    let actual = std::thread::scope(|scope| {
        // Each rendezvous ends the preceding compile before the writer passes
        // that point. Demand opens one lazy body per phase, even on one core.
        let (step, next) = std::sync::mpsc::sync_channel(0);
        let writer = scope.spawn(move || {
            let read = jit::front_read("desktop CodeDB");
            let (p, t) = read.live(&front).unwrap();
            step.send(()).unwrap();
            settle_declarations(p, t);
            step.send(()).unwrap();
            let recipe = snapshot.recipe(p, &GraphFacts { root: 1, ..Default::default() }).unwrap();
            let first = AtomicBool::new(true);
            let generation = snapshot.encode(&*store, p, t, &recipe, false, None, || {
                if first.swap(false, SeqCst) { step.send(()).unwrap(); }
                true
            }).unwrap();
            drop(read);
            generation.publish(|| {
                step.send(()).unwrap();
                let read = jit::front_read("desktop CodeDB commit");
                let (p, _) = read.live(&front).unwrap();
                snapshot.check_files(p)?;
                recipe.certify(p)?;
                Ok(read)
            }).unwrap()
        });
        for ((slot, def), value) in slots.into_iter().zip(defs).zip([17, 23, 41]) {
            next.recv().unwrap();
            assert!(unit.prog.fn_is_lazy(def) && unit.prog.body_defs.get(def).is_none());
            assert_eq!(jit::demand_test_cold_leaf(&mut unit, slot), value);
            assert!(!unit.prog.body_defs.get(def).unwrap().defs.is_empty());
        }
        assert_eq!(concurrent.selected().unwrap(), Some(previous.root));
        next.recv().unwrap();
        writer.join().unwrap()
    });
    assert_eq!(actual, expected);
    assert_eq!(serial.read_root().unwrap(), concurrent.read_root().unwrap());
    for segment in actual.segments {
        assert_eq!(serial.read_segment(segment).unwrap(), concurrent.read_segment(segment).unwrap());
    }
}

#[test]
fn demand_cold_miss_emits_eager_code_and_skips_unrelated_inputs() {
    isolated_test!(demand_cold_miss_emits_eager_code_and_skips_unrelated_inputs);
    let dir = Dir::new("miss");
    std::fs::create_dir_all(dir.0.join("sub")).unwrap();
    dir.write("unused.rs", "pub fn unused() {}");
    dir.write("other.rs", "pub fn other() {}");
    let (p, t) = demand_fixture(&dir, &[
        ("spare", "#![no_std] pub fn unrelated() {}", &[]),
        ("demo", r#"#![no_std] pub mod unused; #[path = "sub/../other.rs"] pub mod other;
            pub fn deferred() { spare::unrelated() } pub fn cold(x: u32) -> u32 { x ^ 37 }"#, &[0]),
    ]);
    let store = memory();
    let commit = write_generation(&*store, &p, &t, make_recipe(&p, &t)).unwrap();
    let id = named(&p, "demo", "cold");
    let session = p.session.clone();
    let (eager, _eager_unit) = demand_test_code(p, t, id, vec![], false);
    dir.write("unused.rs", "unparseable {");
    dir.write("other.rs", "unparseable {");
    dir.write("spare.rs", "unparseable {");
    jit_obs().reset();
    let front = DemandFront::open(store, &session, Arc::default()).unwrap();
    assert_eq!(front.reader().stats().segments_read, 0);
    assert_eq!(jit_obs().snapshot().counters.crates_deserialized, 0);
    let d = front.prepare(id, None, &AtomicBool::new(false)).unwrap();
    assert_ne!(d.def, id);
    assert_eq!(d.program.files.len(), 1);
    assert_eq!(d.program.crates.len(), 1);
    assert!(d.program.root_sees(1, 0));
    assert!(!d.program.root_sees(0, 0));
    assert_eq!(demand_code(d).0, eager);
    let obs = jit_obs().snapshot();
    eprintln!("{}", obs.format("codedb-miss"));
    assert_eq!(obs.counters.crates_deserialized, 1);
    assert_eq!(obs.counters.files_parsed, 1);
    assert_eq!(obs.counters.codedb_phys_bytes, commit.root_len + commit.segments[1].len);
    assert_eq!(obs.counters.legacy_reads, 0);
}

#[test]
fn embedded_demand_reuses_native_macros_and_only_parses_the_closure_inputs() {
    isolated_test!(embedded_demand_reuses_native_macros_and_only_parses_the_closure_inputs);
    crate::codedb::macro_replay::register_serde();
    let dir = Dir::new("embedded-closure");
    let mut root = String::from(r#"#![no_std]
        pub struct Vec<T>(pub T);
        pub trait SerBin { fn ser_bin(&self, s: &mut Vec<u8>); }
        #[derive(SerBin)] pub struct Record {}
        pub mod task;
        pub mod data;
        mod access;
    "#);
    dir.write("task.rs", r#"
        pub fn run(v: crate::data::Cell) -> u32 {
            let x = v.read();
            let _callback = move |i: u32| x ^ i;
            x
        }"#);
    dir.write("data.rs", "pub struct Cell(pub u32); pub struct Unused;");
    dir.write("access.rs", "impl crate::data::Cell { pub fn read(&self) -> u32 { self.0 } }");
    for i in 0..12 {
        root.push_str(&format!("mod unused{i};\n"));
        dir.write(&format!("unused{i}.rs"), &format!(r#"
            macro_rules! emit {{ () => {{ pub struct Extra; }} }}
            emit!();
            impl crate::data::Unused {{ pub fn other{i}(&self) {{}} }}"#));
    }
    let (mut p, t) = demand_fixture(&dir, &[
        ("makepad_micro_serde_derive", "", &[]),
        ("example", &root, &[0]),
    ]);
    p.crates[0].proc_macro = true;
    let id = named(&p, "example", "run");
    let store = memory();
    write_generation(&*store, &p, &t, make_recipe(&p, &t)).unwrap();
    let producers = crate::native_macros::Producers::capture();
    jit_obs().reset();
    // There is no workspace manifest. Re-resolving the graph would fail.
    let front = DemandFront::open_embedded(store, &p.session, dir.0.to_str().unwrap(), "example").unwrap();
    assert!(front.reader().root().macro_hosts.is_empty());
    assert!(producers.matches(&crate::native_macros::Producers::capture()));
    let d = front.prepare(id, None, &AtomicBool::new(false)).unwrap();
    let obs = jit_obs().snapshot();
    eprintln!("{}", obs.format("embedded-closure"));
    assert_eq!(obs.counters.files_parsed, 4);
    assert_eq!(d.program.skipped_files.len(), 12);
    assert!(!d.program.files[0].pm_editions.is_empty());
    assert_eq!(obs.counters.expansions_replayed, p.files[1].exp_map.len() as u64);
    crate::lower::demand_instance(&d.program, &d.types, d.def, &[]).unwrap();
}

#[test]
fn embedded_demand_restores_stripped_macro_hosts_without_manifests() {
    isolated_test!(embedded_demand_restores_stripped_macro_hosts_without_manifests);
    crate::codedb::macro_replay::register_serde();
    let dir = Dir::new("stripped-hosts");
    let (mut p, _) = demand_fixture(&dir, &[
        ("makepad_micro_proc_macro", "", &[]),
        ("makepad_micro_serde_derive_impl", "", &[]),
        ("makepad_micro_serde_derive", "", &[]),
        ("unrelated", "", &[]),
        ("example", r#"#![no_std]
            pub struct Vec<T>(pub T);
            pub trait SerBin { fn ser_bin(&self, s: &mut Vec<u8>); }
            #[derive(SerBin)] pub struct Record {}
            pub fn run() -> u32 { 42 }
        "#, &[2, 3]),
    ]);
    p.crates[2].proc_macro = true;
    let path = dir.write("main.rs", "#![no_std] pub fn main() { example::run(); }");
    let bin = p.load_crate("example", &path, 2021, CfgSet::host(&p.session, &[]), vec![(p.crates[4].name, 4)]).unwrap();
    p.crates[bin as usize].is_bin = true;
    p.resolve_imports();
    assert!(p.errors.is_empty(), "{:?}", p.errors);
    let mut t = Tcx::new();
    t.collect(&p);
    assert!(t.errors.is_empty(), "{:?}", t.errors);
    let store = memory();
    write_generation(&*store, &p, &t, make_recipe(&p, &t)).unwrap();
    crate::macro_reg::REG.with(|cell| *cell.borrow_mut() = None);
    crate::native_macros::prepare().unwrap();
    let open = || DemandFront::open_embedded(store.clone(), &p.session, dir.0.to_str().unwrap(), "example").unwrap();
    let front = open();
    assert_eq!(front.reader().root().macro_hosts.len(), 3);
    let restored = crate::native_macros::Producers::capture();
    let _next = open();
    assert!(restored.matches(&crate::native_macros::Producers::capture()));
    let cancel = AtomicBool::new(false);
    let entry = PoolRoots { owner: Some(named(&p, "example", "run")), ..Default::default() };
    let (mut program, mut types, runtime) = front.prepare_pool(None, entry, &cancel).unwrap();
    assert!(!program.files[0].pm_editions.is_empty());
    let roots = PoolRoots { owner: Some(named(&p, "example", "main")), ..Default::default() };
    let more = runtime.selection(None, roots, &cancel).unwrap();
    crate::native_macros::prepare().unwrap();
    let error = runtime.extend(&mut program, &mut types, more, &cancel).unwrap_err();
    assert!(error.contains("macro registration changed"));
    assert_eq!(program.files.len(), 1);
}

#[test]
fn demand_follows_local_module_identity_and_adds_members_on_later_demands() {
    isolated_test!(demand_follows_local_module_identity_and_adds_members_on_later_demands);
    let dir = Dir::new("local-members");
    for branch in ["left", "right"] {
        std::fs::create_dir_all(dir.0.join(branch)).unwrap();
        dir.write(&format!("{branch}.rs"), "pub mod data;");
        dir.write(&format!("{branch}/data.rs"), "pub struct Cell(pub u32);");
    }
    dir.write("first.rs", "impl crate::left::data::Cell { pub fn read(&self) -> u32 { self.0 } }");
    std::fs::create_dir_all(dir.0.join("second")).unwrap();
    dir.write("second.rs", "pub mod nested; impl crate::left::data::Cell { pub const EXTRA: u32 = 1; }");
    dir.write("second/nested.rs", "pub fn value() -> u32 { 3 }");
    let (p, t) = demand_fixture(&dir, &[("demo", r#"#![no_std]
        mod left; mod right; mod first; mod second;
        use crate::left::data::Cell;
        pub fn run(v: Cell) -> u32 { v.read() }
        pub fn next() -> u32 { Cell::EXTRA }
        pub fn last() -> u32 { crate::second::nested::value() }
    "#, &[])]);
    let store = memory();
    write_generation(&*store, &p, &t, make_recipe(&p, &t)).unwrap();
    dir.write("right.rs", "unparseable {");
    let front = DemandFront::open(store, &p.session, Arc::default()).unwrap();
    let cancel = AtomicBool::new(false);
    let roots = |name| PoolRoots { owner: Some(named(&p, "demo", name)), ..Default::default() };
    let (mut program, mut types, runtime) = front.prepare_pool(None, roots("run"), &cancel).unwrap();
    assert_eq!(program.files.len(), 4);
    crate::typeck::check_demand_body(&program, &types, named(&program, "demo", "run")).unwrap();
    let file_id = |path: &String| p.file_paths.iter().position(|f| f == path).unwrap() as u32;
    let files: Vec<_> = program.file_paths.iter().map(file_id).collect();
    let prefix = Projection::new(front.reader().clone(), &program, &[0], &files).unwrap();
    let initial = program.defs.len();
    jit_obs().reset();
    let root = roots("next");
    let refused = crate::owner::call(crate::owner::Class::Program, || runtime.selection(None, root, &cancel).err());
    assert_eq!(refused.as_deref(), Some("prepare CodeDB demand on a worker"));
    let batch = vec![roots("run"), roots("next"), roots("next")];
    let selection = runtime.select_batch(None, batch, &cancel, &|| Ok::<_, String>(())).unwrap();
    runtime.extend(&mut program, &mut types, selection, &cancel).unwrap();
    assert_eq!(program.files.len(), 5);
    assert_eq!(jit_obs().snapshot().counters.codedb_defs_hashed, (program.defs.len() - initial) as u64);
    crate::typeck::check_demand_body(&program, &types, named(&program, "demo", "next")).unwrap();
    let query = CandidateQuery { index: ImplIndex::Inherent(TyKey::Adt(named(&program, "demo", "Cell"))), view: None };
    let candidates = types.impl_candidates(&program, query).unwrap();
    let items = candidates.iter().flat_map(|c| c.items.iter()).map(|&id| program.name(id)).collect::<Vec<_>>();
    assert_eq!(items, ["read", "EXTRA"]);
    assert!(!program.has_edit_versions());
    let epoch = types.candidate_universe().unwrap().declarations;
    let first = program.defs.len();
    let selection = runtime.selection(None, roots("last"), &cancel).unwrap();
    runtime.extend(&mut program, &mut types, selection, &cancel).unwrap();
    assert_eq!(types.candidate_universe().unwrap().declarations, epoch + 1);
    assert_eq!(program.files.len(), 6);
    assert!(program.defs.len() > first);
    assert_eq!(jit_obs().snapshot().counters.codedb_defs_hashed, (program.defs.len() - initial) as u64);
    let value = named(&program, "demo", "value");
    let parent = named(&program, "demo", "nested");
    assert_eq!(program.definition(value).unwrap().unwrap().parent, Some(parent));
    crate::typeck::check_demand_body(&program, &types, named(&program, "demo", "last")).unwrap();
    // A reader holding the old projection sees exactly its original bindings.
    let added: Vec<_> = program.file_paths[files.len()..].iter().map(file_id).collect();
    let extended = prefix.extend(&program, &[0], &added, initial).unwrap();
    let run = named(&p, "demo", "run");
    let child = named(&p, "demo", "value");
    assert_eq!(prefix.local(run), Some(named(&program, "demo", "run")));
    assert_eq!(extended.local(run), prefix.local(run));
    assert_eq!(prefix.local(child), None);
    assert_eq!(extended.local(child), Some(value));
    assert_eq!(extended.generation_id(value), Some(child));
    // The path still matches when the parent was in an unprojected edit
    // between appends. Its generation number must be bound, too.
    let nested = file_id(program.file_paths.last().unwrap());
    assert_eq!(prefix.extend(&program, &[0], &[nested], first).err(),
        Some(format!("CodeDB identity mismatch for {}", program.def_path(value))));
    jit_obs().reset();
    let again = runtime.selection(None, roots("run"), &cancel).unwrap();
    runtime.extend(&mut program, &mut types, again, &cancel).unwrap();
    let obs = jit_obs().snapshot();
    assert_eq!((obs.counters.files_parsed, obs.counters.expansions_replayed), (0, 0));
    assert_eq!(obs.counters.codedb_defs_hashed, 0);
    // Even with no edited files, each refresh replaces the rejected impl set.
    let retired = candidates[0].def;
    types.refused_impls.insert(retired);
    runtime.refresh(&program, &types);
    assert_eq!(&*types.impl_candidates(&program, query).unwrap(), &candidates[1..]);
    types.refused_impls.remove(&retired);
    runtime.refresh(&program, &types);
    assert_eq!(types.impl_candidates(&program, query).unwrap(), candidates);
}

/// The generation holds no row of a body opened after it was written: a closure of such a body
/// stays a local definition when an edit replaces its version, so its signature and the instance a
/// fn pointer or a vtable names answer from the program.
#[test]
fn a_replaced_lazy_closure_is_no_unavailable_definition() {
    isolated_test!(a_replaced_lazy_closure_is_no_unavailable_definition);
    crate::parser::LAZY_AUTO.store(true, SeqCst);
    let dir = Dir::new("replaced-closure");
    let source = r#"#![no_std]
        #[lang = "fn_once"] pub trait FnOnce<Args> { #[lang = "fn_once_output"] type Output; extern "rust-call" fn call_once(self, args: Args) -> Self::Output; }
        #[lang = "fn_mut"] pub trait FnMut<Args>: FnOnce<Args> { extern "rust-call" fn call_mut(&mut self, args: Args) -> Self::Output; }
        #[lang = "fn"] pub trait Fn<Args>: FnMut<Args> { extern "rust-call" fn call(&self, args: Args) -> Self::Output; }
        pub fn run() -> u32 { let _f = |x: u32| x ^ 1; 17 }
    "#;
    let load = || demand_fixture(&dir, &[("demo", source, &[])]);
    let (p, t) = load();
    let store = memory();
    write_generation(&*store, &p, &t, make_recipe(&p, &t)).unwrap();
    let front = DemandFront::open(store, &p.session, Arc::default()).unwrap();
    let (mut prog, mut tcx) = load();
    let run = named(&prog, "demo", "run");
    assert!(prog.fn_is_lazy(run) && prog.body_defs.get(run).is_none());
    let projection = Projection::new(front.reader().clone(), &prog, &[0], &[0]).unwrap();
    assert_eq!(projection.generation_id(DefId::body_local(run, 0)), None, "the generation has no row of the closure");
    projection.attach(&mut prog, &mut tcx);
    let file = prog.def(run).file;
    let expr = crate::program::closure_exprs(&prog, run)[0];
    let body = tcx.typeck(&prog, run);
    assert!(body.errors.is_empty(), "{:?}", body.errors);
    let ty = body.ty(crate::ast::ExprId(expr));
    let path = prog.file_paths[file as usize].clone();
    let version = prog.parse_version(file, &path, source.replace("let _f", "let _first = || 7u32; let _f").into_bytes()).unwrap();
    let pairs: Vec<_> = (0..version.pf.ast.items.len() as u32).map(|i| (i, i)).collect();
    let new = prog.commit_body_version(version, &pairs).unwrap();
    prog.lower_body_declarations(&[run], &[new]);
    tcx.clear_body_owner_declarations(&[run]);
    tcx.publish_file_bodies(&[file, new]);
    tcx.grow_to(&prog);
    use relax_types::instance::Instance;
    let closure = Instance::resolve_closure(&tcx, &prog, ty, relax_types::upvar::ClosureKind::Fn).def.def_id();
    assert_eq!((prog.def(closure).kind, prog.def(closure).file, prog.is_live_def(closure)), (DefKind::Closure, file, false));
    assert!(tcx.fn_sig(&prog, closure).is_none(), "a closure's signature is its type's");
    // `Fn::call` over the closure, as a vtable's word and a fn pointer name it
    let call = named(&prog, "demo", "call");
    let args = [ty, tcx.tys.intern(TyKind::Tuple(tcx.tys.mk_list(&[tcx.tys.u32_])))];
    assert_eq!(Instance::expect_resolve_for_vtable(&tcx, &prog, call, &args).def.def_id(), closure);
    assert_eq!(Instance::resolve_for_fn_ptr(&tcx, &prog, call, &args).unwrap().def.def_id(), closure);
}

fn collect_skipped_module(prog: &mut Program, tcx: &mut Tcx, name: &str) {
    let module = prog.def(named(prog, "demo", name)).sub;
    assert!(prog.skipped_files.contains_key(&module));
    let file = prog.files.len() as u32;
    let first = prog.load_deferred_module(module).unwrap();
    prog.link_deferred_modules(file, first);
    let defs: Vec<_> = (first as u32..prog.defs.len() as u32).map(DefId).collect();
    let visible = prog.crates_seeing_files(file..prog.files.len() as u32);
    let errors = tcx.collect_loaded(prog, &defs, &visible);
    assert!(errors.is_empty(), "{errors:?}");
}

#[test]
fn deferred_alias_stays_local_across_an_unrelated_projection() {
    isolated_test!(deferred_alias_stays_local_across_an_unrelated_projection);
    let dir = Dir::new("deferred-alias");
    dir.write("late.rs", "pub type Alias = u32; pub fn f(x: Alias) -> u32 { x }");
    dir.write("other.rs", "pub fn unrelated() {}");
    let (p, t) = demand_fixture(&dir, &[("demo", "#![no_std] mod late; mod other; pub fn run() {}", &[])]);
    let store = memory();
    write_generation(&*store, &p, &t, make_recipe(&p, &t)).unwrap();
    let front = DemandFront::open(store, &p.session, Arc::default()).unwrap();
    let cancel = AtomicBool::new(false);
    let roots = |name| PoolRoots { owner: Some(named(&p, "demo", name)), ..Default::default() };
    let (mut prog, mut tcx, runtime) = front.prepare_pool(None, roots("run"), &cancel).unwrap();
    collect_skipped_module(&mut prog, &mut tcx, "late");
    runtime.refresh(&prog, &tcx);
    let selection = runtime.selection(None, roots("unrelated"), &cancel).unwrap();
    runtime.extend(&mut prog, &mut tcx, selection, &cancel).unwrap();
    assert_eq!(prog.files.len(), 3);
    assert!(!prog.has_edit_versions());
    assert_eq!(tcx.type_of(&prog, named(&prog, "demo", "Alias")).unwrap(), tcx.tys.u32_);
    assert!(tcx.typeck(&prog, named(&prog, "demo", "f")).errors.is_empty());
}

#[test]
fn projected_alias_records_a_miss_for_its_skipped_rhs() {
    isolated_test!(projected_alias_records_a_miss_for_its_skipped_rhs);
    let dir = Dir::new("alias-rhs");
    dir.write("aliases.rs", "pub type Alias = crate::late::Token;");
    dir.write("late.rs", "pub struct Token;");
    let (p, t) = demand_fixture(&dir, &[("demo", "#![no_std] mod aliases; mod late; pub fn run() {}", &[])]);
    let store = memory();
    write_generation(&*store, &p, &t, make_recipe(&p, &t)).unwrap();
    let front = DemandFront::open(store, &p.session, Arc::default()).unwrap();
    let roots = PoolRoots { owner: Some(named(&p, "demo", "run")), ..Default::default() };
    let (mut prog, mut tcx, _) = front.prepare_pool(None, roots, &AtomicBool::new(false)).unwrap();
    let late = prog.def(named(&prog, "demo", "late")).sub;
    collect_skipped_module(&mut prog, &mut tcx, "aliases");
    assert!(prog.skipped_files.contains_key(&late));
    let files: Vec<_> = prog.file_paths.iter().map(|path| p.file_paths.iter().position(|f| f == path).unwrap() as u32).collect();
    let projection = Projection::new(front.reader().clone(), &prog, &[0], &files).unwrap();
    let alias = projection.local(named(&p, "demo", "Alias")).unwrap();
    assert_eq!(projection.local(named(&p, "demo", "Token")), None);
    projection.attach(&mut prog, &mut tcx);
    crate::program::take_missing();
    assert_eq!(tcx.type_of(&prog, alias).unwrap(), tcx.tys.error);
    assert!(crate::program::take_missing().contains(&(late, "Token".to_string())));
}

#[test]
fn demand_loads_a_reexported_value_when_the_body_uses_it() {
    isolated_test!(demand_loads_a_reexported_value_when_the_body_uses_it);
    let dir = Dir::new("exports");
    dir.write("first.rs", "pub fn get() -> u32 { 9 }");
    dir.write("second.rs", "pub const VALUE: u32 = 19;");
    dir.write("unused.rs", "fn common() -> u32 { 27 } pub fn other() -> u32 { common() }");
    let (p, t) = demand_fixture(&dir, &[("demo", r#"#![no_std]
        mod first; mod second; mod unused;
        pub use self::first::get;
        pub use self::second::VALUE;
        pub use self::unused::other;
        fn common() -> u32 { get() }
        pub fn run() -> u32 { get() + common() }
        pub fn next() -> u32 { VALUE }
    "#, &[])]);
    let store = memory();
    write_generation(&*store, &p, &t, make_recipe(&p, &t)).unwrap();
    dir.write("unused.rs", "unparseable {");
    let front = DemandFront::open(store, &p.session, Arc::default()).unwrap();
    let cancel = AtomicBool::new(false);
    let roots = |name| PoolRoots { owner: Some(named(&p, "demo", name)), ..Default::default() };
    let (mut program, mut types, runtime) = front.prepare_pool(None, roots("run"), &cancel).unwrap();
    assert_eq!(program.files.len(), 2);
    crate::typeck::check_demand_body(&program, &types, named(&program, "demo", "run")).unwrap();
    let selection = runtime.selection(None, roots("next"), &cancel).unwrap();
    runtime.extend(&mut program, &mut types, selection, &cancel).unwrap();
    assert_eq!(program.files.len(), 3);
    crate::typeck::check_demand_body(&program, &types, named(&program, "demo", "next")).unwrap();
}

#[test]
fn demand_adds_visible_impls_when_a_later_body_names_a_new_dependency() {
    isolated_test!(demand_adds_visible_impls_when_a_later_body_names_a_new_dependency);
    let dir = Dir::new("late-impl");
    std::fs::create_dir_all(dir.0.join("delayed")).unwrap();
    dir.write("delayed.rs", r#"
        pub mod unused;
        pub struct Token;
        impl late::Read for Token { fn read(self) -> u32 { 1 } }
    "#);
    dir.write("delayed/unused.rs", "pub fn unrelated() {}");
    let (p, t) = demand_fixture(&dir, &[
        ("early", "#![no_std] pub fn first() -> u32 { 7 }", &[]),
        ("late", r#"#![no_std]
            pub struct Thing;
            pub trait Read { fn read(self) -> u32; }
            impl Read for Thing { fn read(self) -> u32 { 9 } }
        "#, &[]),
        ("demo", r#"#![no_std]
            mod delayed;
            pub fn run() -> u32 { early::first() }
            pub fn next() -> u32 { late::Read::read(late::Thing) + late::Read::read(crate::delayed::Token) }
        "#, &[0, 1]),
    ]);
    let store = memory();
    write_generation(&*store, &p, &t, make_recipe(&p, &t)).unwrap();
    let front = DemandFront::open(store, &p.session, Arc::default()).unwrap();
    let cancel = AtomicBool::new(false);
    let roots = |name| PoolRoots { owner: Some(named(&p, "demo", name)), ..Default::default() };
    let (mut program, mut types, runtime) = front.prepare_pool(None, roots("run"), &cancel).unwrap();
    assert_eq!(program.crates.len(), 2);
    assert!(program.crate_sees(1, 0));
    dir.write("delayed/unused.rs", "unparseable {");
    let selection = runtime.selection(None, roots("next"), &cancel).unwrap();
    runtime.extend(&mut program, &mut types, selection, &cancel).unwrap();
    assert_eq!(program.crates.len(), 3);
    assert!(program.try_crate_sees(1, 2).unwrap());
    let method = named(&program, "demo", "read");
    assert_eq!(program.trait_item_def_id.get(&method), Some(&named(&program, "late", "read")));
    assert_eq!(program.files.len(), 4);
    assert_eq!(program.skipped_files.len(), 1);
    crate::typeck::check_demand_body(&program, &types, named(&program, "demo", "next")).unwrap();
}

#[test]
fn demand_projects_visible_impls_across_live_edits_and_batched_roots() {
    isolated_test!(demand_projects_visible_impls_across_live_edits_and_batched_roots);
    let dir = Dir::new("edited-views");
    let original = "#![no_std] pub fn revision() -> u32 { 1 }";
    let (p, t) = demand_fixture(&dir, &[
        ("api", r#"#![no_std]
            pub trait Read { type Output; }
            pub struct Source;
            impl Read for Source { type Output = u32; }
        "#, &[]),
        ("extra", "#![no_std] pub struct Extra; impl api::Read for Extra { type Output = u64; }", &[0]),
        ("middle", "#![no_std] pub fn unrelated() {}", &[1]),
        ("upstream", original, &[0, 2]),
        ("render", r#"#![no_std]
            pub fn field<T: api::Read<Output = u32>>(x: T::Output) -> <api::Source as api::Read>::Output { x }
        "#, &[0]),
        ("demo", "#![no_std] pub fn start() {}", &[3, 4]),
    ]);
    let store = memory();
    write_generation(&*store, &p, &t, make_recipe(&p, &t)).unwrap();
    let front = DemandFront::open(store, &p.session, Arc::default()).unwrap();
    let cancel = AtomicBool::new(false);
    let roots = |krate, name| PoolRoots { owner: Some(named(&p, krate, name)), ..Default::default() };
    dir.write("middle.rs", "unparseable {");
    dir.write("added.rs", "pub struct Live; impl api::Read for Live { type Output = u8; }");
    for batch in [false, true] {
        let start = if batch { "demo" } else { "render" };
        let path = dir.0.join(format!("{start}.rs"));
        let (mut program, mut types, runtime) = front.prepare_pool(path.to_str(), Default::default(), &cancel).unwrap();
        let stale = runtime.selection(None, roots("render", "field"), &cancel).unwrap();
        let field = roots("render", "field");
        let selection = if batch {
            runtime.select_batch(None, [field, roots("upstream", "revision")], &cancel, &|| Ok::<_, String>(())).unwrap()
        } else {
            let path = &p.file_paths[p.def(named(&p, "upstream", "revision")).file as usize];
            runtime.selection(Some(path), Default::default(), &cancel).unwrap()
        };
        runtime.extend(&mut program, &mut types, selection, &cancel).unwrap();
        assert!(!runtime.selection_current(&stale));
        // The changed dependency reaches an impl that the unchanged body
        // cannot name. Commit a declaration edit as the reload transaction does.
        let file = program.def(named(&program, "upstream", "revision")).file;
        let path = program.file_paths[file as usize].clone();
        let src = format!("{original} pub mod added;");
        let version = program.parse_version(file, &path, src.into_bytes()).unwrap();
        let plan = crate::reload::classify(&program, file, &version.pf, &path, &Default::default()).unwrap();
        let next = program.commit_version(version, &plan.pairs).unwrap();
        let items: Vec<_> = plan.added.into_iter().map(|(i, at)| (crate::ast::ItemId(i), at)).collect();
        let added = program.add_items(next, &items).unwrap();
        assert!(added.contains(&named(&program, "upstream", "Live")));
        assert!(types.collect_added(&program, &added, false).is_empty());
        runtime.refresh(&program, &types);
        let field = named(&program, "render", "field");
        let adt = |krate, name| types.tys.intern(TyKind::Adt(named(&program, krate, name), types.tys.mk_list(&[]), RegionArgsId::EMPTY));
        let output = named(&program, "api", "Output");
        assert_eq!(normalize(&types, &program, output, adt("api", "Source")), types.tys.u32_);
        assert_eq!(normalize(&types, &program, output, adt("upstream", "Live")), types.tys.u8_);
        crate::typeck::check_demand_body(&program, &types, field).unwrap();
        let index = ImplIndex::Trait(named(&program, "api", "Read"));
        let count = |view| types.impl_candidates(&program, CandidateQuery { index, view }).unwrap().len();
        assert_eq!(count(None), 3);
        assert_eq!(count(Some(program.def(named(&program, "upstream", "revision")).krate)), 3);
        assert_eq!(count(Some(program.def(field).krate)), 1);
    }
}

#[test]
fn demand_preserves_separate_destructors_and_implicit_trait_candidates() {
    isolated_test!(demand_preserves_separate_destructors_and_implicit_trait_candidates);
    let dir = Dir::new("implicit-impls");
    dir.write("cleanup.rs", "impl crate::Destroy for crate::Token { fn drop(&mut self) {} }");
    dir.write("negative.rs", "impl !crate::Eligible for crate::Token {}");
    dir.write("blanket.rs", "impl<T> crate::Tag for T {}");
    dir.write("unused.rs", "impl crate::Token { pub fn other(&self) {} }");
    let (p, t) = demand_fixture(&dir, &[("demo", r#"#![no_std]
        #[lang = "drop"] pub trait Destroy { fn drop(&mut self); }
        pub auto trait Eligible {}
        pub trait Tag {}
        pub struct Token;
        mod cleanup; mod negative; mod blanket; mod unused;
        pub fn run(_: Token) -> u32 { 7 }
    "#, &[])]);
    let store = memory();
    write_generation(&*store, &p, &t, make_recipe(&p, &t)).unwrap();
    dir.write("unused.rs", "unparseable {");
    let front = DemandFront::open(store, &p.session, Arc::default()).unwrap();
    let d = front.prepare(named(&p, "demo", "run"), None, &AtomicBool::new(false)).unwrap();
    assert_eq!(d.program.files.len(), 4);
    assert!(d.types.adt_destructor(named(&d.program, "demo", "Token")).is_some());
    for name in ["Eligible", "Tag"] {
        let candidates = |prog: &Program, tcx: &Tcx| tcx.impl_candidates(prog, CandidateQuery {
            index: ImplIndex::Trait(named(prog, "demo", name)), view: None,
        }).unwrap();
        let eager = candidates(&p, &t);
        let sparse = candidates(&d.program, &d.types);
        assert_eq!(eager.len(), 1);
        assert_eq!(sparse.len(), 1);
        assert_eq!(sparse[0].polarity, eager[0].polarity);
        assert_eq!(sparse[0].generics, eager[0].generics);
    }
}

#[test]
fn demand_reuses_verified_declarations_across_owners_and_turns() {
    isolated_test!(demand_reuses_verified_declarations_across_owners_and_turns);
    let dir = Dir::new("declaration-scans");
    let api = "#![no_std] pub struct Number(pub u32);";
    let (p, t) = demand_fixture(&dir, &[
        ("api", api, &[]),
        ("extra", "#![no_std] pub fn value() -> u32 { 4 }", &[]),
        ("stale", "#![no_std] pub fn value() -> u32 { 5 }", &[]),
        ("demo", r#"#![no_std]
            pub fn first(v: api::Number) -> u32 { v.0 }
            pub fn r#next() -> u32 { extra::value() }
            pub fn last() -> u32 { stale::value() }"#, &[0, 1, 2]),
    ]);
    let store = memory();
    write_generation(&*store, &p, &t, make_recipe(&p, &t)).unwrap();
    let mut pins = PinnedSources::default();
    pins.pin(&p.file_paths[0], api.as_bytes());
    dir.write("api.rs", "changed");
    dir.write("stale.rs", "#![no_std] pub fn value() -> u32 { 6 }");
    let front = DemandFront::open(store, &p.session, Arc::default()).unwrap().with_pinned(Arc::new(pins)).unwrap();
    let cancel = AtomicBool::new(false);
    let roots = |name| PoolRoots { owner: Some(named(&p, "demo", name)), ..Default::default() };
    let (mut program, mut types, runtime) = front.prepare_pool(None, roots("first"), &cancel).unwrap();
    assert_eq!(front.scan_counts(), (2, 2));
    let batch = [roots("first"), roots("next")];
    let selection = runtime.select_batch(None, batch, &cancel, &|| Ok::<_, String>(())).unwrap();
    runtime.extend(&mut program, &mut types, selection, &cancel).unwrap();
    assert_eq!(program.files.len(), 3);
    crate::typeck::check_demand_body(&program, &types, named(&program, "demo", "next")).unwrap();
    assert_eq!(front.scan_counts(), (3, 3));
    runtime.selection(None, roots("next"), &cancel).unwrap();
    assert_eq!(front.scan_counts(), (3, 3));
    let error = runtime.selection(None, roots("last"), &cancel).err().unwrap();
    assert!(error.contains("source revision unavailable") && error.contains("stale.rs"), "{error}");
    assert_eq!(front.scan_counts(), (4, 3));
}

/// A save of an included file before the front is restored: the load replays the generation's
/// text, in an item's expansion and a body's, and a file without a pin is still refused.
#[test]
fn demand_replays_pinned_includes_after_a_save() {
    isolated_test!(demand_replays_pinned_includes_after_a_save);
    let dir = Dir::new("pinned-includes");
    let note = dir.write("note.txt", "old");
    for i in 0..6 {
        dir.write(&format!("m{i}.rs"), r#"pub const NOTE: &str = include_str!("note.txt"); pub fn note() -> &'static str { NOTE }"#);
    }
    let (p, t) = demand_fixture(&dir, &[
        ("lib", r#"#![no_std] pub mod m0; pub mod m1; pub mod m2; pub mod m3; pub mod m4; pub mod m5; pub const NOTE: &str = include_str!("note.txt"); pub fn note() -> usize { NOTE.len() }"#, &[]),
        ("demo", r#"#![no_std] pub fn first() -> u8 { include_bytes!("note.txt")[0] } pub fn next() -> usize { lib::note() + lib::m0::note().len() + lib::m1::note().len() + lib::m2::note().len() + lib::m3::note().len() + lib::m4::note().len() + lib::m5::note().len() }"#, &[0]),
    ]);
    let store = memory();
    write_generation(&*store, &p, &t, make_recipe(&p, &t)).unwrap();
    dir.write("note.txt", "new");
    let cancel = AtomicBool::new(false);
    let roots = |name| PoolRoots { owner: Some(named(&p, "demo", name)), ..Default::default() };
    let open = || DemandFront::open(store.clone(), &p.session, Arc::default()).unwrap();
    assert!(open().prepare_pool(None, roots("first"), &cancel).is_err());
    let mut pins = PinnedSources::default();
    pins.pin(&note, b"old");
    let front = open().with_pinned(Arc::new(pins)).unwrap();
    let (mut program, mut types, runtime) = front.prepare_pool(None, roots("first"), &cancel).unwrap();
    assert!(program.sources.overridden_paths().is_empty());
    let selection = runtime.selection(None, roots("next"), &cancel).unwrap();
    runtime.extend(&mut program, &mut types, selection, &cancel).unwrap();
    for suffix in ["lib.rs", "m0.rs", "m1.rs", "m2.rs", "m3.rs", "m4.rs", "m5.rs"] {
        let f = program.files.iter().zip(program.file_paths.iter()).find(|(_, path)| path.ends_with(suffix)).unwrap().0;
        let text = f.bytes(f.src_len, f.src.len() as u32);
        assert!(text.windows(3).any(|w| w == b"old") && !text.windows(3).any(|w| w == b"new"), "{suffix}");
    }
}

#[test]
fn demand_selects_qualified_and_grouped_dependency_modules() {
    isolated_test!(demand_selects_qualified_and_grouped_dependency_modules);
    let dir = Dir::new("dependency-modules");
    dir.write("client.rs", "pub struct Client;");
    dir.write("common.rs", "pub const COUNT: usize = 4; pub const ZERO: u32 = 0;");
    dir.write("shader.rs", "pub struct Source;");
    dir.write("unused.rs", "pub struct Unused;");
    dir.write("local.rs", "pub struct Unrelated;");
    let (p, t) = demand_fixture(&dir, &[
        ("api", "#![no_std] pub mod client; pub mod common; pub mod shader; pub mod unused;", &[]),
        ("demo", r#"#![no_std]
            #[path = "local.rs"] mod client;
            use api::{client::*, common::*};
            pub fn take(_: Client, _: api::shader::Source) -> u32 {
                let _values = [ZERO; COUNT];
                ZERO
            }"#, &[0]),
    ]);
    let store = memory();
    write_generation(&*store, &p, &t, make_recipe(&p, &t)).unwrap();
    dir.write("unused.rs", "unparseable {");
    dir.write("local.rs", "unparseable {");
    let front = DemandFront::open(store, &p.session, Arc::default()).unwrap();
    let d = front.prepare(named(&p, "demo", "take"), None, &AtomicBool::new(false)).unwrap();
    assert_eq!(d.program.files.len(), 5);
    assert_eq!(d.program.skipped_files.len(), 2);
}

#[test]
fn demand_distinguishes_a_binary_from_its_namesake_library() {
    isolated_test!(demand_distinguishes_a_binary_from_its_namesake_library);
    let dir = Dir::new("namesake-lib");
    dir.write("widget.rs", "pub struct View;");
    let (mut p, _) = demand_fixture(&dir, &[("demo", "#![no_std] pub mod widget;", &[])]);
    let path = dir.write("main.rs", "#![no_std] use demo::widget::View; pub fn take(_: View) {}");
    let bin = p.load_crate("demo", &path, 2021, CfgSet::host(&p.session, &[]), vec![(p.crates[0].name, 0)]).unwrap();
    p.crates[bin as usize].is_bin = true;
    p.resolve_imports();
    assert!(p.errors.is_empty(), "{:?}", p.errors);
    let mut t = Tcx::new();
    t.collect(&p);
    assert!(t.errors.is_empty(), "{:?}", t.errors);
    let store = memory();
    write_generation(&*store, &p, &t, make_recipe(&p, &t)).unwrap();
    let front = DemandFront::open(store, &p.session, Arc::default()).unwrap();
    let d = front.prepare(named(&p, "demo", "take"), None, &AtomicBool::new(false)).unwrap();
    assert_eq!(d.program.crates.len(), 2);
    assert_eq!(d.program.crates[1].deps[0].1, 0);
    assert_eq!(d.program.files.len(), 3);
}

#[test]
fn demand_follows_glob_and_renamed_module_exports() {
    isolated_test!(demand_follows_glob_and_renamed_module_exports);
    let dir = Dir::new("module-exports");
    std::fs::create_dir_all(dir.0.join("geometry")).unwrap();
    dir.write("geometry.rs", "pub mod solver; pub mod payload; pub mod unused;");
    dir.write("geometry/solver.rs", "pub struct Range; pub struct Scale;");
    dir.write("geometry/payload.rs", "pub struct Payload;");
    dir.write("geometry/unused.rs", "pub struct Unused;");
    let (p, t) = demand_fixture(&dir, &[
        ("engine", "#![no_std] pub mod geometry;", &[]),
        ("facade", "#![no_std] pub use engine::*; pub use engine::geometry as renamed;", &[0]),
        ("demo", r#"#![no_std]
            use facade::geometry::solver as math;
            use facade::renamed::payload::{Payload};
            pub struct Wrap(pub math::Range, pub math::Scale, pub Payload);
            pub fn take(_: Wrap) {}"#, &[1]),
    ]);
    let store = memory();
    write_generation(&*store, &p, &t, make_recipe(&p, &t)).unwrap();
    dir.write("geometry/unused.rs", "unparseable {");
    let front = DemandFront::open(store, &p.session, Arc::default()).unwrap();
    let d = front.prepare(named(&p, "demo", "take"), None, &AtomicBool::new(false)).unwrap();
    assert_eq!(d.program.files.len(), 6);
    assert_eq!(d.program.skipped_files.len(), 1);
}

#[test]
fn demand_rejects_retry_after_an_unpublished_extension() {
    isolated_test!(demand_rejects_retry_after_an_unpublished_extension);
    let dir = Dir::new("unpublished");
    dir.write("unused.rs", "pub struct Unused;");
    let (p, t) = demand_fixture(&dir, &[
        ("extra", "#![no_std] pub mod unused; pub fn other() {}", &[]),
        ("demo", "#![no_std] pub fn entry() {}", &[0]),
    ]);
    let store = memory();
    write_generation(&*store, &p, &t, make_recipe(&p, &t)).unwrap();
    let front = DemandFront::open(store, &p.session, Arc::default()).unwrap();
    let cancel = AtomicBool::new(false);
    let entry = || PoolRoots { owner: Some(named(&p, "demo", "entry")), ..Default::default() };
    let (mut program, mut types, runtime) = front.prepare_pool(None, entry(), &cancel).unwrap();
    let extra = PoolRoots { owner: Some(named(&p, "extra", "other")), ..Default::default() };
    let more = runtime.selection(None, extra, &cancel).unwrap();
    // Fail collection after the new crate has registered a deferred module.
    program.errors.push("deferred declaration failed".into());
    let error = runtime.extend(&mut program, &mut types, more, &cancel).unwrap_err();
    assert!(error.contains("deferred declaration failed"), "{error}");
    assert_eq!(program.crates.len(), 2);
    assert_eq!(program.skipped_files.len(), 1);
    assert!(runtime.logical(1).is_none());
    program.errors.clear();
    let retry = runtime.selection(None, entry(), &cancel).unwrap();
    let error = runtime.extend(&mut program, &mut types, retry, &cancel).unwrap_err();
    assert!(error.contains("restart required"), "{error}");
    assert!(runtime.logical(1).is_none());
}

#[test]
fn demand_names_an_unrecorded_watched_file_by_its_path() {
    isolated_test!(demand_names_an_unrecorded_watched_file_by_its_path);
    let dir = Dir::new("unrecorded");
    let fixture = crate::dirs::Anchors::of(&[("ws", dir.0.to_str().unwrap())], &crate::std_dir());
    let previous = crate::dirs::set_target_anchors_override(Some(fixture));
    let web = dir.write("web.rs", "pub fn only_on_the_web() {}");
    let (p, t) = demand_fixture(&dir, &[("demo", "#![no_std] #[cfg(any())] mod web; pub fn run() {}", &[])]);
    settle_declarations(&p, &t);
    // The live watcher records every file of a package, even one no crate compiles.
    let mut facts = GraphFacts { root: 0, ..GraphFacts::default() };
    facts.inputs.insert((0, Input { kind: InputKind::Source, name: web.clone() }));
    let recipe = AppRecipe::of_program(&p, &facts).unwrap();
    assert!(recipe.crates[0].probes.keys().any(|i| i.kind == InputKind::Source && i.name == "\0ws\0web.rs"));
    let store = memory();
    write_generation(&*store, &p, &t, recipe).unwrap();
    let front = DemandFront::open(store, &p.session, Arc::default()).unwrap();
    let demo = p.crates[0].root_path().to_owned();
    assert_eq!((front.records(&demo), front.records(&web)), (Ok(true), Ok(false)));
    let cancel = AtomicBool::new(false);
    let error = front.prepare_pool(Some(&web), Default::default(), &cancel).err().unwrap();
    assert!(error.starts_with("unrecorded CodeDB path ") && error.ends_with("/web.rs") && !error.contains('\0'), "{error:?}");
    let (_, _, runtime) = front.prepare_pool(Some(&demo), Default::default(), &cancel).unwrap();
    assert_eq!(runtime.records(&web), Ok(false));
    crate::dirs::set_target_anchors_override(previous);
}

#[test]
fn demand_settles_scope_misses_a_skipped_value_leaf_cannot_bind() {
    isolated_test!(demand_settles_scope_misses_a_skipped_value_leaf_cannot_bind);
    let dir = Dir::new("leaf-misses");
    // A leaf of functions alone stays out of the selection until a body
    // names one of them, so the import below stays deferred. Every module
    // reaching it through a glob or a deferred import then waits on the leaf.
    dir.write("leaf.rs", "pub fn find(x: u32) -> u32 { x ^ 1 } pub fn rfind(x: u32) -> u32 { x ^ 2 }");
    dir.write("other.rs", "pub fn other(x: u32) -> u32 { x }");
    dir.write("search.rs", "use crate::leaf::{find, rfind}; pub struct Searcher { pub at: u32 }
        pub fn first(s: Searcher) -> u32 { find(s.at) ^ rfind(s.at) }");
    // Its pattern bindings are looked up as possible constants first.
    dir.write("chan.rs", "use crate::search::*; use crate::search::Searcher as Probe;
        pub fn channel(cap: u32) -> u32 { let (s, r) = (cap, cap ^ 1); s ^ r }
        pub fn probe(p: Probe) -> u32 { p.at }");
    let (p, t) = demand_fixture(&dir, &[("demo", "#![no_std] mod leaf; mod other; mod search; pub mod chan;", &[])]);
    let store = memory();
    write_generation(&*store, &p, &t, make_recipe(&p, &t)).unwrap();
    let front = DemandFront::open(store, &p.session, Arc::default()).unwrap();
    let cancel = AtomicBool::new(false);
    let roots = PoolRoots { owner: Some(named(&p, "demo", "channel")), ..Default::default() };
    let (program, types, _) = front.prepare_pool(None, roots, &cancel).unwrap();
    let module = |path: &str| (0..program.mods.len() as u32).find(|&m| program.def_path(program.mods[m as usize].def) == path).unwrap();
    let (leaf, other) = (module("demo::leaf"), module("demo::other"));
    assert!(program.skipped_files.contains_key(&leaf) && program.skipped_files.contains_key(&other));
    let def = named(&program, "demo", "channel");
    assert_eq!((types.typeck(&program, def).errors.len(), program.files.len()), (0, 3));
    // Loading can bind the leaf's own names (find, rfind) and those of
    // imports still open, wherever the miss waited (other), even one with a
    // namespace bound (Probe). A completed import is final (first, through
    // the glob): a miss of any other name is definite.
    let settled = front.settled_misses(&program, &[0]);
    for name in ["cap", "s", "r", "first"] { assert!(settled(leaf, name) && settled(other, name), "{name}"); }
    for name in ["find", "rfind", "Probe", ""] { assert!(!settled(leaf, name) && !settled(other, name), "{name}"); }
    assert!(!settled(module("demo::chan"), "cap"));
}

#[test]
fn demand_evaluates_impl_header_consts_like_a_full_build() {
    isolated_test!(demand_evaluates_impl_header_consts_like_a_full_build);
    let dir = Dir::new("header-consts");
    // Impl header constants cast a type-relative constant and name another
    // impl's trait constant. No executable provider exists while a front collects.
    dir.write("int.rs", "impl u16 { pub const BITS: u32 = 16; } impl u64 { pub const BITS: u32 = 64; }");
    dir.write("ipc.rs", r#"pub trait Encoding<const BYTE_LEN: usize, const FD_LEN: usize> {
            const BYTE_LEN: usize = BYTE_LEN;
            fn encode(&self) -> [u8; BYTE_LEN];
        }
        macro_rules! prims {
            ($($ty:ident)*) => { $(impl Encoding<{(Self::BITS / 8) as usize}, 0> for $ty {
                fn encode(&self) -> [u8; Self::BYTE_LEN] { [0; Self::BYTE_LEN] }
            })* }
        }
        prims!(u16 u64);
        pub fn len<const N: usize, T: Encoding<N, 0>>(t: &T) -> usize { let _ = t.encode(); N }"#);
    dir.write("hosted.rs", r#"use crate::ipc::Encoding;
        pub struct Id(pub u64);
        impl Encoding<{ u64::BYTE_LEN }, 0> for Id {
            fn encode(&self) -> [u8; Self::BYTE_LEN] { self.0.encode() }
        }"#);
    dir.write("user.rs", r#"use crate::ipc::{len, Encoding};
        pub fn width() -> usize { u16::BYTE_LEN + u64::BYTE_LEN + crate::hosted::Id::BYTE_LEN }
        pub fn send(x: u64) -> usize { len(&(x as u16)) + len(&x) + len(&crate::hosted::Id(x)) }"#);
    let (p, t) = demand_fixture(&dir, &[
        ("core", "mod int; pub mod prelude { pub mod rust_2021 {} }", &[]),
        ("demo", "pub mod ipc; pub mod hosted; pub mod user; pub fn run(x: u32) -> u32 { x ^ 1 }", &[0]),
    ]);
    let reported = |t: &Tcx| t.dcx.drain_reported().0.into_iter().map(|d| d.message).collect::<Vec<_>>();
    assert_eq!(reported(&t), Vec::<String>::new());
    let store = memory();
    write_generation(&*store, &p, &t, make_recipe(&p, &t)).unwrap();
    let front = DemandFront::open(store, &p.session, Arc::default()).unwrap();
    let cancel = AtomicBool::new(false);
    let d = front.prepare(named(&p, "demo", "width"), None, &cancel).unwrap();
    assert_eq!(reported(&d.types), Vec::<String>::new());
    let (prog, types) = (&d.program, &d.types);
    let encoding = named(prog, "demo", "Encoding");
    let env = crate::tcx::TypingEnv::fully_monomorphized(prog);
    let mut lens: Vec<u128> = prog.impls.iter().filter(|im| types.impl_trait(prog, im.def) == Some(encoding)).map(|im| {
        let tr = types.impl_trait_ref(prog, im.def, &types.generic_indices_of(prog, im.def).identity_args(&types.tys));
        let GenericArg::Const(len) = tr.args(&types.tys)[1] else { panic!("const argument") };
        let crate::consts::ConstKind::Alias(_, alias) = types.tys.const_kind(len) else { panic!("unevaluated header constant") };
        types.const_eval_resolve(prog, env, alias.kind.def_id(), &[]).unwrap().try_to_leaf(&types.tys).unwrap().to_bits(8)
    }).collect();
    lens.sort();
    assert_eq!(lens, [2, 8, 8]);
    crate::lower::demand_instance(prog, types, d.def, &[]).unwrap();
    assert_eq!(reported(types), Vec::<String>::new());

    // An extension's typeck infers the header constants through the solver.
    let roots = |name| PoolRoots { owner: Some(named(&p, "demo", name)), ..Default::default() };
    let (mut program, mut types, runtime) = front.prepare_pool(None, roots("run"), &cancel).unwrap();
    let selection = runtime.selection(None, roots("send"), &cancel).unwrap();
    runtime.extend(&mut program, &mut types, selection, &cancel).unwrap();
    let send = named(&program, "demo", "send");
    crate::typeck::check_demand_body(&program, &types, send).unwrap();
    crate::lower::demand_instance(&program, &types, send, &[]).unwrap();
    assert_eq!(reported(&types), Vec::<String>::new());

    // Built over the values the front evaluated without a provider, the code matches a full build's.
    let width = named(&p, "demo", "width");
    let (code, _unit) = demand_test_code(d.program, d.types, d.def, vec![], false);
    assert_eq!(code, demand_test_code(p, t, width, vec![], false).0);
}

#[test]
fn demand_reads_the_constants_of_defaults_and_aliases() {
    isolated_test!(demand_reads_the_constants_of_defaults_and_aliases);
    let dir = Dir::new("default-consts");
    let (p, t) = demand_fixture(&dir, &[
        ("api", "#![no_std] #![feature(associated_type_defaults)]
            pub type Buf<T = u8> = [T; { 1 + 1 }];
            pub trait Tr<const N: usize = { 1 + 1 }> { type Out = [u8; { 2 + 1 }]; }
            pub struct Made; impl Tr for Made {}
            pub struct Held<const N: usize = { 3 + 1 }> { pub a: [u8; N] } pub type DefaultHeld = Held;
            pub fn need<T: Tr<2>>(_: &T) -> u32 { 5 }", &[]),
        ("demo", "#![no_std] pub fn run(_: &api::Buf, _: &api::DefaultHeld) -> u32 { api::need(&api::Made) }", &[0]),
    ]);
    let store = memory();
    write_generation(&*store, &p, &t, make_recipe(&p, &t)).unwrap();
    let front = DemandFront::open(store, &p.session, Arc::default()).unwrap();
    let meta = front.reader().crate_meta(0).unwrap();
    let source = |d: DefId| {
        let Some((file, crate::def_collector::NodeId::AnonConst(e))) = p.def_node(d) else { panic!("constant") };
        let (lo, hi) = p.files[file as usize].ast.expr_span(e);
        String::from_utf8(p.files[file as usize].bytes(lo, hi).to_vec()).unwrap()
    };
    // The length `N` is the parameter itself, which no constant stands for.
    for d in ids(&p).filter(|&d| p.def(d).krate == 0 && p.def(d).kind == DefKind::AnonConst) {
        assert_eq!(meta.unstated.contains(&d.0), source(d) == "N", "{}", source(d));
    }
    let d = front.prepare(named(&p, "demo", "run"), None, &AtomicBool::new(false)).unwrap();
    let (prog, types) = (&d.program, &d.types);
    crate::typeck::check_demand_body(prog, types, d.def).unwrap();
    let env = crate::tcx::TypingEnv::fully_monomorphized(prog);
    let value = |c: crate::consts::Const| {
        let crate::consts::ConstKind::Alias(_, alias) = types.tys.const_kind(c) else { panic!("unevaluated constant") };
        types.const_eval_resolve(prog, env, alias.kind.def_id(), &[]).unwrap().try_to_leaf(&types.tys).unwrap().to_bits(8)
    };
    for (name, expected) in [("Buf", 2), ("Out", 3)] {
        let TyKind::Array(_, len) = *types.tys.kind(types.type_of(prog, named(prog, "api", name)).unwrap()) else { panic!("array") };
        assert_eq!(value(len), expected, "{name}");
    }
    let TyKind::Adt(_, args, _) = *types.tys.kind(types.type_of(prog, named(prog, "api", "DefaultHeld")).unwrap()) else { panic!("struct") };
    let TyKind::Const(len) = *types.tys.kind(types.tys.list(args)[0]) else { panic!("const argument") };
    assert_eq!(value(len), 4);
    let made = types.tys.intern(TyKind::Adt(named(prog, "api", "Made"), types.tys.mk_list(&[]), RegionArgsId::EMPTY));
    let proves = |n: u128| {
        let n = crate::consts::ValTree::from_scalar_int(&types.tys, crate::consts::ScalarInt::try_from_uint(n, 8).unwrap());
        let n = crate::consts::Const::new_value(&types.tys, n, types.tys.usize_);
        holds(types, prog, TraitRef::new(&types.tys, named(prog, "api", "Tr"), &[GenericArg::Type(made), GenericArg::Const(n)]))
    };
    assert_eq!([proves(2), proves(3)], [true, false]);
}

#[test]
fn demand_pool_restores_a_shim_from_its_owner_declaration() {
    isolated_test!(demand_pool_restores_a_shim_from_its_owner_declaration);
    let dir = Dir::new("shim_owner");
    let (p, t) = demand_fixture(&dir, &[("demo", "#![no_std] pub trait Call { fn call(&self) -> u32; } pub fn run() -> u32 { 7 }", &[])]);
    let store = memory();
    write_generation(&*store, &p, &t, make_recipe(&p, &t)).unwrap();
    let front = DemandFront::open(store, &p.session, Arc::default()).unwrap();
    let cancel = AtomicBool::new(false);
    let owner = named(&p, "demo", "call");
    let body = PoolRoots { owner: Some(owner), ..Default::default() };
    let error = front.prepare_pool(None, body, &cancel).err().unwrap();
    assert!(error.contains("no collected body"), "{error}");
    // The backend synthesizes a shim (e.g. the `FnMut::call_mut` of a fn
    // item) from the trait method's declaration alone.
    let shim = PoolRoots { owner: Some(owner), shim: true, ..Default::default() };
    let (program, types, _) = front.prepare_pool(None, shim, &cancel).unwrap();
    let local = named(&program, "demo", "call");
    assert!(types.try_fn_sig(&program, local).unwrap().is_some());
}

#[test]
fn demand_restores_the_implicit_edition_prelude() {
    isolated_test!(demand_restores_the_implicit_edition_prelude);
    let dir = Dir::new("prelude");
    dir.write("items.rs", "pub trait Marker {} pub struct Token;");
    dir.write("inherent.rs", "impl str { pub fn marker(&self) -> bool { true } }");
    dir.write("constants.rs", "pub const WIDTH: u32 = 8;");
    dir.write("bound.rs", "pub trait Bound: Marker {} pub fn take(x: Token, s: &str) -> Token { s.marker(); x }");
    let (p, t) = demand_fixture(&dir, &[
        ("unused", "pub struct Unused;", &[]),
        ("core", "pub mod items; mod inherent; pub mod prelude { pub mod rust_2021 { pub use crate::items::{Marker, Token}; } }", &[]),
        ("demo", r#"mod bound; mod constants; pub use crate::constants::WIDTH;
            pub fn run(x: u32) -> u32 { x + 1 }
            pub fn width() -> u32 { WIDTH }
            pub fn later() { let _ = Token; }"#, &[0, 1]),
    ]);
    let store = memory();
    write_generation(&*store, &p, &t, make_recipe(&p, &t)).unwrap();
    // The implicit core shell is verified without lexing its declarations.
    let scalar = DemandFront::open(store.clone(), &p.session, Arc::default()).unwrap();
    scalar.prepare(named(&p, "demo", "run"), None, &AtomicBool::new(false)).unwrap();
    assert_eq!(scalar.scan_counts(), (2, 1));
    let front = DemandFront::open(store, &p.session, Arc::default()).unwrap();
    let d = front.prepare(named(&p, "demo", "take"), None, &AtomicBool::new(false)).unwrap();
    assert_eq!(d.program.crates.len(), 2);
    assert_eq!(d.program.prelude_crate, Some(0));
    assert!(d.types.inherent.contains_key(&TyKey::Str));
    assert_eq!(d.program.def(d.def).krate, 1);

    // Names in a later body can activate a previously deferred implicit
    // import. The next extension also needs an inherent primitive method.
    let cancel = AtomicBool::new(false);
    let roots = |name| PoolRoots { owner: Some(named(&p, "demo", name)), ..Default::default() };
    let (mut program, mut types, runtime) = front.prepare_pool(None, roots("run"), &cancel).unwrap();
    assert_eq!(program.files.len(), 2);
    for (name, count) in [("width", 3), ("later", 4), ("take", 6)] {
        let selection = runtime.selection(None, roots(name), &cancel).unwrap();
        runtime.extend(&mut program, &mut types, selection, &cancel).unwrap();
        assert_eq!(program.files.len(), count);
        crate::typeck::check_demand_body(&program, &types, named(&program, "demo", name)).unwrap();
    }
    assert!(types.inherent.contains_key(&TyKey::Str));
}

#[test]
fn demand_replays_declarative_body_before_codegen() {
    isolated_test!(demand_replays_declarative_body_before_codegen);
    let dir = Dir::new("replay");
    let (p, t) = demand_fixture(&dir, &[
        ("helpers", "#![no_std] #[macro_export] macro_rules! mask { () => { 41 } }", &[]),
        ("demo", r#"#![no_std]
            #[macro_use] extern crate helpers;
            macro_rules! generate { ($n:ident) => { pub fn $n(x:u32) -> u32 { x ^ mask!() } } }
            generate!(made);"#, &[0]),
    ]);
    let store = memory();
    write_generation(&*store, &p, &t, make_recipe(&p, &t)).unwrap();
    jit_obs().reset();
    let front = DemandFront::open(store, &p.session, Arc::default()).unwrap();
    let id = named(&p, "demo", "made");
    let d = front.prepare(id, None, &AtomicBool::new(false)).unwrap();
    assert!(jit_obs().snapshot().counters.expansions_replayed > 0);
    assert_eq!(demand_code(d).0, demand_test_code(p, t, id, vec![], false).0);
}

#[test]
fn desktop_demand_registers_a_transitive_proc_macro_from_the_host_graph() {
    isolated_test!(desktop_demand_registers_a_transitive_proc_macro_from_the_host_graph);
    let dir = Dir::new("macro-graph");
    let workspace = dir.0.canonicalize().unwrap();
    let workspace = workspace.to_str().unwrap();
    dir.write("Cargo.toml", "[workspace]\nresolver = \"2\"\nmembers = [\"demo\", \"bridge\", \"producer\", \"nested\"]\n");
    let mut recipe = super::recipe(4);
    let std = crate::std_dir();
    let anchors = crate::dirs::Anchors::current(&std);
    for (c, (name, manifest, source)) in recipe.crates.iter_mut().zip([
        ("nested", "[lib]\nproc-macro = true", "#[proc_macro] pub fn nested(t: TokenStream) -> TokenStream { t }"),
        ("producer", "[lib]\nproc-macro = true\n[dependencies]\nnested = { path = \"../nested\" }", "#[cfg(enabled)] #[proc_macro] pub fn id(t: TokenStream) -> TokenStream { t }"),
        ("bridge", "[dependencies]\nproducer = { path = \"../producer\" }", "pub use producer::*;"),
        ("demo", "[dependencies]\nbridge = { path = \"../bridge\" }", "use bridge::*; pub fn run() -> u32 { id!(42) }"),
    ]) {
        std::fs::create_dir_all(dir.0.join(name).join("src")).unwrap();
        dir.write(&format!("{name}/Cargo.toml"), &format!("[package]\nname = \"{name}\"\nversion = \"1.0.0\"\nedition = \"2021\"\n{manifest}\n"));
        dir.write(&format!("{name}/src/lib.rs"), source);
        c.name = name.into();
        c.proc_macro = matches!(name, "producer" | "nested");
        let path = if c.proc_macro {
            c.script.cfgs.push("enabled".into());
            format!("{std}/proc_macro/empty.rs")
        } else { format!("{workspace}/{name}/src/lib.rs") };
        c.root = anchors.anchored(&path).unwrap_or(path);
    }
    let session = Arc::new(crate::Session::default());
    crate::pmhost::install();
    assert!(crate::macro_reg::bang_index_for("demo", "id").is_none());
    let envs = recipe.desktop_macro_envs(&session, workspace, "demo", &[]).unwrap();
    assert_eq!(envs.len(), 4);
    assert!(crate::macro_reg::bang_index_for("demo", "id").is_some());
    // The nodes a warm demand rebuilds are the recorded ones when the effective environment is
    // one: cargo's `[env]` value, or the same value already set by the run's parent (a launcher
    // under Relax hands its program's `[env]` on), under feature selections too.
    std::fs::create_dir_all(dir.0.join(".cargo")).unwrap();
    dir.write(".cargo/config.toml", "[env]\nCODEDB_TEST_CONFIG_ENV = \"1\"\n");
    dir.write("demo/Cargo.toml", "[package]\nname = \"demo\"\nversion = \"1.0.0\"\nedition = \"2021\"\n\
        [dependencies]\nbridge = { path = \"../bridge\" }\n[features]\ndefault = [\"full\"]\nfull = []\nstandalone = []\n");
    let var = "CODEDB_TEST_CONFIG_ENV";
    let flags = ["--no-default-features", "--features", "standalone"].map(String::from);
    let nodes = |process: Option<&str>| {
        match process {
            Some(value) => std::env::set_var(var, value),
            None => std::env::remove_var(var),
        }
        crate::crates::set_config_env(crate::resolve::cargo_env(workspace).unwrap().0);
        recipe.desktop_macro_envs(&session, workspace, "demo", &flags).unwrap().into_values()
            .map(|e| (e.node(), e.digest(), e.vars().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>())).collect::<Vec<_>>()
    };
    let configured = nodes(None);
    assert_eq!(configured.len(), 4);
    assert!(configured.iter().all(|(_, _, vars)| vars.contains(&format!("{var}=1"))));
    assert_eq!(nodes(Some("1")), configured);
    assert_ne!(nodes(Some("0")), configured);
    std::env::remove_var(var);
    crate::crates::set_config_env(Vec::new());
    std::fs::remove_dir_all(dir.0.join(".cargo")).unwrap();
    dir.write("demo/Cargo.toml", "[package]\nname = \"demo\"\nversion = \"1.0.0\"\nedition = \"2021\"\n[dependencies]\nbridge = { path = \"../bridge\" }\n");
    // A receiver has the generation's full cfg and environment, without
    // desktop build-script deltas or the producer's process registry.
    for c in &mut recipe.crates[..2] {
        c.script.cfgs.clear();
        c.cfg.insert("enabled".into());
    }
    recipe.crates[1].image_deps.clear();
    let units = crate::unitgraph::unit_graph(&session, workspace, "demo", &[], false, &[]).unwrap();
    let graph = crate::unitgraph::load(&units, false, false).unwrap();
    recipe.register_macros(&session, graph, Some(&[None, None, None, None])).unwrap();
    assert!(crate::macro_reg::bang_index_for("demo", "id").is_some());
    // Restoring a hosted producer must retain the effective cfg and the
    // wrapper's caller edge even with no Cargo workspace on the receiver.
    recipe.crates[2].deps.push(("producer".into(), "producer".into()));
    recipe.crates[3].deps.push(("bridge".into(), "bridge".into()));
    let hosts = recipe.macro_hosts().unwrap();
    assert_eq!(hosts.len(), 2);
    let nested = crate::macro_reg::bang_index_for("demo", "nested").is_some();
    crate::macro_reg::REG.with(|cell| *cell.borrow_mut() = None);
    crate::native_macros::prepare().unwrap();
    let mut damaged = hosts.clone();
    damaged[0].root = format!("{workspace}/../outside.rs");
    assert!(recipe.embedded_macros(&session, &[None, None, None, None], &damaged, &anchors, workspace, "demo").is_err());
    damaged[0].root = "\0run\0host/lib.rs".into();
    assert!(recipe.embedded_macros(&session, &[None, None, None, None], &damaged, &anchors, workspace, "demo").is_err());
    std::fs::rename(dir.0.join("Cargo.toml"), dir.0.join("unavailable")).unwrap();
    recipe.embedded_macros(&session, &[None, None, None, None], &hosts, &anchors, workspace, "demo").unwrap();
    assert!(crate::macro_reg::bang_index_for("demo", "id").is_some());
    assert_eq!(crate::macro_reg::bang_index_for("demo", "nested").is_some(), nested);
    assert_eq!(recipe.macro_hosts().unwrap(), hosts);
    std::fs::rename(dir.0.join("unavailable"), dir.0.join("Cargo.toml")).unwrap();
    recipe.crates[2].root.push_str(".changed");
    assert!(recipe.desktop_macro_envs(&session, workspace, "demo", &[]).is_err());
}

#[test]
fn demand_native_derive_emits_the_same_method() {
    isolated_test!(demand_native_derive_emits_the_same_method);
    crate::codedb::macro_replay::register_serde();
    let dir = Dir::new("derive");
    let (p, t) = demand_fixture(&dir, &[("example", r#"#![no_std]
        pub struct Vec<T>(pub T);
        pub trait SerBin { fn ser_bin(&self, s: &mut Vec<u8>); }
        #[derive(SerBin)] pub struct Record {}"#, &[])]);
    let id = ids(&p).find(|&d| p.name(d) == "ser_bin" && p.def(d).kind == DefKind::AssocFn
        && p.def(p.def(d).parent).kind == DefKind::Impl).unwrap();
    let store = memory();
    write_generation(&*store, &p, &t, make_recipe(&p, &t)).unwrap();
    let front = DemandFront::open(store, &p.session, Arc::default()).unwrap();
    let d = front.prepare(id, None, &AtomicBool::new(false)).unwrap();
    assert!(!d.program.files[0].pm_editions.is_empty());
    assert_eq!(demand_code(d).0, demand_test_code(p, t, id, vec![], false).0);
}

#[test]
fn demand_blanket_selection_and_cross_crate_instantiation() {
    isolated_test!(demand_blanket_selection_and_cross_crate_instantiation);
    let dir = Dir::new("blanket");
    let (p, t) = demand_fixture(&dir, &[
        ("spare", "#![no_std] pub struct Other;", &[]),
        ("shapes", r#"#![no_std]
            pub trait Tag {}
            pub trait Area { type Unit; const SIDES: u32; }
            impl<T: Tag> Area for T { type Unit = u32; const SIDES: u32 = 4; }
            pub fn identity<T>(v: T) -> T { v }"#, &[]),
        ("demo", r#"#![no_std]
            use shapes::{Tag, Area};
            pub struct Local; impl Tag for Local {}
            pub struct Opaque;
            pub fn run() -> u32 { shapes::identity::<u32>(<Local as Area>::SIDES) }"#, &[1]),
    ]);
    let store = memory();
    write_generation(&*store, &p, &t, make_recipe(&p, &t)).unwrap();
    let front = DemandFront::open(store, &p.session, Arc::default()).unwrap();
    let id = named(&p, "demo", "run");
    let d = front.prepare(id, None, &AtomicBool::new(false)).unwrap();
    assert_eq!(d.program.crates.len(), 2);
    for (p, t) in [(&p, &t), (&d.program, &d.types)] {
        let adt = |name| t.tys.intern(TyKind::Adt(named(p, "demo", name), t.tys.mk_list(&[]), RegionArgsId::EMPTY));
        let local = adt("Local");
        for name in ["Tag", "Area"] {
            let tr = named(p, "shapes", name);
            let goal = |ty| TraitRef::new(&t.tys, tr, &[GenericArg::Type(ty)]);
            assert!(holds(t, p, goal(local)));
            assert!(!holds(t, p, goal(adt("Opaque"))));
        }
        assert_eq!(normalize(t, p, named(p, "shapes", "Unit"), local), t.tys.u32_);
        crate::typeck::check_demand_body(p, t, named(p, "demo", "run")).unwrap();
    }
    let generic = named(&p, "shapes", "identity");
    let g = front.prepare(generic, None, &AtomicBool::new(false)).unwrap();
    let (u, v) = (t.tys.u32_, g.types.tys.u32_);
    assert_eq!(demand_test_code(g.program, g.types, g.def, vec![v], true).0,
        demand_test_code(p, t, generic, vec![u], false).0);
}

#[test]
fn demand_edits_are_private_and_failed_edits_leave_running_revision_intact() {
    isolated_test!(demand_edits_are_private_and_failed_edits_leave_running_revision_intact);
    let dir = Dir::new("edit");
    let old = "#![no_std] pub fn cold(x: u32) -> u32 { x ^ 37 }";
    let next = "#![no_std] pub fn cold(x: u32) -> u32 { x ^ 42 }";
    let (p, t) = demand_fixture(&dir, &[("demo", old, &[])]);
    let store = memory();
    write_generation(&*store, &p, &t, make_recipe(&p, &t)).unwrap();
    let sources = Arc::new(crate::source::SourceRegistry::default());
    sources.register(&p.file_paths[0], Arc::from(old.as_bytes())).unwrap();
    let front = DemandFront::open(store.clone(), &p.session, sources).unwrap();
    let id = named(&p, "demo", "cold");
    let base = front.program.definition(id).unwrap().unwrap().file;
    let cancel = AtomicBool::new(false);
    let session = p.session.clone();
    let (expected, _expected_unit) = demand_test_code(p, t, id, vec![], false);
    let (new, types) = demand_fixture(&dir, &[("demo", next, &[])]);
    let target = named(&new, "demo", "cold");
    let (edited, _edited_unit) = demand_test_code(new, types, target, vec![], false);
    assert_ne!(expected, edited);
    let scope = relax_front::codedb_front::LoadScope::new(base.root, &cancel);
    let handle = front.program.file_handle(base).unwrap();
    for _ in 0..2 {
        handle.with_view(&scope, &mut |view| {
            let file = view.parsed();
            assert_eq!(&file.src[..file.src_len as usize], old.as_bytes());
            Ok(())
        }).unwrap();
        handle.evict();
    }
    let edit = |s: &str| SourceEdit { base, bytes: Arc::from(s.as_bytes()) };
    let d = front.prepare(id, Some(&edit(next)), &cancel).unwrap();
    assert!(d.is_edit());
    let (candidate, _candidate_unit) = demand_code(d);
    assert_eq!(candidate, edited);
    let (baseline, _baseline_unit) = demand_code(front.prepare(id, None, &cancel).unwrap());
    assert_eq!(baseline, expected);
    assert!(front.prepare(id, Some(&edit("#![no_std] pub fn cold(x:u32) -> u32 { true }")), &cancel).is_err());
    assert!(front.prepare(id, Some(&edit("#![no_std] pub fn cold(x:u64) -> u64 { x }")), &cancel).is_err());
    let mut stale = edit(next);
    stale.base.source_sha256[0] ^= 1;
    assert!(front.prepare(id, Some(&stale), &cancel).is_err());
    assert!(front.prepare(id, None, &AtomicBool::new(true)).is_err());
    let (unchanged, _unchanged_unit) = demand_code(front.prepare(id, None, &cancel).unwrap());
    assert_eq!(unchanged, expected);
    let unpinned = DemandFront::open(store, &session, Arc::default()).unwrap();
    assert!(unpinned.prepare(id, None, &cancel).is_err());
    let (overlay, _overlay_unit) = demand_code(unpinned.prepare(id, Some(&edit(next)), &cancel).unwrap());
    assert_eq!(overlay, edited);
}

#[test]
fn demand_pool_gate_stages_before_publication_and_rechecks_the_fence() {
    isolated_test!(demand_pool_gate_stages_before_publication_and_rechecks_the_fence);
    use crate::cache::pool_bind::{Binding, Boot, Launch, Static, Storage, Tls};
    use crate::owner::{call, Class};
    use crate::cache::pool_identity::{CrateLogicalId, CrateRevId, DefPathId};
    use crate::cache::pool_pack::{self as pack, tests::{MemFile, MemPool}};
    use crate::cache::pool_runtime::AppFactEnv;
    use crate::cache::pool_symbols::{Arg, DefBytes, Node, SymArena, TyBytes};
    use crate::jit::{demand_test_attach, demand_test_miss, pool_demand, Unit};
    use crate::syms::{DataKind, SymKind};
    use std::sync::atomic::Ordering::Relaxed;
    use relax_pool_wire::{FileId16, GenTuple, LoweringMode, NeverCancel, PoolFile, PoolFileKind, PoolReader, SelectorV2};

    let dir = Dir::new("gate");
    let fixture = crate::dirs::Anchors::of(&[("ws", dir.0.to_str().unwrap())], &crate::std_dir());
    let previous = crate::dirs::set_target_anchors_override(Some(fixture));
    let names: Vec<_> = (0..20).map(|i| format!("spare{i}")).collect();
    let mut crates: Vec<_> = names.iter().map(|n| (n.as_str(), "#![no_std] pub fn outside() -> u32 { 99 }", &[] as &[u32])).collect();
    crates[0].1 = "#![no_std] pub static mut SPARE: u64 = 20; pub fn outside() -> u32 { 99 }";
    crates[1].1 = "#![no_std] pub fn generic<T>(x:u32) -> u32 { let _f = move |v:u32| x ^ v; x }";
    let mut source = r#"#![no_std]
        #[repr(C)] pub struct Cell { pub low:u64, pub high:u64 }
        pub static mut VALUE:u64 = 10;
        mod intrinsics_mem {
            extern "relax-intrinsic" {
                pub fn type_id<T>() -> u64;
                pub fn type_id_hi<T>() -> u64;
            }
        }
        pub fn entry(x:u32, out:&mut Cell) -> u32 {
            unsafe {
                out.low = intrinsics_mem::type_id::<Cell>();
                out.high = intrinsics_mem::type_id_hi::<Cell>();
            }
            x ^ 37
        }"#.to_owned();
    source.push_str(" pub fn parent(x:u32) -> u32 { let _f = move |v:u32| x ^ v; x }");
    for i in 0..200 { source.push_str(&format!(" pub fn other{i}() -> u32 {{ {i} }}")); }
    crates.push(("demo", &source, &[1]));
    let (p, t) = demand_fixture(&dir, &crates);
    let store = memory();
    let recipe = make_recipe(&p, &t);
    let krate = recipe.crates[20].id;
    let root = CrateLogicalId(krate.logical);
    let def = named(&p, "demo", "entry");
    let anchors = crate::dirs::Anchors::current(&crate::std_dir());
    let path = |krate, name: &str| {
        let d = named(&p, krate, name);
        let id = recipe.crates[p.def(d).krate as usize].id.logical;
        let key = DefPathId::of(&p, CrateLogicalId(id), d, &anchors).unwrap();
        (id, DefBytes(key.bytes().into()), name.to_owned())
    };
    let value = path("demo", "VALUE").1;
    let spare = path("spare0", "SPARE").1;
    let mut paths = vec![path("demo", "entry"), path("spare0", "outside")];
    paths.extend((0..200).map(|i| path("demo", &format!("other{i}"))));
    paths.push(path("demo", "parent"));
    let parent = named(&p, "demo", "parent");
    let generic = named(&p, "spare1", "generic");
    let generic_path = path("spare1", "generic");
    // The owner cannot name its caller's Cell. Encode *const demo::Cell
    // with an empty region list and no ADT parameters.
    let cell = path("demo", "Cell").1;
    let mut arg = vec![11, 0, 12];
    arg.extend_from_slice(&(cell.0.len() as u32).to_le_bytes());
    arg.extend_from_slice(&cell.0);
    arg.extend_from_slice(&[0; 8]);
    let arg = Arg::Ty(TyBytes(arg.into()));
    let type_id = |p: &Program, t: &Tcx| {
        let ty = t.tys.intern(TyKind::Adt(named(p, "demo", "Cell"), t.tys.mk_list(&[]), RegionArgsId::EMPTY));
        crate::stable::type_hash(p, t, ty)
    };
    let expected_type = type_id(&p, &t);
    let commit = write_generation(&*store, &p, &t, recipe).unwrap();
    let session = p.session.clone();
    let (expected, eager) = demand_test_code(p, t, def, vec![], false);
    let mut units = Vec::new();
    for (changed, closure, cross_crate) in [(true, false, false), (false, false, false), (false, true, false), (false, true, true)] {
        let mut arena = SymArena::new();
        let mut bindings = Vec::new();
        let mut rows = Vec::new();
        for path in &paths {
            let (id, def, name) = if cross_crate && path.2 == "parent" { &generic_path } else { path };
            let args = if name == "generic" { vec![arg.clone()] } else { vec![] };
            let key = arena.intern(*id, Node::Instance { def: def.clone(), args }).unwrap();
            let mut identity = Vec::new();
            arena.identity(*id, key, &mut Vec::new()).encode(&mut identity).unwrap();
            let family = pack::digest(&arena.sym(key).0);
            rows.push(pack::BindingModel::new(identity, family, LoweringMode::Normal, None).unwrap());
            bindings.push(Binding { sym: arena.sym(key), family, name: name.as_str().into(), prepared: true, forward: None });
        }
        let owner = arena.lookup(&bindings.last().unwrap().sym).unwrap();
        let place = crate::cache::pool_bind::first_closure_place(&eager, if cross_crate { generic } else { parent });
        let namespace = arena.krate(owner);
        let key = arena.intern(namespace, Node::Closure { owner, place, captures: vec![] }).unwrap();
        let mut identity = Vec::new();
        arena.identity(namespace, key, &mut Vec::new()).encode(&mut identity).unwrap();
        rows.push(pack::BindingModel::new(identity, hash(2), LoweringMode::Normal, None).unwrap());
        bindings.push(Binding { sym: arena.sym(key), family: hash(2), name: "closure".into(), prepared: true, forward: None });
        let sym = bindings[0].sym;
        let demand = if closure { arena.sym(key) } else { sym };
        let order: Vec<_> = (0..bindings.len() as u64).collect();
        let recipe = pack::RecipeSpec { seal: seal(), entry: 0, main: 0, lang_item: None,
            startup: vec![0], cold: order[1..].to_vec(), ctors: vec![], order, data: vec![], statics: vec![], vtables: vec![] };
        let mut model = pack::IndexModel::default();
        model.apps.insert(recipe.seal.key, pack::AppModel { recipe, bindings: rows });
        let bytes = Arc::new(model.encode(1).unwrap());
        let index = GenTuple { generation: 1, index_id: FileId16([1; 16]), root_len: bytes.len() as u64, root_sha256: pack::digest(&bytes) };
        let pool = Arc::new(MemPool::default());
        pool.lock().files.insert(PoolFile { kind: PoolFileKind::Index, id: index.index_id }, MemFile::Bytes(bytes.clone()));
        pool.lock().selector = Some(SelectorV2::new(index, None).unwrap());
        let launch = Launch { index, seal: seal(), source: fence(), root, revision: CrateRevId(krate.revision),
            dispatch_abi: hash(5), routes_allocator: false, ctors: vec![], main: sym, lang: None };
        let current = Arc::new(RwLock::new(fence()));
        let facts = Arc::new(AppFactEnv::new(&launch.seal, launch.dispatch_abi).unwrap());
        let mut live = Unit::new_code_only(&session, false);
        // The first successful fixture retains the process-wide tier queue.
        if closure { live.tier1 = None; }
        let address = live.rw_data(8, 8);
        let initial = live.syms.snapshot_static(address, 8, 8);
        let other_address = live.rw_data(8, 8);
        let later = live.syms.snapshot_static(other_address, 8, 8);
        let tls = live.tls_alloc(9, 8) as u64;
        let thread = live.syms.snapshot_tls(tls);
        let mut storage = Storage::default();
        let ro = live.data_block(24, 8);
        let table = live.syms.add_data(ro, 24, 8, DataKind::Relocs(vec![(0, initial), (8, later), (16, thread)]), false);
        storage.ro_addrs.push(ro);
        // Pool file ordinals are deliberately the reverse of demand order.
        let sites = ["spare0.rs", "demo.rs", "spare2.rs"].map(|file| {
            let path = dir.0.join(file);
            let name = path.to_str().unwrap();
            let id = storage.site_files.len() as u32;
            storage.site_files.insert(id, crate::cache::pool_runtime::pool_file_id(&anchors, name).unwrap());
            live.syms.value(live.site_syms_raw(id, name, 1, 1, 1, "same location"))
        });
        storage.statics.push(Static { def: value.clone(), unbound: initial.id, address, size: 8, initial: None });
        storage.statics.push(Static { def: spare.clone(), unbound: later.id, address: other_address, size: 8, initial: None });
        storage.tls.insert(hash(11), Tls { def: value.clone(), order: 0, unbound: thread.id,
            value: tls, fixed: false, init: Some(8) });
        let boot = Boot { launch, lease: Arc::new(pool.pin_generation().unwrap().unwrap()), current: current.clone(),
            arena, sharing: Default::default(), storage, bindings };
        pool_demand::freeze(&mut live, boot, &NeverCancel).unwrap();
        pool_demand::enable(&mut live, pool, facts, 0, Default::default(), Arc::default()).unwrap();
        let slot = live.hydrate.pool_bridge().unwrap().slot(demand).unwrap();
        jit_obs().reset();
        demand_test_miss(&mut live, slot);
        let front = DemandFront::open(store.clone(), &session, Arc::default()).unwrap();
        assert_eq!(front.reader().stats().segments_read, 0);
        let stage = live.hydrate.stage_codedb_demand(&front, &AtomicBool::new(false)).unwrap();
        assert!(!live.hydrate.is_ready());
        assert!(live.prog.files.is_empty());
        if cross_crate {
            demand_test_attach(&mut live, stage, expected_type).unwrap();
            let obs = jit_obs().snapshot();
            assert_eq!(obs.counters.crates_deserialized, 2);
            assert_eq!(obs.counters.files_parsed, 2);
            assert_eq!(obs.counters.slots_bound, 2);
            assert_eq!(obs.counters.codedb_phys_bytes, commit.root_len + commit.segments[1].len + commit.segments[20].len);
            assert_eq!(type_id(&live.prog, &live.tcx), expected_type);
        } else if changed {
            current.write().unwrap().sequence += 1;
            assert!(demand_test_attach(&mut live, stage, expected_type).is_err());
            assert!(live.prog.files.is_empty());
            assert!(!live.hydrate.is_ready());
        } else {
            let code = demand_test_attach(&mut live, stage, expected_type).unwrap();
            if !closure { assert_eq!(code, expected); }
            assert_eq!(live.prog.codedb_generation(), Some(front.reader().id().digest.0));
            let obs = jit_obs().snapshot();
            eprintln!("type_id={expected_type:032x} {}", obs.format(if closure { "G3b" } else { "G3a" }));
            assert_eq!(obs.counters.genuine_misses, 1);
            assert_eq!(obs.counters.slots_bound, if closure { 2 } else { 1 });
            assert_eq!(obs.counters.crates_deserialized, 1);
            assert_eq!(obs.counters.files_parsed, 1);
            assert_eq!(obs.counters.codedb_phys_bytes, commit.root_len + commit.segments[20].len);
            assert_eq!(obs.counters.frontend_starts, 1);
            assert!(obs.counters.codedb_phys_bytes <= 6 << 20);
            assert_eq!(obs.counters.keys_decoded, obs.counters.slots_bound);
            assert_eq!((obs.counters.legacy_reads, obs.counters.legacy_mappings, obs.counters.legacy_writes), (0, 0, 0));
            assert_eq!(type_id(&live.prog, &live.tcx), expected_type);
            let d = named(&live.prog, "demo", "VALUE");
            assert_eq!(call(Class::Program, || live.static_addr(d)), address);
            assert_eq!(live.syms.value(live.tls_places[&d].sym), tls);
            let bridge = live.hydrate.pool_bridge().unwrap().clone();
            let storage = bridge.sparse_storage.get().unwrap();
            let DataKind::Relocs(first) = live.syms.kind_at(ro) else { panic!("missing snapshot references") };
            assert!(matches!(live.syms.kind_ref(first[0].1.id), Some(SymKind::Static(def)) if *def == d));
            assert_eq!(first[1].1, later);
            assert_eq!(first[2].1, live.tls_places[&d].sym);
            assert!(matches!(crate::syms::read_obj(&live, table.plus(8), 8), relax_backend::passes::RoRead::Ptr(s) if s == later));
            assert_eq!(storage.data.visited.load(Relaxed), 2);
            let other = named(&live.prog, "demo", "other0");
            let word = crate::jit::slot_word(&live, 2);
            assert_eq!(call(Class::Program, || live.fn_id(crate::jit::FnKey::Inst(other, vec![]))), 2);
            assert_eq!(crate::jit::slot_word(&live, 2), word);
            assert_eq!(live.fns.len(), paths.len() + 1);
            assert_eq!(live.prog.crates.len(), 1);
            assert_eq!(live.site(0, 1, "same location"), sites[1]);
            assert_eq!(storage.visited_sites.load(Relaxed), 0);
            // Both a live destination and two pending sites aiming at the
            // same new destination must fail without changing either index.
            let site_files = |u: &Unit| {
                let rows = u.sites.lock().unwrap();
                sites.map(|i| rows[i as usize].file)
            };
            let [a, current, b] = site_files(&live);
            assert_eq!(current, 0);
            call(Class::Program, || {
                for moves in [&[(a, current)][..], &[(a, 1), (b, 1)]] {
                    assert_eq!(live.demand_test_preflight_files(moves).unwrap_err(), "conflicting pool site");
                }
            });
            assert_eq!(site_files(&live), [a, current, b]);
            assert_eq!(live.site(a, 1, "same location"), sites[0]);
            assert_eq!(live.site(b, 1, "same location"), sites[2]);
            let checked = storage.visited_sites.load(Relaxed);
            assert_eq!(checked, 3);
            let before = live.prog.defs.len();
            let indexed = jit_obs().snapshot().counters.sparse_defs_indexed;
            assert_ne!(indexed, 0);
            assert_eq!(crate::jit::demand_test_cold_leaf(&mut live, 1), 99);
            assert_eq!(jit_obs().snapshot().counters.sparse_defs_indexed - indexed, (live.prog.defs.len() - before) as u64);
            assert_eq!(jit_obs().snapshot().counters.genuine_misses, 2);
            let outside = named(&live.prog, "spare0", "outside");
            assert_eq!(call(Class::Program, || live.fn_id(crate::jit::FnKey::Inst(outside, vec![]))), 1);
            assert_eq!(live.fns.len(), paths.len() + 1);
            assert_eq!(live.prog.crates.len(), 2);
            assert_eq!(live.site(0, 1, "same location"), sites[1]);
            assert_eq!(live.site(1, 1, "same location"), sites[0]);
            assert_eq!(storage.visited_sites.load(Relaxed), checked + 1);
            assert_eq!(storage.data.visited.load(Relaxed), 3);
            let DataKind::Relocs(second) = live.syms.kind_at(ro) else { panic!("missing rebound references") };
            let spare_def = named(&live.prog, "spare0", "SPARE");
            assert!(matches!(live.syms.kind_ref(second[1].1.id), Some(SymKind::Static(def)) if *def == spare_def));
            assert!(matches!(crate::syms::read_obj(&live, table.plus(8), 8), relax_backend::passes::RoRead::Ptr(s) if s == second[1].1));
            assert_eq!((second[0], second[2]), (first[0], first[2]));
            assert_eq!(type_id(&live.prog, &live.tcx), expected_type);
            if !closure {
                crate::cache::pool_record::test_sparse_prewarm(&mut live, &bytes);
                assert_eq!(crate::jit::demand_test_exit_leaf(&mut live, 139), 137);
            }
            let path = dir.0.join("spare2.rs");
            let file = live.prog.file_paths.len() as u32;
            assert_eq!(crate::jit::demand_test_file(&mut live, path.to_str().unwrap()), Some(file));
            assert_eq!(live.site(file, 1, "same location"), sites[2]);
            assert_eq!(storage.visited_sites.load(Relaxed), checked + 2);
            assert_eq!(storage.data.visited.load(Relaxed), 3);
            if !closure {
                crate::owner::begin_exit();
                crate::jit::test_retiring_pool_slot(&mut live, 140);
            }
        }
        units.push(live);
    }
    crate::dirs::set_target_anchors_override(previous);
}
