use super::*;
use crate::cache::pool_symbols::{tests::{def as pool_def, ty as pool_ty, every_kind}, CoroFrame, CoroutineNode, Node, OwnerPlace, SymArena};
use relax_base::sha256::sha256;
use relax_front::program::{DefKind, Prim};
use relax_pool_wire::{recipe::{AppKey, AppSeal}, Digest32, SourceFence};
use std::collections::{BTreeMap, BTreeSet};

fn def(name: &str) -> DefPath { DefPath::new(PathData::from_pool(pool_def(name)).unwrap()) }
fn ty(name: &str) -> TermBytes { TermBytes::new(TermData { code: name.as_bytes().into(), paths: vec![] }) }

fn hash(byte: u8) -> Digest32 { Digest32([byte; 32]) }

fn id(index: u32) -> CrateIdentity {
    CrateIdentity { logical: Digest32(sha256(&index.to_le_bytes())), revision: hash(4) }
}

fn seal() -> AppSeal {
    AppSeal {
        key: AppKey { app_id_digest: hash(1), target_triple_digest: hash(2), profile_digest: hash(3) },
        source_seal: hash(4), std_digest: hash(5), abi: hash(6), codegen_id: hash(7),
        host_provided_abi: hash(8), feature_flags: 3, profile_flags: 7, build_env_digest: hash(9),
    }
}

fn recipe(count: u32) -> AppRecipe {
    let crates = (0..count).map(|i| {
        let root = format!("pkg{i}/lib.rs");
        let source = Input { kind: InputKind::Source, name: root.clone() };
        PreCrate {
            id: id(i), name: format!("pkg{i}"), root, edition: 2021, cfg: BTreeSet::new(),
            deps: vec![], proc_macro: false, is_bin: false, harness: false,
            image_deps: i.checked_sub(1).into_iter().collect(), image_dep_names: vec![],
            script: ScriptDelta::default(), probes: BTreeMap::from([(source, Some(hash(2)))]),
            late: BTreeMap::new(),
        }
    }).collect();
    AppRecipe {
        root: count - 1, crates, order: FrontOrder { set: 9, identity: 11, common: 1 },
        provided_host: None, interfaces: Default::default(),
    }
}

fn empty(id: CrateIdentity) -> CrateMeta {
    CrateMeta {
        id, files: BTreeMap::new(), definitions: BTreeMap::new(), modules: BTreeMap::new(),
        slots: BTreeMap::new(), impls: BTreeMap::new(), expansions: BTreeMap::new(), replay: BTreeMap::new(),
        provenance: BTreeMap::new(), dependents: BTreeMap::new(), headers: BTreeMap::new(),
        variants: BTreeMap::new(), references: BTreeMap::new(), unstated: BTreeSet::new(),
        crate_name: "pkg".into(), recursion_limit: 128,
    }
}

fn metadata() -> CrateMeta {
    let mut meta = empty(id(0));
    for (instance, name) in [(12, "one"), (314, "two")] {
        meta.files.insert(instance, FileInstance {
            path: "src/shared.rs".into(), source: hash(3), module: def(name), occurrence: 0,
        });
    }
    meta.modules.insert(8, Module {
        definition: 11, normal: 8, lexical_parent: None, parent_mod: None,
        bindings: vec![Binding { name: "work".into(), namespace: Namespace::Value, target: def("work"),
            visibility: Visibility::Public, import_flags: 1 }],
        globs: vec![(def("lib"), Visibility::Public)], anon_traits: vec![(def("lib::Trait"), true)],
    });
    let row = |name: &str, kind, parent, body| Definition {
        path: def(name), name: name.into(), kind, file: 12, scope: 8, sub: 0,
        visibility: Visibility::Restricted { module: def("one") }, parent, body,
        ty: Some(ty("u32")), signature: None,
    };
    meta.definitions.insert(11, row("one", DefKind::Mod, None, None));
    let mut owner = row("work", DefKind::Fn, Some(11), None);
    owner.signature = Some(Signature {
        parameters: vec![Parameter::Type, Parameter::Const { ty: ty("usize") }], predicates: vec![],
        inputs: vec![ty("T")], result: ty("u32"), abi: "Rust".into(), flags: 4, variadic: false,
        requires_unsafe: false, target_features: vec![("simd".into(), true)], bound_regions: 0, generics: 2,
        parent_generics: 0, contract: None,
    }.into());
    meta.definitions.insert(300, owner);
    meta.definitions.insert(19, row("work::local", DefKind::AnonConst, Some(300),
        Some(BodyPlace { skeleton: 300, ordinal: 4 })));
    meta.definitions.insert(12551, row("{closure#1137}@12551", DefKind::Closure, Some(19),
        Some(BodyPlace { skeleton: 300, ordinal: 1137 })));
    meta
}

#[test]
fn sparse_owners_and_multi_instance_files() {
    let meta = metadata();
    assert_eq!(CrateMeta::decode(&meta.encode().unwrap()).unwrap(), meta);
    let mut bad = meta.clone();
    bad.definitions.get_mut(&300).unwrap().parent = Some(12551);
    assert_eq!(bad.encode(), Err(Error::Corrupt("owner cycle")));
    let mut bad = meta.clone();
    bad.definitions.get_mut(&19).unwrap().body.as_mut().unwrap().skeleton = 11;
    assert_eq!(bad.encode(), Err(Error::Corrupt("body owner")));
    let mut bad = meta.clone();
    bad.files.insert(27, meta.files[&12].clone());
    assert_eq!(bad.encode(), Err(Error::DuplicateKey));
}

#[test]
fn every_pool_identity_rebinds_by_structure_and_first_slot() {
    let mut pool = SymArena::new();
    let symbols = every_kind(&mut pool);
    let mut meta = metadata();
    for (index, &symbol) in symbols.iter().enumerate() {
        let function = Function::from_pool(&pool.expanded(symbol)).unwrap();
        meta.slots.insert(index as u32, Slot { function, forward: None });
    }
    let mut alias = meta.slots[&0].clone();
    alias.forward = Some(0);
    meta.slots.insert(2000, alias);
    let decoded = CrateMeta::decode(&meta.encode().unwrap()).unwrap();
    assert_eq!(decoded, meta);
    assert_eq!(first_slots(&decoded.slots).unwrap()[&decoded.slots[&2000].function], 0);
    let mut restored = SymArena::new();
    for (index, &symbol) in symbols.iter().enumerate().rev() {
        let rebound = decoded.slots[&(index as u32)].function.bind(&mut restored).unwrap();
        assert_eq!(restored.expanded(rebound), pool.expanded(symbol));
    }
    meta.slots.get_mut(&2000).unwrap().forward = Some(1);
    assert_eq!(meta.encode(), Err(Error::Corrupt("slot forwarding")));
    assert!(Function::from_pool(&[0; 64]).is_err());
}

#[test]
fn detached_parents_and_same_ordinal_different_capture_or_frame() {
    let mut pool = SymArena::new();
    let owner = pool.intern(hash(1), Node::Detached { def: pool_def("C"), args: vec![], parent: None }).unwrap();
    let place = OwnerPlace::Ordinal { ordinal: 1137, fingerprint: 12551 };
    let mut meta = metadata();
    for (index, (capture, frame)) in [("i8", 1), ("u8", 1), ("u8", 2)].into_iter().enumerate() {
        let node = Node::Coroutine(Box::new(CoroutineNode { owner, place: place.clone(), captures: vec![pool_ty(capture)], frame: CoroFrame { size: 24, align: 8, shape: hash(frame), ty: hash(3) } }));
        let key = pool.intern(hash(1), node).unwrap();
        let function = Function::from_pool(&pool.expanded(key)).unwrap();
        meta.slots.insert(index as u32, Slot { function, forward: None });
    }
    let meta = CrateMeta::decode(&meta.encode().unwrap()).unwrap();
    assert_eq!(first_slots(&meta.slots).unwrap().len(), 3);
    let mut fresh = SymArena::new();
    let coro = meta.slots[&0].function.bind(&mut fresh).unwrap();
    let Node::Coroutine(c) = fresh.node(coro) else { panic!() };
    assert!(matches!(fresh.node(c.owner), Node::Detached { .. }));
}

#[test]
fn recipe_keeps_dependency_order() {
    let mut recipe = recipe(3);
    assert_eq!(recipe.validate(), Ok(()));
    recipe.crates.swap(1, 2);
    assert!(recipe.validate().is_err());
    recipe.crates.swap(1, 2);
    recipe.crates[1].id = id(0);
    assert_eq!(recipe.validate(), Err(Error::DuplicateKey));
}

fn header(name: &str, receiver: Receiver, trait_impl: bool) -> ImplHeader {
    let tr = TraitRef { definition: def("lib::Trait"), arguments: vec![Term::Type { ty: ty("T") }] };
    let associated = AssociatedItem {
        definition: def(&format!("{name}::item")), trait_item: trait_impl.then(|| def("lib::Trait::item")),
        visibility: Visibility::Public, defaulted: false,
    };
    ImplHeader {
        definition: def(name), trait_ref: trait_impl.then(|| tr.clone()),
        polarity: Polarity::Positive, receiver, self_ty: ty("T"),
        parameters: vec![Parameter::Type, Parameter::Lifetime],
        predicates: vec![Predicate { binders: vec![Binder::Region { name: None }],
            clause: Clause::Trait { bound: tr, polarity: Polarity::Positive } }],
        items: vec![associated], visibility: Visibility::Restricted { module: def("lib") },
        coherence: Coherence { local: true, default_impl: false, specialization_parent: None, reservation: false },
    }
}

