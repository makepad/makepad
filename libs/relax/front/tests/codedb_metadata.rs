#![forbid(unsafe_code)]

use relax_front::{cfg::CfgSet, codedb_front::*, parser, program::{DefId, DefKind, Program, Sym}, Session};
use std::collections::HashMap;
use std::sync::{Arc, Barrier, atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst}};

const BODY: &[u8] = b"pub fn owner() { let outer = || { let inner = || 42; inner() }; outer(); }";
const ROOT: [u8; 32] = [9; 32];

fn load(p: &mut Program, name: &str, src: &str, dep: Option<u32>) -> u32 {
    let path = format!("{name}.rs");
    p.sources = Arc::new(p.sources.overlay(&path, src.as_bytes().into()));
    let deps = dep.into_iter().map(|k| (p.crates[k as usize].name, k)).collect();
    p.load_crate(name, &path, 2021, CfgSet::host(&p.session, &[]), deps).unwrap()
}

struct Reader {
    definitions: HashMap<DefId, FrontDefinition>,
    symbols: HashMap<Sym, Arc<str>>,
    modules: HashMap<u32, (u32, Arc<FrontModule>)>,
    attrs: Vec<CrateAttributes>,
    touched: AtomicUsize,
    file: Arc<dyn ScopedFileHandle>,
}

impl Reader {
    fn touch(&self, k: u32) { self.touched.fetch_or(1 << k, SeqCst); }
}

impl FrontCodeDbReader for Reader {
    fn generation(&self) -> [u8; 32] { ROOT }
    fn definition(&self, id: DefId) -> Result<Option<FrontDefinition>, ReadError> {
        if let Some(d) = self.definitions.get(&id) { self.touch(d.krate); }
        Ok(self.definitions.get(&id).cloned())
    }
    fn symbol(&self, name: Sym) -> Result<Arc<str>, ReadError> {
        self.symbols.get(&name).cloned().ok_or(ReadError::InvalidMetadata)
    }
    fn module(&self, id: u32) -> Result<Option<Arc<FrontModule>>, ReadError> {
        Ok(self.modules.get(&id).map(|(krate, m)| { self.touch(*krate); m.clone() }))
    }
    fn file(&self, instance: u32) -> Result<Arc<dyn ScopedFileHandle>, ReadError> {
        assert_eq!(instance, self.file.revision().instance);
        Ok(self.file.clone())
    }
    fn crate_attributes(&self, krate: u32) -> Result<CrateAttributes, ReadError> {
        self.touch(krate);
        Ok(self.attrs[krate as usize].clone())
    }
    fn crate_sees(&self, view: u32, krate: u32) -> Result<bool, ReadError> {
        Ok(view == krate || (view, krate) == (2, 0))
    }
}