#[test]
fn candidate_merge_observes_global_order_view_blankets_and_polarity() {
    let mut store = Store::new();
    let blanket = header("generic", Receiver::Parameter { index: 0 }, true);
    let mut negative = header("negative", Receiver::Reference, true);
    negative.polarity = Polarity::Negative;
    negative.self_ty = ty("&T");
    let receivers = [
        Receiver::Primitive { prim: Prim::U32 }, Receiver::Reference, Receiver::Tuple,
        Receiver::Dyn { principal: def("lib::Trait") }, Receiver::Adt { def: def("lib::Data") },
        Receiver::Pointer, Receiver::Slice, Receiver::Array, Receiver::Str, Receiver::FnPtr,
        Receiver::Other, Receiver::Error,
    ];
    store.publish(recipe(3), |key| {
        let mut meta = empty(*key);
        if *key == id(0) {
            meta.impls.insert(72, negative.clone());
            meta.impls.insert(34, header("tuple", Receiver::Tuple, true));
        } else if *key == id(2) {
            meta.impls.insert(21, blanket.clone());
            for (i, receiver) in receivers.iter().enumerate() {
                meta.impls.insert(i as u64, header(&format!("inherent{i}"), receiver.clone(), false));
            }
        }
        Ok(meta)
    }).unwrap();
    let root = store.read();
    let key = blanket.key();
    let mut visits = 0;
    let hits = root.candidates(&key, |_| true, |row| { visits += 1; store.fetch(row) }).unwrap();
    assert_eq!(visits, 2);
    assert_eq!(hits, [(2, blanket), (0, header("tuple", Receiver::Tuple, true)), (0, negative)]);
    assert!(hits[0].1.is_blanket());
    assert!(!hits[1].1.is_blanket());
    assert_eq!(root.candidates(&key, |i| i == 0, |row| store.fetch(row)).unwrap(), hits[1..]);
    assert_eq!(root.candidates(&key, |_| true, |_| Err(Error::Storage)), Err(Error::Storage));
    for head in receivers {
        let key = ImplKey::Inherent { head };
        let found = root.candidates(&key, |_| true, |row| store.fetch(row)).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].1.key(), key);
        assert!(found[0].1.trait_ref.is_none());
    }
    let absent = ImplKey::Trait { definition: def("absent") };
    assert!(root.candidates(&absent, |_| true, |_| unreachable!()).unwrap().is_empty());
}

#[test]
fn cross_crate_provenance_keeps_const_arguments_and_reverse_only_uses() {
    let mut arena = SymArena::new();
    let symbols = every_kind(&mut arena);
    let generic = Function::from_pool(&arena.expanded(symbols[0])).unwrap();
    let mut meta = metadata();
    let args = vec![Term::Type { ty: ty("i32") }, Term::Const { ty: Some(ty("usize")), value: ty("3") }];
    let selection = TraitRef { definition: def("foreign::Bound"), arguments: args.clone() };
    let projection = Normalization {
        form: AliasForm::Projection, rigid: true, item: def("foreign::Bound::Item"), arguments: args, result: Term::Type { ty: ty("u32") },
    };
    meta.provenance.insert(generic.clone(), GenericProvenance {
        layout: TargetLayout { target: hash(2), data_layout: hash(17), pointer_bits: 64, little_endian: true,
            types: vec![(ty("foreign::Record"), (32, 8))] },
        selections: vec![(selection, def("foreign::impl"))], normalizations: vec![projection],
    });
    let changed = def("foreign::helper");
    for via in [DependencyKind::Inline, DependencyKind::Summary, DependencyKind::Direct] {
        meta.dependents.entry(changed.clone()).or_default().insert(Dependent { instance: generic.clone(), via });
    }
    let decoded = CrateMeta::decode(&meta.encode().unwrap()).unwrap();
    assert_eq!(decoded, meta);
    assert!(decoded.slots.is_empty());
    assert_eq!(decoded.dependents[&changed].len(), 3);
    let mut fresh = SymArena::new();
    let symbol = decoded.dependents[&changed].first().unwrap().instance.bind(&mut fresh).unwrap();
    assert_eq!(fresh.expanded(symbol), arena.expanded(symbols[0]));
}

struct Store {
    objects: BTreeMap<Digest32, Vec<u8>>,
    fence: SourceFence,
    root: Vec<u8>,
    selected: Option<RootId>,
    fail_stage: bool,
    tear_at: Option<usize>,
    frozen: bool,
}

impl Store {
    fn new() -> Self {
        Self {
            objects: BTreeMap::new(), fence: SourceFence { sequence: 8, seal: seal().source_seal },
            root: vec![], selected: None, fail_stage: false, tear_at: None, frozen: false,
        }
    }

    fn publish(&mut self, recipe: AppRecipe, meta: impl FnMut(&CrateIdentity) -> Result<CrateMeta, Error>)
        -> Result<RootId, Error>
    {
        CodeDbRoot::publish(self, self.selected, self.fence, seal(), recipe, meta)
    }

    fn read(&self) -> CodeDbRoot {
        CodeDbRoot::decode(&self.root, &seal(), self.fence).unwrap()
    }

    fn fetch(&self, segment: Segment) -> Result<&[u8], Error> {
        self.objects.get(&segment.digest).map(Vec::as_slice).ok_or(Error::Storage)
    }
}

impl Publisher for Store {
    fn selected(&self) -> Result<Option<RootId>, Error> { Ok(self.selected) }

    fn stage(&mut self, segment: Segment, bytes: &[u8]) -> Result<(), Error> {
        if self.frozen { return Err(Error::Indeterminate); }
        if self.fail_stage { return Err(Error::Storage); }
        assert_eq!(segment.digest, Digest32(sha256(bytes)));
        assert_eq!(segment.len, bytes.len() as u64);
        let object = self.objects.entry(segment.digest).or_insert_with(|| bytes.to_vec());
        assert_eq!(object, bytes);
        Ok(())
    }

    fn select(&mut self, previous: Option<RootId>, fence: SourceFence, bytes: &[u8]) -> Result<(), Error> {
        if self.selected != previous || self.fence != fence { return Err(Error::Stale); }
        let candidate = CodeDbRoot::decode(bytes, &seal(), fence)?;
        for &segment in &candidate.directory { self.fetch(segment)?; }
        if let Some(n) = self.tear_at {
            assert!(CodeDbRoot::decode(&bytes[..n], &seal(), fence).is_err());
            self.frozen = true;
            return Err(Error::Indeterminate);
        }
        self.selected = Some(RootId { generation: candidate.generation, digest: Digest32(sha256(bytes)) });
        self.root = bytes.to_vec();
        Ok(())
    }
}

fn certified() -> AppRecipe {
    let mut recipe = recipe(2);
    let krate = &mut recipe.crates[1];
    krate.cfg = BTreeSet::from(["test".into(), "feature=fast".into()]);
    krate.deps.push(("util".into(), "pkg0".into()));
    krate.image_dep_names = krate.deps.clone();
    krate.script = ScriptDelta {
        cfgs: vec!["feature=fast".into()],
        env: vec![("MODE".into(), Some("a".into())), ("REMOVED".into(), None)],
        out_dir: BTreeMap::from([("generated.rs".into(), hash(7))]),
        link_libs: vec![("native".into(), (true, false))], link_search: vec!["build/lib".into()],
    };
    krate.probes.insert(Input { kind: InputKind::Module, name: "missing.rs".into() }, None);
    krate.probes.insert(Input { kind: InputKind::BuildScript, name: "build.rs".into() }, Some(hash(8)));
    for (kind, name, content) in [
        (InputKind::IncludeBytes, "asset", Some(hash(9))),
        (InputKind::ConfigEnvironment, "OPTIONAL", None),
        (InputKind::LateSource, "skipped.rs", Some(hash(6))),
    ] {
        let input = Input { kind, name: name.into() };
        krate.late.insert(LateInput { input, in_hole: true, in_items: false },
            LateProof { content, ledger_hash: u128::MAX, include_sites: BTreeSet::from([(12, 42)]) });
    }
    recipe.provided_host = Some(ProvidedHost {
        key: hash(8), entries: vec![HostEntry { name: "host".into(), status: HostStatus::Matched, detail: "ok".into() }],
    });
    recipe
}

#[test]
fn certified_recipe_roundtrip_and_input_revalidation() {
    let mut store = Store::new();
    let recipe = certified();
    let selected = store.publish(recipe.clone(), |id| Ok(empty(*id))).unwrap();
    let root = store.read();
    assert_eq!(root.recipe, recipe);
    assert_eq!(root.encode().unwrap(), store.root);
    assert_eq!(selected, store.selected.unwrap());
    let krate = |key: &CrateIdentity| recipe.crates.iter().find(|c| c.id == *key).unwrap();
    let probe = |id: &CrateIdentity, input: &Input| {
        let c = krate(id);
        if input.kind == InputKind::OutDir { Ok(c.script.out_dir.get(&input.name).copied()) }
        else { Ok(c.probes[input]) }
    };
    let late = |id: &CrateIdentity, key: &LateInput| {
        let proof = &krate(id).late[key];
        Ok((proof.content, proof.ledger_hash))
    };
    assert_eq!(root.recipe.verify_inputs(probe, late), Ok(()));
    for changed in ["missing.rs", "build.rs", "pkg0/lib.rs", "generated.rs"] {
        assert_eq!(root.recipe.verify_inputs(|id, input| {
            if input.name == changed { Ok(Some(hash(99))) } else { probe(id, input) }
        }, late), Err(Error::Stale));
    }
    for changed in ["OPTIONAL", "skipped.rs", "asset"] {
        assert_eq!(root.recipe.verify_inputs(probe, |id, key| {
            if key.input.name == changed { Ok((Some(hash(77)), u128::MAX)) } else { late(id, key) }
        }), Err(Error::Stale));
    }
    assert_eq!(root.recipe.verify_inputs(probe, |id, key| Ok((late(id, key)?.0, 0))), Err(Error::Stale));
    assert_eq!(root.recipe.verify_inputs(|_, _| Err(Error::Storage), late), Err(Error::Storage));
}

#[test]
fn root_is_one_last_write_against_the_previous_root_and_source_fence() {
    let mut store = Store::new();
    let old = store.publish(recipe(1), |_| Ok(metadata())).unwrap();
    let pinned = store.read();
    let saved = store.root.clone();
    store.fail_stage = true;
    assert_eq!(store.publish(recipe(1), |id| Ok(empty(*id))), Err(Error::Storage));
    store.fail_stage = false;
    let fence = store.fence;
    assert_eq!(CodeDbRoot::publish(&mut store, None, fence, seal(), recipe(1), |id| Ok(empty(*id))), Err(Error::Stale));
    let moved = SourceFence { sequence: 9, ..fence };
    assert_eq!(CodeDbRoot::publish(&mut store, Some(old), moved, seal(), recipe(1), |id| Ok(empty(*id))), Err(Error::Stale));
    assert_eq!(store.root, saved);
    assert_eq!(store.selected, Some(old));
    let next = store.publish(recipe(1), |id| Ok(empty(*id))).unwrap();
    assert_eq!(next.generation, old.generation + 1);
    assert_ne!(next.digest, old.digest);
    assert_eq!(store.read().load_crate(0, |row| store.fetch(row)).unwrap(), empty(id(0)));
    assert_eq!(pinned.load_crate(0, |row| store.fetch(row)).unwrap(), metadata());
    let before = store.root.clone();
    store.tear_at = Some(before.len() / 2);
    assert_eq!(store.publish(recipe(1), |_| Ok(metadata())), Err(Error::Indeterminate));
    assert_eq!(store.root, before);
    assert_eq!(store.publish(recipe(1), |_| Ok(metadata())), Err(Error::Indeterminate));
}