#[test]
fn sparse_modules_reexports_and_nested_body_owners_need_no_syntax() {
    let session = Arc::new(Session::default());
    let mut p = Program::new(&session);
    let dep = load(&mut p, "dep", r#"#![recursion_limit = "213"]
        pub mod api { pub struct Public; pub trait Trait {} fn private() {} pub(crate) fn sibling() {} }
        pub use api::*;
    "#, None);
    let other = load(&mut p, "other", "pub struct Unrelated;", None);
    let app = load(&mut p, "app", "pub use dep::*; pub use dep::Public as Alias; use dep::Trait as _;", Some(dep));
    // A definition added to the first crate after the final crate's definitions.
    let root = p.crates[dep as usize].root_mod;
    let ctx = relax_front::builtins::FileCtx::new("dep", "generated.rs", "dep", &p.crates[dep as usize].cfg);
    let macros = relax_front::macros::MacroScope::new(p.macros.clone());
    let (pf, _) = parser::parse_owned_ctx(&session, BODY.into(), None, 2021, Some(macros), "dep", Some(ctx.into()), true).unwrap();
    p.add_generated_file("generated.rs", pf, dep, root).unwrap();
    p.resolve_imports();
    assert!(p.errors.is_empty(), "{:?}", p.errors);
    let owner = p.lookup_in_module(root, p.syms.get("owner").unwrap(), false, &mut vec![]).unwrap();
    assert!(owner.0 > p.mods[p.crates[app as usize].root_mod as usize].def.0);
    assert_eq!(p.body_defs_of(owner).defs.len(), 2);
    let nested = DefId::body_local(owner, 1);
    let outer = DefId::body_local(owner, 0);
    assert_eq!(p.def(nested).parent, outer);

    let mut definitions = HashMap::new();
    let mut symbols = HashMap::new();
    for id in (0..p.defs.len() as u32).map(DefId).chain([outer, nested]) {
        let mut d = p.definition(id).unwrap().unwrap();
        d.file.root = ROOT;
        symbols.insert(d.name, p.symbol(d.name).unwrap());
        definitions.insert(id, d);
    }
    let modules = p.mods.iter().enumerate().map(|(i, m)| (i as u32, (m.krate, p.module(i as u32).unwrap().unwrap()))).collect();
    let attrs = (0..p.crates.len() as u32).map(|k| p.crate_attributes(k).unwrap()).collect();
    let reads = Arc::new(AtomicUsize::new(0));
    let count = reads.clone();
    let file = scoped_file(definitions[&owner].file, move |_| {
        count.fetch_add(1, SeqCst);
        Ok(BODY.to_vec())
    }, |_, bytes| parser::parse_owned(&Arc::new(Session::default()), bytes, 2021)
        .map_err(|(offset, message)| ReadError::Parse { offset, message }));
    let reader = Arc::new(Reader { definitions, symbols, modules, attrs, file, touched: AtomicUsize::new(0) });
    let mut lazy = Program::new(&session);
    lazy.attach_codedb(reader.clone());
    let prefix = lazy.defs.len();
    let app_root = p.crates[app as usize].root_mod;
    assert!(!p.mods[app_root as usize].anon_traits().is_empty());
    assert_eq!(lazy.module(app_root).unwrap(), p.module(app_root).unwrap());
    assert_eq!(reader.touched.load(SeqCst), 1 << app);
    for (name, ns) in [("Public", Namespace::Type), ("Alias", Namespace::Type), ("private", Namespace::Value),
        ("sibling", Namespace::Value), ("Trait", Namespace::Type), ("owner", Namespace::Value)] {
        let name = p.syms.get(name).unwrap();
        for m in [root, app_root] {
            let answer = lazy.lookup_binding(m, name, ns).unwrap();
            assert_eq!(answer, p.lookup_binding(m, name, ns).unwrap());
            assert_eq!(lazy.lookup_in_module(m, name, ns == Namespace::Type, &mut vec![]), answer.map(|a| a.0));
            if let Some((id, vis)) = answer {
                assert_eq!(lazy.binding_visible(vis, app_root).unwrap(), p.vis_visible(vis, app_root));
                assert_eq!(lazy.definition(id).unwrap().unwrap().kind, p.def(id).kind);
            }
        }
    }
    for id in [nested, outer, owner] {
        let d = lazy.definition(id).unwrap().unwrap();
        assert_eq!(d, reader.definitions[&id]);
        assert_eq!(lazy.symbol(d.name).unwrap().as_ref(), p.name(id));
    }
    assert_eq!(lazy.definition(nested).unwrap().unwrap().kind, DefKind::Closure);
    assert_eq!(lazy.definition(DefId(900_000)).unwrap(), None);
    assert_eq!(lazy.crate_attributes(dep).unwrap().recursion_limit, 213);
    for k in [dep, other, app] { assert_eq!(lazy.crate_sees(app, k), p.crate_sees(app, k)); }
    assert_eq!(reader.touched.load(SeqCst), (1 << dep) | (1 << app));
    assert_eq!(reads.load(SeqCst), 0);
    assert_eq!(lazy.defs.len(), prefix);
    assert!(lazy.files.is_empty() && lazy.mods.is_empty());

    let rev = lazy.definition(owner).unwrap().unwrap().file;
    let cancel = AtomicBool::new(true);
    let scope = LoadScope::new(ROOT, &cancel);
    assert_eq!(lazy.with_file(&scope, rev, |_| Ok(())), Err(ReadError::Cancelled));
    cancel.store(false, SeqCst);
    let stale = FileRevision { source_sha256: [0; 32], ..rev };
    assert_eq!(lazy.with_file(&scope, stale, |_| Ok(())), Err(ReadError::RevisionUnavailable(stale)));
    assert_eq!(reads.load(SeqCst), 0);
    let barrier = Barrier::new(2);
    std::thread::scope(|threads| {
        let worker = threads.spawn(|| lazy.with_file(&scope, rev, |file| {
            barrier.wait();
            barrier.wait();
            Ok(file.src[..].to_vec())
        }));
        barrier.wait();
        lazy.file_handle(rev).unwrap().evict();
        assert_eq!(lazy.with_file(&scope, rev, |_| Err::<(), _>(ReadError::RecollectScope(owner))), Err(ReadError::RecollectScope(owner)));
        barrier.wait();
        assert_eq!(worker.join().unwrap().unwrap(), BODY);
    });
    assert_eq!(reads.load(SeqCst), 2);
    assert!(lazy.files.is_empty());
}