#[test]
fn sealed_pool_identity_and_generation_must_match() {
    let mut store = Store::new();
    store.publish(recipe(1), |id| Ok(empty(*id))).unwrap();
    let fence = store.fence;
    let s = seal();
    for other in [
        AppSeal { key: AppKey { profile_digest: hash(44), ..s.key }, ..s },
        AppSeal { key: AppKey { app_id_digest: hash(44), ..s.key }, ..s },
        AppSeal { key: AppKey { target_triple_digest: hash(44), ..s.key }, ..s },
        AppSeal { source_seal: hash(44), ..s }, AppSeal { std_digest: hash(44), ..s },
        AppSeal { abi: hash(44), ..s }, AppSeal { codegen_id: hash(44), ..s },
        AppSeal { host_provided_abi: hash(44), ..s }, AppSeal { feature_flags: 44, ..s },
        AppSeal { profile_flags: 44, ..s }, AppSeal { build_env_digest: hash(44), ..s },
    ] {
        assert_eq!(CodeDbRoot::decode(&store.root, &other, fence), Err(Error::Incompatible));
    }
    assert_eq!(CodeDbRoot::decode(&store.root, &s, SourceFence { sequence: 10, ..fence }), Err(Error::Incompatible));
    let max = RootId { generation: u64::MAX, digest: hash(8) };
    assert_eq!(CodeDbRoot::publish(&mut store, Some(max), fence, s, recipe(1), |_| unreachable!()), Err(Error::Overflow));
    assert_eq!(store.publish(recipe(1), |_| Ok(empty(id(3)))), Err(Error::Incompatible));
}

fn expansions() -> MacroReplay {
    let calls = [
        (MacroKind::Rules, Producer::Declarative), (MacroKind::Rules, Producer::Declarative),
        (MacroKind::Attribute, Producer::Hosted), (MacroKind::Derive, Producer::Native),
        (MacroKind::ProcMacro, Producer::Hosted), (MacroKind::Include, Producer::Builtin),
        (MacroKind::IncludeStr, Producer::Builtin), (MacroKind::IncludeBytes, Producer::Builtin),
        (MacroKind::Cfg, Producer::Builtin), (MacroKind::CfgAttr, Producer::Builtin),
        (MacroKind::Path, Producer::Builtin), (MacroKind::Builtin, Producer::Builtin),
    ];
    let expansions = calls.into_iter().enumerate().map(|(i, (kind, producer))| {
        let origin = if i == 0 {
            Origin::Source { krate: id(1), file: 314, start: 5, end: 15, revision: hash(3) }
        } else {
            Origin::Expansion { output: hash(i as u8), ordinal: i as u32 }
        };
        Expansion {
            kind, producer, name: format!("expand{i}"), producer_fingerprint: hash(18),
            definition: Some(def("macros::entry")), defining_crate: id(0), edition: 2021,
            hygiene: vec![HygieneMark { expansion: hash(20), transparency: Transparency::SemiTransparent,
                dollar_crate: id(0) }],
            textual_scope: def("caller::nested"), position: i as u32,
            origins: vec![origin, Origin::OutDir { path: "generated.rs".into(), content: hash(7) },
                Origin::External { input: Input { kind: InputKind::ProcMacro, name: "spec".into() }, content: None }],
            input_fingerprint: hash(21), env: BTreeMap::from([("MISSING".into(), None), ("MODE".into(), Some(hash(8)))]),
            cfg: BTreeMap::from([("test".into(), false)]), output: hash(i as u8 + 1),
            generated_items: vec![def("generated::Item")], generated_macros: vec![def("generated::helper")],
        }
    }).collect();
    MacroReplay::Chain { expansions }
}

#[test]
fn nested_replay_recollects_the_owning_scope_on_any_unverified_step() {
    let mut meta = metadata();
    let owner = def("caller::nested");
    let other = def("untracked");
    meta.expansions.insert(owner.clone(), expansions());
    meta.expansions.insert(other.clone(), MacroReplay::Unverifiable { reason: ReplayFailure::UntrackedProducer });
    let decoded = CrateMeta::decode(&meta.encode().unwrap()).unwrap();
    assert_eq!(decoded, meta);
    assert!(decoded.expansions[&owner].can_replay(|e| e.hygiene[0].dollar_crate == id(0)));
    for changed in 0..12 {
        assert!(!decoded.expansions[&owner].can_replay(|e| e.position != changed));
    }
    assert!(!decoded.expansions[&other].can_replay(|_| unreachable!()));
    let mut incomplete = expansions();
    let MacroReplay::Chain { expansions } = &mut incomplete else { unreachable!() };
    expansions[4].producer_fingerprint = Digest32::ZERO;
    assert!(!incomplete.can_replay(|_| true));
}

#[test]
fn insertion_order_changes_neither_bytes_nor_addresses() {
    fn build(order: &[u32]) -> Store {
        let mut recipe = certified();
        let mut meta = metadata();
        for &i in order {
            let name = format!("feature{i}");
            let key = Input { name: name.clone(), kind: InputKind::Environment };
            recipe.crates[0].cfg.insert(name.clone());
            recipe.crates[0].probes.insert(key, Some(hash(i as u8 + 1)));
            meta.impls.insert(i.into(), header(&name, Receiver::Tuple, true));
            meta.files.insert(500 + i, FileInstance {
                path: name.clone(), source: hash(12), module: def("one"), occurrence: i,
            });
            meta.expansions.insert(def(&name), MacroReplay::Unverifiable { reason: ReplayFailure::MissingInput });
        }
        let mut store = Store::new();
        store.publish(recipe, |key| Ok(if *key == meta.id { meta.clone() } else { empty(*key) })).unwrap();
        store
    }
    let baseline = build(&[0, 1, 2, 3, 4, 5]);
    for order in [[5, 4, 3, 2, 1, 0], [3, 0, 4, 1, 5, 2]] {
        let reordered = build(&order);
        assert_eq!(baseline.root, reordered.root);
        assert_eq!(baseline.selected, reordered.selected);
        assert_eq!(baseline.objects, reordered.objects);
        assert_eq!(baseline.read().directory, reordered.read().directory);
    }
}

#[test]
fn source_size_does_not_enter_metadata_and_one_lookup_fetches_one_segment() {
    let marker = b"fn unique_source_marker() { let x = 1 + 2; }";
    let mut meta = metadata();
    let original = meta.encode().unwrap();
    for size in [1, 10_000] {
        let source = marker.repeat(size);
        for file in meta.files.values_mut() { file.source = Digest32(sha256(&source)); }
        let bytes = meta.encode().unwrap();
        assert_eq!(bytes.len(), original.len());
        assert!(!bytes.windows(marker.len()).any(|part| part == marker));
    }
    let mut store = Store::new();
    store.publish(recipe(200), |key| Ok(empty(*key))).unwrap();
    let root = store.read();
    assert_eq!(root.directory.len(), 200);
    let mut reads = Vec::new();
    let result = root.load_crate(157, |row| {
        reads.push(row);
        store.fetch(row)
    }).unwrap();
    assert_eq!(result.id, id(157));
    assert_eq!(reads, [root.directory[157]]);
    assert_eq!(root.load_crate(200, |_| unreachable!()), Err(Error::Corrupt("crate ordinal")));
    assert_eq!(root.load_crate(157, |_| store.fetch(root.directory[156])), Err(Error::BadChecksum));
    let bytes = store.fetch(root.directory[157]).unwrap();
    assert_eq!(root.load_crate(157, |_| Ok(&bytes[..bytes.len() - 1])), Err(Error::Truncated));
}

fn check_frame<T: std::fmt::Debug>(bytes: &[u8], decode: impl Fn(&[u8]) -> Result<T, Error>) {
    assert!(decode(bytes).is_ok());
    for end in 0..bytes.len() {
        assert_eq!(decode(&bytes[..end]).unwrap_err(), Error::Truncated, "boundary {end}");
    }
    let mut damaged = bytes.to_vec();
    for offset in 0..bytes.len() {
        for bit in 0..8 {
            damaged[offset] ^= 1 << bit;
            assert!(decode(&damaged).is_err(), "accepted bit {bit} at {offset}");
            damaged[offset] ^= 1 << bit;
        }
    }
    damaged[0] ^= 1;
    assert_eq!(decode(&damaged).unwrap_err(), Error::BadMagic);
    damaged[0] ^= 1;
    damaged[8..12].copy_from_slice(&7u32.to_le_bytes());
    assert_eq!(decode(&damaged).unwrap_err(), Error::UnknownVersion(7));
    damaged.copy_from_slice(bytes);
    damaged[12..20].copy_from_slice(&u64::MAX.to_le_bytes());
    assert_eq!(decode(&damaged).unwrap_err(), Error::Overflow);
    damaged.copy_from_slice(bytes);
    damaged[codec::HEADER] ^= 1;
    assert_eq!(decode(&damaged).unwrap_err(), Error::BadChecksum);
    damaged.copy_from_slice(bytes);
    damaged.push(0);
    assert_eq!(decode(&damaged).unwrap_err(), Error::Corrupt("trailing bytes"));
}

#[test]
fn every_bit_and_truncation_of_root_directory_and_segment_is_detected() {
    let mut store = Store::new();
    store.publish(recipe(1), |_| Ok(metadata())).unwrap();
    check_frame(&store.root, |b| CodeDbRoot::decode(b, &seal(), store.fence));
    check_frame(store.fetch(store.read().directory[0]).unwrap(), CrateMeta::decode);
}

fn resign(bytes: &mut [u8]) {
    let (body, checksum) = bytes.split_at_mut(bytes.len() - Digest32::LEN);
    checksum.copy_from_slice(&sha256(body));
}

#[test]
fn malformed_fields_are_rejected_even_with_a_recomputed_checksum() {
    use codec::Wire;
    let mut store = Store::new();
    store.publish(recipe(1), |_| Ok(metadata())).unwrap();
    let mut root = store.root.clone();
    let directory = codec::HEADER + 2 * <u64 as Wire>::MIN + AppSeal::LEN;
    root[directory..directory + 8].copy_from_slice(&u64::MAX.to_le_bytes());
    resign(&mut root);
    assert_eq!(CodeDbRoot::decode(&root, &seal(), store.fence), Err(Error::Overflow));
    let mut root = store.read();
    root.directory[0].len = u64::MAX;
    let invalid = codec::encode(schema::ROOT_MAGIC, &root).unwrap();
    assert_eq!(CodeDbRoot::decode(&invalid, &seal(), store.fence), Err(Error::Overflow));

    let mut meta = metadata();
    let original = codec::payload(&meta).unwrap();
    let atoms = original.len() - 8 - u64::from_le_bytes(*original.last_chunk().unwrap()) as usize;
    let decode = |raw: &[u8]| CrateMeta::decode(&codec::frame(schema::CRATE_MAGIC, raw));
    let count = CrateIdentity::MIN;
    for (offset, value, error) in [
        (count, u64::MAX, Error::Overflow),
        (count, 1_000_000_000, Error::Truncated),
        (atoms, u64::MAX, Error::Overflow),
    ] {
        let mut bytes = original.clone();
        bytes[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
        assert_eq!(decode(&bytes), Err(error));
    }
    let mut first = Vec::new();
    meta.files[&12].write(&mut first, &mut codec::Pack::framed()).unwrap();
    let next = count + 8 + 4 + first.len();
    for (key, error) in [(12u32, Error::DuplicateKey), (3, Error::Corrupt("key order"))] {
        let mut bytes = original.clone();
        bytes[next..next + 4].copy_from_slice(&key.to_le_bytes());
        assert_eq!(decode(&bytes), Err(error));
    }
    let mut bytes = original;
    bytes[atoms + 8] = 0xff;
    assert_eq!(decode(&bytes), Err(Error::Corrupt("UTF-8")));
    meta.definitions.get_mut(&11).unwrap().parent = Some(999);
    let bytes = codec::encode(schema::CRATE_MAGIC, &meta).unwrap();
    assert_eq!(CrateMeta::decode(&bytes), Err(Error::Corrupt("missing owner")));
}

#[test]
fn path_fields_and_term_operands_share_the_segment_dictionary() {
    use crate::cache::pool_symbols::DefBytes;
    use std::sync::Arc;

    let mut meta = metadata();
    let header = b"impl Trait<42> for Item {";
    let file = meta.files[&12].path.clone();
    let path = |twin: u32| {
        let mut bytes = vec![];
        for (tag, value) in [(0, &b"relax-def-path-v1"[..]), (1, &id(0).logical.0),
            (5, header), (6, &twin.to_le_bytes()), (7, file.as_bytes())] {
            bytes.push(tag);
            codec::put_bytes(value, &mut bytes).unwrap();
        }
        DefPath::new(PathData::from_pool(DefBytes(bytes.into())).unwrap())
    };
    meta.definitions.get_mut(&300).unwrap().path = path(1);
    meta.definitions.get_mut(&19).unwrap().path = path(2);
    let term = || TermBytes::new(TermData { code: vec![8], paths: vec![path(1)] });
    meta.definitions.get_mut(&300).unwrap().ty = Some(term());
    meta.definitions.get_mut(&19).unwrap().ty = Some(term());
    let raw = codec::payload(&meta).unwrap();
    for field in [file.as_bytes(), header] {
        assert_eq!(raw.windows(field.len()).filter(|w| *w == field).count(), 1);
    }
    let encoded = meta.encode().unwrap();
    let decoded = CrateMeta::decode(&encoded).unwrap();
    assert_eq!(decoded, meta);
    assert_eq!(decoded.encode().unwrap(), encoded);
    let (a, b) = (&decoded.definitions[&300], &decoded.definitions[&19]);
    assert_ne!(a.path, b.path);
    assert_eq!(a.path.0, path(1).0);
    let lookup = std::collections::HashMap::from([(a.path.clone(), 300), (b.path.clone(), 19)]);
    assert_eq!(lookup[&path(2)], 19);
    assert!(Arc::ptr_eq(a.ty.as_ref().unwrap(), b.ty.as_ref().unwrap()));
    assert!(Arc::ptr_eq(&a.path, &b.ty.as_ref().unwrap().paths[0]));
}

#[test]
fn malformed_dictionary_references_and_compressed_frames_are_rejected() {
    use codec::Wire;
    use relax_pool_wire::WireReader;
    for (input, expected) in [
        (&[1][..], Error::Corrupt("dictionary index")),
        (&[128], Error::Truncated),
        (&[128, 0], Error::Corrupt("noncanonical index")),
        (&[255, 255, 255, 255, 16], Error::Overflow),
    ] {
        assert_eq!(DefPath::get(&mut WireReader::new(input)), Err(expected));
        assert_eq!(TermBytes::get(&mut WireReader::new(input)), Err(expected));
        assert_eq!(String::read(&mut WireReader::new(input), &mut codec::Unpack::new(&[]).unwrap()), Err(expected));
    }
    let mut atoms = Vec::new();
    for _ in 0..2 { codec::put_bytes(b"same", &mut atoms).unwrap(); }
    assert!(matches!(codec::Unpack::new(&atoms), Err(Error::DuplicateKey)));
    let mut path = vec![0];
    codec::put_bytes(&[0, 0, 0, 0, 0], &mut path).unwrap();
    assert_eq!(DefPath::read(&mut WireReader::new(&path), &mut codec::Unpack::new(&[]).unwrap()),
        Err(Error::Corrupt("path index")));
    let mut meta = metadata();
    meta.crate_name = "compress".repeat(1024);
    let mut frame = meta.encode().unwrap();
    assert_eq!(frame[codec::HEADER], 1);
    assert_eq!(CrateMeta::decode(&frame).unwrap(), meta);
    frame[codec::HEADER + 1..codec::HEADER + 5].copy_from_slice(&(u32::MAX - 1).to_le_bytes());
    resign(&mut frame);
    assert_eq!(CrateMeta::decode(&frame), Err(Error::Corrupt("LZ4 segment")));
    frame[codec::HEADER] = 2;
    resign(&mut frame);
    assert_eq!(CrateMeta::decode(&frame), Err(Error::Corrupt("segment encoding")));
}

#[test]
fn unknown_tags_and_noncanonical_containers_fail_closed() {
    use codec::Wire;
    use relax_pool_wire::WireReader;
    assert_eq!(bool::get(&mut WireReader::new(&[2])), Err(Error::Corrupt("boolean")));
    assert_eq!(Option::<u32>::get(&mut WireReader::new(&[3])), Err(Error::Corrupt("boolean")));
    assert_eq!(MacroKind::get(&mut WireReader::new(&[255])), Err(Error::Corrupt("MacroKind")));
    assert_eq!(Prim::get(&mut WireReader::new(&[77])), Err(Error::Corrupt("Prim")));
    for (values, error) in [
        (vec![2u32, 2], Error::DuplicateKey), (vec![2, 1], Error::Corrupt("key order")),
    ] {
        let mut raw = vec![];
        values.put(&mut raw).unwrap();
        assert_eq!(<BTreeSet<u32> as Wire>::get(&mut WireReader::new(&raw)), Err(error));
    }
}

#[test]
fn interleaved_ids_route_to_one_owner_and_overlaps_refuse_publication() {
    fn second() -> CrateMeta {
        let mut meta = empty(id(1));
        meta.files.insert(13, FileInstance {
            path: "other.rs".into(), source: hash(4), module: def("other"), occurrence: 0,
        });
        meta.modules.insert(10, Module {
            definition: 12, normal: 10, lexical_parent: None, parent_mod: None,
            bindings: vec![], globs: vec![], anon_traits: vec![],
        });
        for number in [12, 13, 14, 18, 301] {
            let path = format!("other{number}");
            let kind = if number == 12 { DefKind::Mod } else { DefKind::Fn };
            meta.definitions.insert(number, Definition {
                path: def(&path), name: path, kind, file: 13, scope: 10, sub: 0, visibility: Visibility::Public,
                parent: (number != 12).then_some(12), body: None, ty: None, signature: None,
            });
        }
        meta
    }
    let mut store = Store::new();
    store.publish(recipe(2), |key| Ok(if *key == id(0) { metadata() } else { second() })).unwrap();
    let root = store.read();
    assert_eq!(root.definitions.runs[&12], (14, 1));
    for (number, expected) in [(11, 0), (12, 1), (14, 1), (18, 1), (19, 0), (300, 0), (301, 1), (12551, 0)] {
        let ordinal = root.definitions.owner(number).unwrap();
        assert_eq!(ordinal, expected);
        let meta = root.load_crate(ordinal, |row| store.fetch(row)).unwrap();
        assert!(meta.definitions.contains_key(&number));
    }
    for gap in [0, 15, 299, u32::MAX] { assert_eq!(root.definitions.owner(gap), None); }
    assert_eq!(root.files.owner(314), Some(0));
    assert_eq!(root.modules.owner(10), Some(1));
    let before = store.selected;
    let err = store.publish(recipe(2), |key| {
        if *key == id(0) { return Ok(metadata()); }
        let mut meta = second();
        let overlapping = meta.definitions.remove(&301).unwrap();
        meta.definitions.insert(19, overlapping);
        Ok(meta)
    });
    assert_eq!(err, Err(Error::DuplicateKey));
    assert_eq!(before, store.selected);
}

#[path = "format_tests.rs"]
mod reader_tests;

mod writer_tests {
    use super::{codec::Wire, hash, id, seal};
    use crate::codedb::{terms::Encoder, *};
    use relax_front::cfg::CfgSet;
    use relax_front::codedb_front::{FileRevision, FrontCodeDbReader, ReadError};
    use relax_front::program::{DefId, DefKind, Program};
    use relax_pool_wire::{recipe::AppSeal, SourceFence};
    use relax_types::codedb_types::{self as types, CandidateQuery, ImplIndex, TypesCodeDbReader};
    use relax_types::consts::GenericArg;
    use relax_types::infer::InferCtxt;
    use relax_types::next_solver::{fulfill::ObligationCtxt, Goal, ParamEnvId, TraitRef};
    use relax_types::tcx::{FnSigT, Tcx, TyKey, TypingMode};
    use relax_types::types::{AliasTyKind, RegionArgsId, TyId, TyKind};
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex, RwLock, atomic::{AtomicUsize, Ordering::SeqCst}};

    const SHAPES: &str = r#"
        pub trait Tag { fn tag(&self) -> u32 { 0 } }
        pub trait Area { const SIDES: u32; type Unit; fn area(&self) -> Self::Unit; fn twice(&self) -> (Self::Unit, Self::Unit) { (self.area(), self.area()) } }
        pub trait Only<T = u8> { fn only(&self) -> T; }
        pub struct Square<const N: usize> { pub side: [u8; N], pub(crate) inner: u8 }
        pub enum Kind { Empty, Pair(u32, u32), Named { value: u32 } }
        pub type Grid = Square<4>;
        macro_rules! tagged { ($name:ident) => { pub struct $name(pub u32); impl crate::Tag for $name {} } }
        pub mod made { tagged!(First); tagged!(Second); #[derive(Clone)] pub struct Derived; }
        macro_rules! pair { ($a:ident, $b:ident) => { tagged!($a); tagged!($b); } }
        pub mod paired { pair!(Third, Fourth); }
        #[path = "shared.rs"] pub mod one;
        #[path = "shared.rs"] pub mod two;
        impl<const N: usize> Area for Square<N> { const SIDES: u32 = 4; type Unit = u64; fn area(&self) -> u64 { N as u64 } }
        impl<T: Tag> Area for T { const SIDES: u32 = 0; type Unit = u32; fn area(&self) -> u32 { self.tag() } }
        impl Square<3> { pub fn corner(&self) -> u8 { self.side[0] } fn hidden(&self) {} }
        impl Square<4> { pub fn corner(&self) -> u16 { 0 } }
        impl Tag for (u8, u8) {} impl Tag for &'static str {} impl Tag for dyn Only<u8> {}
        impl dyn Tag { pub fn named<'a>(&'a self, other: &'a str) -> &'a str { other } }
        pub(crate) fn scoped() {}
        pub unsafe extern "C" fn raw(p: *const u8, n: usize) -> i32 { 0 }
        pub fn pick<'a, T: Tag + ?Sized, const N: usize>(all: &'a [&'a T; N]) -> Option<&'a T> where T: 'a { None }
    "#;
    const NOTE: &str = "note text that only the included file holds";
    const SHARED: &str = "pub struct Same; impl super::Tag for Same { fn tag(&self) -> u32 { 9 } }";
    const USER: &str = r#"
        use shapes::{Area, Kind::*, Only, Tag};
        pub struct Local; pub struct Opaque(*const u8);
        impl Tag for Local {}
        impl Only for Local { fn only(&self) -> u8 { 1 } }
        unsafe impl Send for Opaque {}
        pub const NOTE: &str = include_str!("note.txt");
        pub const ABSENT: Option<&str> = option_env!("RELAX_CODEDB_TEST_INPUT");
        pub fn measure<T: Area<Unit = u32> + Clone>(t: &T) -> T::Unit { t.area() }
        pub fn later() -> impl Iterator<Item = u32> { 0..3 }
        pub fn grid(g: &shapes::Grid) -> [u8; { 2 + 2 }] { g.side }
    "#;

    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("relax-codedb-{name}-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn write(&self, name: &str, text: &str) -> String {
            std::fs::write(self.0.join(name), text).unwrap();
            self.0.join(name).to_str().unwrap().to_owned()
        }
    }

    impl Drop for Dir { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); } }

    fn fence() -> SourceFence { SourceFence { sequence: 8, seal: seal().source_seal } }
    fn sealed<S>(store: S) -> Arc<SealedStore<S>> { Arc::new(SealedStore::new(store, seal(), fence())) }
    fn directory(dir: &Path) -> Arc<SealedStore<DirectoryStore>> { sealed(DirectoryStore::new(dir, Arc::new(RwLock::new(fence())))) }
    fn memory() -> Arc<SealedStore<MemoryStore>> { sealed(MemoryStore::new(Arc::new(RwLock::new(fence())))) }

    fn no_files() -> FileLoader { Arc::new(|revision: FileRevision, _: &FileInstance| Err(ReadError::RevisionUnavailable(revision))) }

    fn open<S: CodeDbStore + 'static>(store: &Arc<S>, prog: &Program) -> CodeDbBridges {
        CodeDbBridges::open(store.clone(), prog, no_files(), Arc::default()).unwrap()
    }

    /// std, a library, an independent leaf closure and the library's user.
    fn load(dir: &Dir) -> (Program, Tcx) {
        dir.write("shared.rs", SHARED);
        dir.write("note.txt", NOTE);
        let shapes = dir.write("shapes.rs", SHAPES);
        let user = dir.write("user.rs", USER);
        let tiny = dir.write("tiny.rs", r#"
            pub fn add(a: u32) -> u32 { let _callback = move |i: u32| a ^ i; a + 1 }
            pub fn apply(a: u32) -> u32 { let callback = move |i: u32| a ^ i; callback(a + 1) }
        "#);
        let (mut p, _, dep) = crate::load_with_std(&Arc::new(crate::Session::default()), &shapes, "shapes", false).unwrap();
        let mut deps = p.crates[dep as usize].deps.clone();
        p.load_crate("tiny", &tiny, 2021, CfgSet::host(&p.session, &[]), deps.clone()).unwrap();
        deps.push((p.crates[dep as usize].name, dep));
        let cfg = CfgSet::host(&p.session, &[]);
        p.load_crate("user", &user, 2021, cfg, deps).unwrap();
        p.resolve_imports();
        assert!(p.errors.is_empty(), "{:?}", p.errors);
        let mut t = Tcx::new();
        t.collect(&p);
        assert!(t.errors.is_empty(), "{:?}", t.errors);
        (p, t)
    }

    fn make_recipe(p: &Program, t: &Tcx) -> AppRecipe {
        settle_declarations(p, t);
        AppRecipe::of_program(p, &GraphFacts { root: p.crates.len() as u32 - 1, ..GraphFacts::default() }).unwrap()
    }

    fn ids(p: &Program) -> impl Iterator<Item = DefId> + '_ {
        (0..p.defs.len() as u32).map(DefId).filter(|&d| !matches!(p.def(d).kind, DefKind::Prim(_)))
    }

    fn named(p: &Program, krate: &str, name: &str) -> DefId {
        ids(p).find(|&d| p.syms.str(p.crates[p.def(d).krate as usize].name) == krate && p.syms.str(p.def(d).name) == name).unwrap()
    }

    fn inherent(t: &Tcx) -> Vec<ImplIndex> { t.inherent.keys().map(|&k| ImplIndex::Inherent(k)).collect() }

    fn same_sig(t: &Tcx, a: &FnSigT, b: &FnSigT) -> bool {
        (a.params(&t.tys), a.ret, a.header, a.flags, a.bound_regions, a.n_generics, a.n_parent_generics)
            == (b.params(&t.tys), b.ret, b.header, b.flags, b.bound_regions, b.n_generics, b.n_parent_generics)
            && a.generic_indices() == b.generic_indices() && format!("{:?}", a.region_contract()) == format!("{:?}", b.region_contract())
            && a.target_features() == b.target_features()
    }

    fn holds(t: &Tcx, p: &Program, tr: TraitRef) -> bool {
        let infcx = InferCtxt::new(t, TypingMode::PostAnalysis, Default::default());
        infcx.evaluate_root_goal(p, Goal { param_env: ParamEnvId::EMPTY, predicate: tr.to_predicate() }, None).is_ok_and(|r| r.certainty.is_yes())
    }

    fn normalize(t: &Tcx, p: &Program, assoc: DefId, ty: TyId) -> TyId {
        let infcx = InferCtxt::new(t, TypingMode::PostAnalysis, Default::default());
        let alias = t.alias_ty_with_args(AliasTyKind::Projection { def_id: assoc }, &[GenericArg::Type(ty)]);
        ObligationCtxt::new(&infcx, p).deeply_normalize_ty(&ParamEnvId::EMPTY, alias).unwrap()
    }

    include!("demand_tests.rs");

    #[test]
    fn a_cold_generation_answers_as_the_program_it_was_written_from() {
        isolated_test!(a_cold_generation_answers_as_the_program_it_was_written_from);
        let dir = Dir::new("equal");
        let (mut p, mut t) = load(&dir);
        let store = directory(&dir.0.join("db"));
        let started = std::time::Instant::now();
        let recipe = make_recipe(&p, &t);
        let settled = started.elapsed();
        let commit = write_generation(&*store, &p, &t, recipe).unwrap();
        eprintln!("recipe {settled:?}, generation {:?}, root {} B, segments {:?}", started.elapsed() - settled, commit.root_len,
            commit.segments.iter().map(|s| s.len).collect::<Vec<_>>());

        let total = commit.root_len + commit.segments.iter().map(|s| s.len).sum::<u64>();
        assert!(total < 6 * 1024 * 1024, "fixture wrote {total} bytes");

        {
            let front = DemandFront::open(store.clone(), &p.session, Arc::default()).unwrap();
            jit_obs().reset();
            let cancel = AtomicBool::new(false);
            let roots = |name| PoolRoots { owner: Some(named(&p, "tiny", name)), ..Default::default() };
            let (mut prog, mut types, runtime) = front.prepare_pool(None, roots("add"), &cancel).unwrap();
            let obs = jit_obs().snapshot();
            eprintln!("{}", obs.format("codedb-tiny"));
            assert_eq!(obs.counters.files_parsed, 2);
            assert_eq!(obs.counters.expansions_replayed, 0);
            crate::lower::demand_instance(&prog, &types, named(&prog, "tiny", "add"), &[]).unwrap();
            // The same closure used as a callee also needs core's Fn traits.
            let more = runtime.selection(None, roots("apply"), &cancel).unwrap();
            runtime.extend(&mut prog, &mut types, more, &cancel).unwrap();
            crate::lower::demand_instance(&prog, &types, named(&prog, "tiny", "apply"), &[]).unwrap();
            jit_obs().reset();
            let projected = front.prepare(named(&p, "user", "grid"), None, &AtomicBool::new(false)).unwrap();
            let obs = jit_obs().snapshot();
            eprintln!("{}", obs.format("codedb-grid"));
            assert_eq!(obs.counters.files_parsed, projected.program.files.len() as u64);
            crate::typeck::check_demand_body(&projected.program, &projected.types, projected.def).unwrap();
        }

        // Nothing is read until a query needs it, and then only its own crate.
        let mut fresh = Program::new(&p.session);
        let mut types = Tcx::new();
        let db = open(&store, &fresh);
        db.attach(&mut fresh, &mut types);
        assert_eq!(db.reader().stats(), CodeDbStats { root_bytes_read: commit.root_len, ..CodeDbStats::default() });
        let user = p.crates.len() as u32 - 1;
        let measure = named(&p, "user", "measure");
        assert_eq!(fresh.definition(measure).unwrap().unwrap().krate, user);
        assert_eq!(db.reader().stats().segments_read, 1);
        assert_eq!(db.reader().stats().segment_bytes_read, commit.segments[user as usize].len);
        let only = named(&p, "shapes", "Only");
        let lone = open(&store, &fresh);
        let rows = lone.types.candidates(&types.tys, CandidateQuery { index: ImplIndex::Trait(only), view: None }).unwrap();
        assert_eq!(rows.iter().map(|r| r.krate).collect::<Vec<_>>(), [user]);
        assert_eq!(lone.reader().stats().segments_read, 1);

        // A Program without any of these crates gives every eager front answer.
        let name = |p: &Program, s| p.symbol(s).unwrap();
        for d in ids(&p) {
            let (a, b) = (p.definition(d).unwrap().unwrap(), fresh.definition(d).unwrap().unwrap());
            assert_eq!((a.id, a.kind, name(&p, a.name), a.parent, a.scope, a.krate, a.sub, a.is_pub),
                (b.id, b.kind, name(&fresh, b.name), b.parent, b.scope, b.krate, b.sub, b.is_pub));
            assert_eq!((a.file.instance, a.file.source_sha256), (b.file.instance, b.file.source_sha256));
        }
        for m in 0..p.mods.len() as u32 {
            let (a, b) = (p.module(m).unwrap().unwrap(), match fresh.module(m) {
                Err(ReadError::RecollectScope(d)) => { assert_eq!(d, p.mods[m as usize].def); assert!(!p.skipped_files.is_empty()); continue }
                row => row.unwrap().unwrap(),
            });
            let rows = |p: &Program, m: &relax_front::codedb_front::FrontModule| {
                let mut rows: Vec<_> = m.bindings.iter().map(|b| (name(p, b.name), b.namespace as u8, b.target, b.visibility, b.import_flags)).collect();
                rows.sort();
                rows
            };
            assert_eq!(rows(&p, &a), rows(&fresh, &b));
            assert_eq!((a.def, a.normal, a.lexical_parent, a.parent_mod, &a.globs, &a.anon_traits),
                (b.def, b.normal, b.lexical_parent, b.parent_mod, &b.globs, &b.anon_traits));
        }
        for k in 0..p.crates.len() as u32 {
            assert_eq!(p.crate_attributes(k).unwrap(), fresh.crate_attributes(k).unwrap());
            for view in 0..p.crates.len() as u32 { assert_eq!(p.crate_sees(view, k), fresh.try_crate_sees(view, k).unwrap()); }
        }
        let kind = named(&p, "shapes", "Kind");
        for variant in ["Empty", "Pair", "Named", "Missing"] {
            use relax_front::codedb_front::Namespace::{Type, Value};
            let id = db.front.bindings.intern(variant).unwrap();
            for (ns, is_type) in [(Type, true), (Value, false)] {
                let eager = p.syms.get(variant).and_then(|s| p.lookup_in_container(kind, s, is_type));
                assert_eq!(db.front.variant(kind, id, ns).unwrap(), eager, "{variant}");
            }
        }

        // The same Tcx interns both sides, so equal answers are equal IDs.
        let here = open(&store, &p);
        let mut unstated = BTreeSet::new();
        for d in ids(&p) {
            let callable = matches!(p.def(d).kind, DefKind::Fn | DefKind::AssocFn | DefKind::ForeignFn);
            if callable {
                match here.types.fn_sig(&t.tys, d) {
                    Err(types::ReadError::Unavailable) => { unstated.insert(d); }
                    sig => assert!(same_sig(&t, &sig.unwrap().unwrap(), t.fn_sig(&p, d).unwrap()), "{}", p.def_path(d)),
                }
            } else {
                match here.types.type_of(&t.tys, d) {
                    Err(types::ReadError::Unavailable) => { unstated.insert(d); }
                    Ok(Some(ty)) => assert_eq!(ty, t.type_of(&p, d).unwrap(), "{}", p.def_path(d)),
                    Ok(None) => assert!(!matches!(p.def(d).kind, DefKind::Const | DefKind::Static | DefKind::TypeAlias | DefKind::AssocConst | DefKind::AssocTy)),
                    Err(e) => panic!("{}: {e:?}", p.def_path(d)),
                }
            }
            if p.def(d).kind == DefKind::Trait {
                assert_eq!(&here.types.trait_header(d).unwrap().1, t.generic_indices_of(&p, d));
            }
        }
        let mut kinds = BTreeMap::<String, usize>::new();
        for &d in &unstated { *kinds.entry(format!("{:?}", p.def(d).kind)).or_default() += 1; }
        eprintln!("{} definitions, recollected {kinds:?}, files skipped {}", p.defs.len(), p.skipped_files.len());
        assert!(unstated.iter().all(|&d| matches!(p.def(d).kind, DefKind::OpaqueTy | DefKind::AssocTy | DefKind::ForeignStatic | DefKind::AnonConst)), "{kinds:?}");

        let mut queries: Vec<ImplIndex> = ids(&p).filter(|&d| p.def(d).kind == DefKind::Trait).map(ImplIndex::Trait).collect();
        queries.extend(inherent(&t));
        queries.push(ImplIndex::Inherent(TyKey::FnPtr));
        let queries: Vec<_> = queries.into_iter().flat_map(|index| [None, Some(user), Some(p.def(kind).krate), Some(0)].map(|view| CandidateQuery { index, view })).collect();
        let eager: Vec<_> = queries.iter().map(|&q| t.impl_candidates(&p, q).unwrap()).collect();
        assert!(eager.iter().any(|rows| rows.iter().any(|r| r.polarity == relax_types::next_solver::ClausePolarity::Negative)));
        let adt = |name| t.tys.intern(TyKind::Adt(named(&p, "user", name), t.tys.mk_list(&[]), RegionArgsId::EMPTY));
        let (local, opaque) = (adt("Local"), adt("Opaque"));
        let (area, tag, unit) = (named(&p, "shapes", "Area"), named(&p, "shapes", "Tag"), named(&p, "shapes", "Unit"));
        let lang = |name: &str| ids(&p).find(|&d| p.def(d).kind == DefKind::Trait && p.def_path(d).ends_with(name)).unwrap();
        let (send, sync) = (lang("marker::Send"), lang("marker::Sync"));
        let goals: Vec<_> = [(area, local), (tag, local), (tag, opaque), (send, opaque), (sync, opaque), (send, local)].into_iter()
            .map(|(td, ty)| TraitRef::new(&t.tys, td, &[GenericArg::Type(ty)])).collect();
        let proved: Vec<bool> = goals.iter().map(|&g| holds(&t, &p, g)).collect();
        assert_eq!(proved, [true, true, false, true, false, true]);
        assert_eq!(normalize(&t, &p, unit, local), t.tys.u32_);

        here.attach(&mut p, &mut t);
        for (&q, rows) in queries.iter().zip(&eager) { assert_eq!(t.impl_candidates(&p, q).unwrap(), *rows, "{q:?}"); }
        assert_eq!(goals.iter().map(|&g| holds(&t, &p, g)).collect::<Vec<_>>(), proved);
        assert_eq!(normalize(&t, &p, unit, local), t.tys.u32_);

        // No segment holds source text, and a generation is never its own input.
        for i in 0..p.crates.len() as u32 {
            let meta = db.reader().crate_meta(i).unwrap();
            assert!(meta.slots.is_empty() && meta.provenance.is_empty());
            for bytes in [codec::payload(&*meta).unwrap(), meta.encode().unwrap()] {
                for marker in [&b"self.side[0]"[..], NOTE.as_bytes()] { assert!(!bytes.windows(marker.len()).any(|w| w == marker)); }
            }
        }
        let cold = open(&store, &p);
        let started = std::time::Instant::now();
        let core = cold.reader().crate_meta(0).unwrap();
        eprintln!("core segment: {} definitions, {} impls, read and decoded in {:?}", core.definitions.len(), core.impls.len(), started.elapsed());
        let again = AppRecipe::clone(&db.reader().root().recipe);
        assert_eq!(write_generation(&*store, &p, &t, again), Err(Error::Incompatible));
    }

    #[test]
    fn identity_rows_keep_twin_files_scopes_and_macro_chains() {
        isolated_test!(identity_rows_keep_twin_files_scopes_and_macro_chains);
        let dir = Dir::new("rows");
        let (p, t) = load(&dir);
        let store = memory();
        write_generation(&*store, &p, &t, make_recipe(&p, &t)).unwrap();
        let db = open(&store, &p);
        let shapes = p.def(named(&p, "shapes", "Kind")).krate;
        let meta = db.reader().crate_meta(shapes).unwrap();
        let twins: Vec<_> = meta.files.values().filter(|f| f.path.ends_with("shared.rs")).collect();
        assert_eq!(twins.len(), 2);
        assert_eq!((&twins[0].path, twins[0].source), (&twins[1].path, twins[1].source));
        assert_ne!(twins[0].module, twins[1].module);
        let same: Vec<_> = meta.definitions.values().filter(|d| d.name == "Same" && d.kind == DefKind::Struct).collect();
        assert_eq!(same.len(), 2);
        assert_ne!(same[0].path, same[1].path);
        let row = |name: &str| meta.definitions.values().find(|d| d.name == name).unwrap();
        assert!(matches!(row("scoped").visibility, Visibility::Scoped { .. }));
        assert!(matches!(row("hidden").visibility, Visibility::Restricted { .. }));
        assert_eq!(row("raw").visibility, Visibility::Public);
        let blanket = meta.impls.values().filter(|h| h.is_blanket()).count();
        assert_eq!(blanket, 1);
        assert!(meta.impls.values().any(|h| h.trait_ref.is_none() && matches!(h.receiver, Receiver::Dyn { .. })));

        // Two calls in one scope, but a derive there keeps no replay record.
        let made = &row("made").path;
        assert_eq!(meta.expansions[made], MacroReplay::Unverifiable { reason: ReplayFailure::UntrackedProducer });
        let MacroReplay::Chain { expansions } = &meta.expansions[&row("paired").path] else { panic!("{:?}", meta.expansions[&row("paired").path]) };
        assert_eq!(expansions.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["pair", "tagged", "tagged"]);
        assert!(matches!(expansions[0].origins[..], [Origin::Source { .. }]));
        assert!(expansions[1..].iter().all(|e| matches!(e.origins[..], [Origin::Expansion { output, .. }] if output == expansions[0].output)));
        assert!(expansions[1..].iter().all(|e| e.hygiene.len() == 2 && e.hygiene[0] == expansions[0].hygiene[0]));
        let made: Vec<_> = expansions[1..].iter().flat_map(|e| &e.generated_items).collect();
        assert!(made.iter().any(|p| **p == row("Third").path) && made.iter().any(|p| **p == row("Fourth").path));
        let core = db.reader().crate_meta(0).unwrap();
        let chains: Vec<_> = core.expansions.values().chain(meta.expansions.values()).collect();
        let mut reasons = BTreeMap::<String, usize>::new();
        for r in &chains { *reasons.entry(match r { MacroReplay::Unverifiable { reason } => format!("{reason:?}"), _ => "Chain".into() }).or_default() += 1; }
        eprintln!("{} generated scopes: {reasons:?}", chains.len());
        assert!(reasons.get("Chain").is_some_and(|&n| n > 1));
        for chain in chains.into_iter().filter(|r| matches!(r, MacroReplay::Chain { .. })) {
            assert!(chain.can_replay(|e| e.hygiene.len() == 1 || matches!(e.origins[0], Origin::Expansion { .. })));
        }
    }

    /// Passes everything on until a chosen step, which it tears.
    struct Faulty {
        inner: Arc<SealedStore<DirectoryStore>>,
        stages: AtomicUsize,
        tear: Mutex<Option<PathBuf>>,
    }

    impl SegmentStore for Faulty {
        fn read_root(&self) -> Result<Arc<Vec<u8>>, Error> { self.inner.read_root() }
        fn read_segment(&self, segment: Segment) -> Result<Arc<Vec<u8>>, Error> { self.inner.read_segment(segment) }
    }

    impl CodeDbStore for Faulty {
        fn identity(&self) -> (AppSeal, SourceFence) { self.inner.identity() }
        fn selected(&self) -> Result<Option<RootId>, Error> { self.inner.selected() }
        fn stage(&self, segment: Segment, bytes: &[u8]) -> Result<(), Error> {
            if self.stages.fetch_sub(1, SeqCst) > 1 { return self.inner.stage(segment, bytes); }
            if let Some(dir) = self.tear.lock().unwrap().take() {
                let name = segment.digest.0.iter().map(|b| format!("{b:02x}")).collect::<String>();
                std::fs::write(dir.join(format!("{name}.meta")), &bytes[..bytes.len() / 2]).unwrap();
                return self.inner.stage(segment, bytes);
            }
            Err(Error::Storage)
        }
        fn select(&self, _: Option<RootId>, _: &[u8]) -> Result<(), Error> { Err(Error::Storage) }
    }

    fn plain(user: &str) -> (Program, Tcx) {
        let mut p = Program::new(&Arc::new(crate::Session::default()));
        let mut deps = Vec::new();
        for (name, text) in [("codedb_base", "pub trait Tr { type Out; } pub trait Bound {} pub struct S; impl S { pub fn a() -> u32 { 0 } }"), ("codedb_user", user)] {
            let path = format!("{name}/lib.rs");
            p.sources = Arc::new(p.sources.overlay(&path, text.as_bytes().into()));
            let k = p.load_crate(name, &path, 2021, CfgSet::host(&p.session, &[]), std::mem::take(&mut deps)).unwrap();
            deps.push((p.crates[k as usize].name, k));
        }
        p.resolve_imports();
        assert!(p.errors.is_empty(), "{:?}", p.errors);
        let mut t = Tcx::new();
        t.collect_declarations(&p);
        assert!(t.errors.is_empty(), "{:?}", t.errors);
        (p, t)
    }

    const PLAIN: &str = "use codedb_base::*; impl Bound for u32 {} impl<T: Bound> Tr for T { type Out = T; } impl Tr for bool { type Out = u8; } pub fn f(x: S) -> bool { true }";

    fn files(dir: &Path) -> BTreeMap<String, Vec<u8>> {
        std::fs::read_dir(dir).unwrap().map(|e| e.unwrap()).map(|e| (e.file_name().into_string().unwrap(), std::fs::read(e.path()).unwrap())).collect()
    }

    #[test]
    fn equal_programs_write_equal_bytes() {
        let dir = Dir::new("bytes");
        let mut written = Vec::new();
        for run in ["a", "b"] {
            let (p, t) = plain(PLAIN);
            let store = directory(&dir.0.join(run));
            let commit = write_generation(&*store, &p, &t, make_recipe(&p, &t)).unwrap();
            let first = files(&dir.0.join(run));
            // The same content again is a new root over the same segments.
            let next = write_generation(&*store, &p, &t, make_recipe(&p, &t)).unwrap();
            assert_eq!((next.root.generation, &next.segments), (commit.root.generation + 1, &commit.segments));
            assert_eq!(files(&dir.0.join(run)).len(), first.len());
            written.push((commit, first));
        }
        assert_eq!(written[0], written[1]);
        assert_eq!(written[0].0.segments.len(), 2);
    }

    #[test]
    fn segments_without_replay_proofs_are_refused() {
        let mut bytes = super::empty(id(0)).encode().unwrap();
        bytes[8..12].copy_from_slice(&2u32.to_le_bytes());
        super::resign(&mut bytes);
        assert_eq!(CrateMeta::decode(&bytes), Err(Error::UnknownVersion(2)));
    }

    #[test]
    fn a_torn_write_leaves_the_previous_generation_readable() {
        let dir = Dir::new("torn");
        let (p, t) = plain(PLAIN);
        let store = directory(&dir.0);
        let old = write_generation(&*store, &p, &t, make_recipe(&p, &t)).unwrap();
        let before = files(&dir.0);
        let (p, t) = plain("use codedb_base::*; impl Bound for bool {} pub fn g() -> u32 { 7 }");
        for (stages, tear, error) in [(1, false, Error::Storage), (2, false, Error::Storage), (2, true, Error::BadChecksum), (9, false, Error::Storage)] {
            let faulty = Faulty { inner: store.clone(), stages: AtomicUsize::new(stages), tear: Mutex::new(tear.then(|| dir.0.clone())) };
            assert_eq!(write_generation(&faulty, &p, &t, make_recipe(&p, &t)), Err(error));
            assert_eq!(store.selected().unwrap(), Some(old.root));
            let now = files(&dir.0);
            assert!(before.iter().all(|(name, bytes)| now.get(name) == Some(bytes)));
            let reader = open(&store, &p).reader().clone();
            assert_eq!(reader.id(), old.root);
            for k in 0..2 { assert!(reader.crate_meta(k).unwrap().definitions.len() > 3); }
            // Remove the torn object, as the next collection would.
            for name in now.keys().filter(|name| !before.contains_key(*name)) { std::fs::remove_file(dir.0.join(name)).unwrap(); }
        }
        let new = write_generation(&*store, &p, &t, make_recipe(&p, &t)).unwrap();
        assert_eq!(new.root.generation, old.root.generation + 1);
        assert_eq!(open(&store, &p).reader().id(), new.root);
        // The sealed build is part of the root: another one refuses to open it.
        let other = SealedStore::new(MemoryStore::new(Arc::new(RwLock::new(fence()))), AppSeal { codegen_id: hash(44), ..seal() }, fence());
        assert!(matches!(CodeDbReader::open_generation(store.clone(), &other.identity().0, fence(), Arc::default()), Err(Error::Incompatible)));
    }

    #[test]
    fn shared_definition_paths_follow_collection_order() {
        isolated_test!(shared_definition_paths_follow_collection_order);
        use crate::cache::{pool_identity::DefPathId, pool_runtime::crate_logical_ids};
        let mut p = Program::new(&Arc::new(crate::Session::default()));
        p.sources = Arc::new(p.sources.overlay("lib.rs", Arc::from(&b"#![no_std] pub fn run() {}"[..])));
        p.load_crate("paths", "lib.rs", 2021, CfgSet::host(&p.session, &[]), vec![]).unwrap();
        p.resolve_imports();
        let bound = named(&p, "paths", "run");
        let copy = *p.def(bound);
        // The module binding is unique. Three shadowed definitions have
        // the same source location and must each acquire a disambiguator.
        let [a, b, c] = [p.add_def(copy), p.add_def(copy), p.add_def(copy)];
        let anchors = crate::dirs::Anchors::current("");
        let logical = crate_logical_ids(&p, &anchors).unwrap();
        let paths = crate::codedb::writer::paths_of(&p, &logical, &anchors, vec![c, bound, a, b]).unwrap();
        let raw = |d| DefPathId::of(&p, logical[0], d, &anchors).unwrap();
        assert_eq!(paths[&bound].0.as_ref(), raw(bound).bytes());
        for (i, d) in [c, a, b].into_iter().enumerate() {
            let mut expected = raw(a).bytes().to_vec();
            expected.push(10);
            expected.extend_from_slice(&4u64.to_le_bytes());
            expected.extend_from_slice(&(i as u32).to_le_bytes());
            assert_eq!(paths[&d].0.as_ref(), expected.as_slice());
        }
    }

    #[test]
    fn parallel_recipe_probes_share_the_bound_snapshot() {
        isolated_test!(parallel_recipe_probes_share_the_bound_snapshot, cores = 2);
        let dir = Dir::new("probe-snapshot");
        let root = dir.write("lib.rs", "#![no_std] pub struct Item;");
        let mut p = Program::new(&Arc::new(crate::Session::default()));
        p.load_crate("inputs", &root, 2021, CfgSet::host(&p.session, &[]), vec![]).unwrap();
        p.resolve_imports();
        let mut facts = GraphFacts::default();
        for i in 0..32 {
            let file = format!("source{i}.rs");
            let found = i % 2 == 0;
            if found { dir.write(&file, "first"); }
            let name = dir.0.join(file).display().to_string();
            p.module_probes.push((name.clone(), found));
            facts.inputs.insert((0, Input { kind: InputKind::BuildScript, name }));
        }
        let scope = crate::vfs::ReadSnapshot::new(false).bind();
        let recipe = AppRecipe::of_program(&p, &facts).unwrap();
        for i in 0..32 { dir.write(&format!("source{i}.rs"), "second"); }
        assert_eq!(recipe.certify(&p), Ok(()));
        drop(scope);
        assert_eq!(recipe.certify(&p), Err(Error::Stale));
    }

    #[test]
    fn a_new_file_in_a_nested_out_dir_invalidates_the_recipe() {
        let dir = Dir::new("out");
        let root = dir.write("lib.rs", "pub struct Generated;");
        let out = dir.0.join("out");
        std::fs::create_dir_all(out.join("a/b")).unwrap();
        let name = "codedb_generated";
        let env = crate::crates::CrateEnv::new(&crate::crates::CrateNode {
            name, root: &root, version: "1", edition: 2021, registry: false, host: false,
            proc_macro: false, bin: false, harness: false, cfg: &[], features: &[], deps: &[],
            env: &[("OUT_DIR".into(), out.to_str().unwrap().into())],
        }, &[], &[]).unwrap();
        let mut p = Program::new(&Arc::new(crate::Session::default()));
        let cfg = CfgSet::host(&p.session, &[]);
        p.set_crate_env(crate::preload::crate_key(name, &root, &cfg), Arc::new(env));
        p.load_crate(name, &root, 2021, cfg, vec![]).unwrap();
        p.resolve_imports();
        let recipe = AppRecipe::of_program(&p, &GraphFacts::default()).unwrap();
        assert_eq!(recipe.crates[0].probes.keys().filter(|i| i.kind == InputKind::Directory).count(), 3);
        assert_eq!(recipe.certify(&p), Ok(()));
        let added = dir.write("out/a/b/new.rs", "pub struct New;");
        assert_eq!(recipe.certify(&p), Err(Error::Stale));
        std::fs::remove_file(added).unwrap();
        assert_eq!(recipe.certify(&p), Ok(()));
    }

    #[test]
    fn a_moved_input_fails_certification_before_the_root() {
        isolated_test!(a_moved_input_fails_certification_before_the_root);
        let dir = Dir::new("late");
        let (p, t) = load(&dir);
        let store = directory(&dir.0.join("db"));
        let recipe = make_recipe(&p, &t);
        let user = recipe.crates.last().unwrap();
        let late = |kind, name: &str| user.late.iter().find(|(k, _)| k.input.kind == kind && k.input.name.ends_with(name)).map(|(_, p)| p.content).unwrap();
        assert!(late(InputKind::Include, "note.txt").is_some());
        assert_eq!(late(InputKind::Environment, "RELAX_CODEDB_TEST_INPUT"), None);
        let shapes = recipe.crates.iter().find(|c| c.name == "shapes").unwrap();
        let probe = |name: &str| shapes.probes.iter().find(|(i, _)| i.kind == InputKind::Module && i.name.ends_with(name)).map(|(_, d)| d.is_some());
        assert_eq!(probe("shared.rs"), Some(true));
        assert_eq!(recipe.certify(&p), Ok(()));
        // What was read ahead gives the same recipe, and the certificate reads the files again.
        let ahead = InputsAhead::read(&p);
        assert!(ahead.is_of(&p.files) && !ahead.is_of(&p.files[1..]));
        let facts = GraphFacts { root: recipe.root, ..GraphFacts::default() };
        let after = || AppRecipe::after(&p, &facts, Some(&ahead)).unwrap();
        assert_eq!(after(), recipe);
        dir.write("shared.rs", "pub struct Same;");
        assert_eq!(after().certify(&p), Err(Error::Stale));
        dir.write("shared.rs", SHARED);
        let old = write_generation(&*store, &p, &t, recipe.clone()).unwrap();

        let refused = |why: &str| {
            assert_eq!(write_generation(&*store, &p, &t, recipe.clone()), Err(Error::Stale), "{why}");
            assert_eq!(store.selected().unwrap(), Some(old.root), "{why}");
        };
        dir.write("note.txt", "second");
        refused("an included file changed");
        std::fs::remove_file(dir.0.join("note.txt")).unwrap();
        refused("an included file went away");
        dir.write("note.txt", NOTE);
        crate::crates::set_config_env(vec![("RELAX_CODEDB_TEST_INPUT".into(), "set".into())]);
        refused("a variable read as absent is set");
        crate::crates::set_config_env(Vec::new());
        dir.write("shared.rs", "pub struct Same;");
        refused("a module file changed");
        dir.write("shared.rs", SHARED);
        assert_eq!(recipe.certify(&p), Ok(()));

        // An input read after the recipe was made is as fatal as a changed one.
        crate::sip::note_late_input("user", crate::sip::LATE_FILE, &format!("{}/new.txt", dir.0.display()), None);
        refused("a late input the recipe does not state");
        let next = make_recipe(&p, &t);
        assert_eq!(write_generation(&*store, &p, &t, next.clone()).unwrap().root.generation, old.root.generation + 1);
        dir.write("new.txt", "now it exists");
        assert_eq!(next.certify(&p), Err(Error::Stale));
    }

    /// A cold boot's parse notes what each crate reads while it loads under that crate's node,
    /// as a demand load (which gives the node before parsing) reads it again.
    #[test]
    fn a_boot_front_notes_parse_time_late_reads_under_the_crate_node() {
        isolated_test!(a_boot_front_notes_parse_time_late_reads_under_the_crate_node);
        let dir = Dir::new("boot-env");
        dir.write("gen.rs", "pub struct Generated;");
        let root = dir.write("lib.rs", r#"include!(concat!(env!("RELAX_BOOT_FRONT_GEN"), "/gen.rs"));"#);
        let session = Arc::new(crate::Session::default());
        let mut pre = crate::std_pre_crates(&session, false, false);
        let std_count = pre.len();
        let image_dep_names = pre.iter().map(|c| (c.name.clone(), c.name.clone())).collect();
        pre.push(crate::preload::PreCrate {
            name: "boot_env".into(), root, edition: 2021, cfg: CfgSet::host(&session, &[]), is_bin: false,
            harness: false, proc_macro: false, deps: vec![], image_deps: (0..std_count).collect(), image_dep_names,
        });
        let node = 0x5eed_0b00_7e4e_u128;
        let vars = [("RELAX_BOOT_FRONT_GEN".to_string(), dir.0.to_str().unwrap().to_string())];
        let env = Arc::new(crate::crates::CrateEnv::from_recorded("boot_env", node, 1, &vars));
        let p = crate::cache::parse_boot_front(&session, &pre, &[(std_count, env)], std_count, None, false, |_, _| {}).unwrap();
        let k = p.crates.len() - 1;
        assert_eq!(p.crates[k].node(), Some(node));
        let recipe = AppRecipe::of_program(&p, &GraphFacts { root: k as u32, ..GraphFacts::default() }).unwrap();
        let read = |kind, name: &str| recipe.crates[k].late.keys().any(|l| l.input.kind == kind && l.input.name.ends_with(name));
        assert!(read(InputKind::Environment, "RELAX_BOOT_FRONT_GEN"), "{:?}", recipe.crates[k].late.keys());
        assert!(read(InputKind::Include, "/gen.rs"), "{:?}", recipe.crates[k].late.keys());
        let crates: Vec<u32> = (0..p.crates.len() as u32).collect();
        assert_eq!(recipe.check_demand_inputs(&p, &crates), Ok(()));
    }

    #[test]
    fn an_absent_module_candidate_is_an_input() {
        let dir = Dir::new("probe");
        let root = dir.write("lib.rs", "pub mod inner;");
        std::fs::create_dir_all(dir.0.join("inner")).unwrap();
        dir.write("inner/mod.rs", "pub struct Inner;");
        let mut p = Program::new(&Arc::new(crate::Session::default()));
        p.load_crate("codedb_probe", &root, 2021, CfgSet::host(&p.session, &[]), vec![]).unwrap();
        p.resolve_imports();
        let recipe = AppRecipe::of_program(&p, &GraphFacts::default()).unwrap();
        let found: Vec<_> = recipe.crates[0].probes.iter().filter(|(i, _)| i.kind == InputKind::Module).map(|(_, d)| d.is_some()).collect();
        assert_eq!(found, [false, true]);
        dir.write("inner.rs", "pub struct Other;");
        assert_eq!(recipe.certify(&p), Err(Error::Stale));
        std::fs::remove_file(dir.0.join("inner.rs")).unwrap();
        assert_eq!(recipe.certify(&p), Ok(()));
    }

    #[test]
    fn attached_program_and_bridge_intern_the_same_names() {
        use relax_front::codedb_front::Namespace::{Type, Value};
        let (p, t) = plain("pub enum Phase { Waiting, Ready }");
        let store = memory();
        write_generation(&*store, &p, &t, make_recipe(&p, &t)).unwrap();
        let mut fresh = Program::new(&p.session);
        let db = open(&store, &fresh);
        db.attach(&mut fresh, &mut Tcx::new());

        let phase = named(&p, "codedb_user", "Phase");
        let name = fresh.syms.intern_late("Phase");
        assert_eq!(fresh.lookup_binding(p.def(phase).scope, name, Type).unwrap(), Some((phase, None)));
        assert_eq!(fresh.definition(phase).unwrap().unwrap().name, name);

        let waiting = fresh.syms.intern("Waiting");
        assert_eq!(db.front.variant(phase, waiting, Value).unwrap(), Some(named(&p, "codedb_user", "Waiting")));
        assert_eq!(db.front.bindings.intern("Waiting").unwrap(), waiting);
        let ready = db.front.bindings.intern("Ready").unwrap();
        assert_eq!(fresh.syms.get("Ready"), Some(ready));
        assert_eq!(fresh.syms.intern_late("Ready"), ready);
        assert_eq!(fresh.syms.intern("Ready"), ready);
        assert_eq!(db.front.symbol(u32::MAX), Err(ReadError::InvalidMetadata));
    }

    #[test]
    fn dynamic_types_consume_exactly_their_path_operands() {
        use relax_types::types::{List, RegionId};
        let t = Tcx::new();
        let paths = [super::def("Principal"), super::def("Send"), super::def("Sync")];
        let path = |d: DefId| Ok(paths[d.0 as usize].clone());
        let encoder = Encoder { tys: &t.tys, path: &path };
        let autos = t.tys.mk_list(&[DefId(1), DefId(2)]);
        let ty = t.tys.intern(TyKind::Dyn(DefId(0), List::EMPTY, List::EMPTY, RegionArgsId::EMPTY, RegionId::ERASED, 0, autos));
        let mut term = encoder.ty(ty).unwrap();
        let decoder = terms::Decoder { tys: &t.tys, resolve: &|d| {
            Ok(DefId(paths.iter().position(|p| p == d).unwrap() as u32))
        } };
        assert_eq!(decoder.ty(&term), Ok(ty));
        Arc::get_mut(&mut term).unwrap().paths.push(paths[1].clone());
        assert_eq!(decoder.ty(&term), Err(Error::Corrupt("extra term path")));
        Arc::get_mut(&mut term).unwrap().paths.truncate(2);
        assert_eq!(decoder.ty(&term), Err(Error::Truncated));
    }

    #[test]
    fn unsettled_terms_have_no_spelling() {
        let t = Tcx::new();
        let path = |_: DefId| -> Result<DefPath, Error> { unreachable!() };
        let encoder = Encoder { tys: &t.tys, path: &path };
        assert_eq!(encoder.ty(t.tys.intern(TyKind::Infer(3))), Err(terms::UNSETTLED));
        let mut raw = Vec::new();
        encoder.ty(t.tys.u32_).unwrap().put(&mut raw).unwrap();
        assert!(!raw.is_empty());
        assert_ne!(id(0), id(1));
    }
}
