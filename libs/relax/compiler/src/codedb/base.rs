//! Segments shared by every desktop build that loads a crate at the same
//! numbers: std by every app, and all but the edited crates by the next build of
//! one app. A base names one stored segment and the root rows it yields, so a
//! later write need not lower, extract or encode that crate. It is only a cache:
//! whatever is missing, damaged or different makes a cold write.
#![forbid(unsafe_code)]

use super::{codec, codec::Wire, macro_replay, schema::{CrateRows, StagedCrate, CRATE_MAGIC, ROOT_MAGIC}, store,
    writer::{impl_order, par_map}, AppRecipe, CrateIdentity, Error, InputsAhead, LateInput, LateProof, Segment};
use crate::codegen_id;
use relax_base::{dirs::Anchors, sha256::sha256};
use relax_front::program::{DefKind, Program};
use relax_pool_wire::Digest32;
use relax_types::tcx::Tcx;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

const BASE_MAGIC: &[u8; 8] = b"MKPCDBB2";

record! {
    BaseCrate {
        name: Digest32,
        id: CrateIdentity,
        /// What the crate's constants read. The app's own recipe certifies it.
        late: BTreeMap<LateInput, LateProof>,
        segment: Segment,
        rows: CrateRows,
        /// The place of each definition that shares its path with a sibling.
        twins: BTreeMap<u32, u32>,
    }
}

/// Everything the front knows that decides the rows of each crate: its sources and selection,
/// its place in every table, and the same of each crate it can name. What only the measured
/// recipe holds, `StdBase::adopt` compares. None where another crate can have a say.
fn names(prog: &Program, tcx: &Tcx) -> Result<Vec<Option<Digest32>>, Error> {
    let n = prog.crates.len();
    let mut out = b"relax-codedb-crate-base-v1".to_vec();
    for magic in [BASE_MAGIC, CRATE_MAGIC, ROOT_MAGIC] {
        out.extend_from_slice(magic);
        codec::version(magic).put(&mut out)?;
    }
    // The epochs name what stored code depends on. The provenance names the sources of
    // the compiler, whose every change can state a row in another way.
    env!("RELAX_PROVENANCE").to_owned().put(&mut out)?;
    codegen_id::pool_abi().0.put(&mut out)?;
    codegen_id::front_id().put(&mut out)?;
    prog.macros.s2_fmt.put(&mut out)?;
    let shared = sha256(&out);
    let anchors = Anchors::current(&crate::std_dir());
    let anchored = |path: &str| anchors.anchored(path).unwrap_or_else(|| path.to_owned());

    // The macro table and the module trees go by name. A module that waits for its file can
    // leave any other incomplete.
    let mut alone = vec![prog.skipped_files.is_empty(); n];
    let mut named = BTreeMap::new();
    for (k, c) in prog.crates.iter().enumerate() {
        if let Some(other) = named.insert(c.name, k) { alone[other] = false; alone[k] = false; }
    }
    let mut files = vec![Vec::new(); n];
    for (f, digest) in crate::front::source_digests(prog, true) { files[prog.file_crate[f] as usize].push((f, digest)); }
    let mut defs = vec![Vec::new(); n];
    for (i, d) in prog.defs.iter().enumerate() { if !matches!(d.kind, DefKind::Prim(_)) { defs[d.krate as usize].push(i as u32); } }
    let mut mods = vec![Vec::new(); n];
    for (i, m) in prog.mods.iter().enumerate() { mods[m.krate as usize].push((i as u32, m.def.0)); }
    let impls = impl_order(prog, tcx)?;

    let own = par_map(n, 1, |k| {
        let c = &prog.crates[k];
        let mut out = Vec::with_capacity(4096 + defs[k].len() * 24);
        // The rows name their owner by its place among the crates.
        (k as u32).put(&mut out)?;
        prog.syms.str(c.name).to_owned().put(&mut out)?;
        anchored(c.root_path()).put(&mut out)?;
        for flag in [c.proc_macro, c.is_bin, c.harness, c.validate] { flag.put(&mut out)?; }
        u32::from(c.edition).put(&mut out)?;
        c.context.fingerprint().put(&mut out)?;
        c.cfg.set.iter().cloned().collect::<BTreeSet<String>>().put(&mut out)?;
        c.relaxed(prog).to_vec().put(&mut out)?;
        c.deps.iter().map(|&(alias, d)| (prog.syms.str(alias).to_owned(), d)).collect::<Vec<_>>().put(&mut out)?;
        c.env().map(|e| e.vars().map(|(k, v)| (k.to_owned(), v.to_owned())).collect::<Vec<(String, String)>>()).put(&mut out)?;
        (files[k].len() as u64).put(&mut out)?;
        for &(f, digest) in &files[k] {
            let pf = &prog.files[f];
            (f as u32).put(&mut out)?;
            anchored(&prog.file_paths[f]).put(&mut out)?;
            Digest32(digest).put(&mut out)?;
            pf.lazy.is_some().put(&mut out)?;
            prog.front_macro_fragments.contains(&f).put(&mut out)?;
            // The output of `macro_rules!` follows from sources and tracked inputs. A
            // procedural macro can read more than it says.
            if pf.token_input || pf.exp_map.len() != pf.rules_exp.len() { macro_replay::output(pf)?.put(&mut out)?; }
        }
        mods[k].put(&mut out)?;
        (defs[k].len() as u64).put(&mut out)?;
        for &i in &defs[k] {
            let d = &prog.defs[i as usize];
            d.kind.put(&mut out)?;
            for part in [i, d.parent.0, d.file, d.item.0, d.sub, d.scope] { out.extend_from_slice(&part.to_le_bytes()); }
        }
        (impls[k].len() as u64).put(&mut out)?;
        for &(at, imp) in &impls[k] { at.put(&mut out)?; imp.0.put(&mut out)?; }
        Ok::<_, Error>(sha256(&out))
    });
    // `core` names itself too.
    let std: Vec<usize> = (0..n).take_while(|&k| matches!(prog.syms.str(prog.crates[k].name), "core" | "alloc" | "std")).collect();
    let mut names: Vec<Option<Digest32>> = Vec::with_capacity(n);
    for (k, own) in own.into_iter().enumerate() {
        let mut all = [shared, own?].concat();
        let below = std.iter().copied().filter(|&s| s < k).chain(prog.crates[k].deps.iter().map(|&(_, d)| d as usize).filter(|&d| d != k));
        let whole = below.map(|d| names.get(d).copied().flatten()).try_for_each(|name| name.map(|name| all.extend_from_slice(&name.0)));
        names.push((alone[k] && whole.is_some()).then(|| Digest32(sha256(&all))));
    }
    Ok(names)
}

/// `codedb/base/<name>`, beside the segments every desktop root shares, and what one
/// program finds there. Embedded images keep their own segments and never open one.
#[derive(Clone)]
pub(crate) struct StdBase {
    bases: PathBuf,
    segments: PathBuf,
    /// State the crates again in spite of a hit, and compare.
    verify: bool,
    /// The name each crate's base has. None for a crate that can have none.
    names: Vec<Option<Digest32>>,
    /// The whole bases with those names.
    hit: Vec<Option<BaseCrate>>,
    /// What was read ahead for the recipe of the same program.
    pub(super) ahead: Option<InputsAhead>,
}

impl StdBase {
    pub(super) fn new(codedb: &Path, verify: bool) -> Self {
        Self { bases: codedb.join("base"), segments: codedb.join("segments"), verify, names: Vec::new(), hit: Vec::new(), ahead: None }
    }

    fn beside(cache: &Path) -> Self {
        Self::new(&cache.join("codedb"), std::env::var_os("RELAX_CODEDB_BASE_VERIFY").is_some_and(|v| v == "1"))
    }

    pub(crate) fn desktop(partition: &Path) -> Option<Self> { Some(Self::beside(partition.ancestors().nth(3)?)) }

    /// The bases every checkout of this cache shares.
    pub(crate) fn shared() -> Self { Self::beside(&crate::dirs::cache_dir()) }

    pub(crate) fn folder(&self) -> &Path { &self.bases }

    fn path(&self, name: Digest32) -> PathBuf { self.bases.join(store::hex(name)) }

    /// Read and verify the bases of this program's crates.
    pub(super) fn find(&mut self, prog: &Program, tcx: &Tcx) {
        // A program without names states every crate, and that reports what is wrong.
        self.names = names(prog, tcx).unwrap_or_else(|_| vec![None; prog.crates.len()]);
        self.hit = par_map(self.names.len(), 1, |k| {
            let name = self.names[k]?;
            let base: BaseCrate = codec::decode(BASE_MAGIC, &fs::read(self.path(name)).ok()?).ok()?;
            (base.name == name && base.rows.owned_by(k as u32) && store::verified(&self.segments, base.segment)).then_some(base)
        });
    }

    /// The base whose rows stand in for crate `k`'s own.
    pub(super) fn reused(&self, k: usize) -> Option<&BaseCrate> { self.hit.get(k)?.as_ref().filter(|_| !self.verify) }

    pub(super) fn hits(&self) -> usize { self.hit.iter().flatten().count() }

    /// A crate with an opened body belongs to this app alone. Returns those that lose their base.
    pub(super) fn keep_out(&mut self, opened: impl Iterator<Item = u32>) -> BTreeSet<u32> {
        let mut lost = BTreeSet::new();
        for k in opened {
            self.names[k as usize] = None;
            if self.hit[k as usize].take().is_some() { lost.insert(k); }
        }
        lost
    }

    /// Take over what the constants of the hits' crates read. Only those stay that get the
    /// identity their base has, so with the same inputs, of their own and of every crate
    /// they depend on. Returns the others.
    pub(super) fn adopt(&mut self, prog: &Program, recipe: &mut AppRecipe) -> Result<BTreeSet<u32>, Error> {
        recipe.adopt_late(prog, &mut self.hit)
    }

    /// The bases of this write's own rows, to be stored after the root. An
    /// existing one must equal it.
    pub(super) fn made(&self, recipe: &AppRecipe, rows: &[Result<StagedCrate, Error>], twins: impl Fn(u32) -> BTreeMap<u32, u32>) -> Result<Vec<BaseCrate>, Error> {
        let mut made = Vec::new();
        for (k, (c, staged)) in recipe.crates.iter().zip(rows).enumerate() {
            let (Some(name), None, Ok(staged)) = (self.names[k], self.reused(k), staged) else { continue };
            let Some(segment) = staged.segment() else { continue };
            let own = BaseCrate { name, id: c.id, late: c.late.clone(), segment, rows: staged.rows.clone(), twins: twins(k as u32) };
            match &self.hit[k] {
                Some(hit) if *hit == own => {}
                Some(hit) => {
                    eprintln!("relax codedb: the base of `{}` differs: segment {}, rows {}, inputs {}, places of same-path definitions {}",
                        c.name, hit.segment != own.segment, hit.rows != own.rows, hit.late != own.late, hit.twins != own.twins);
                    return Err(Error::Corrupt("crate base differs"));
                }
                None => made.push(own),
            }
        }
        Ok(made)
    }

    /// Only after the root, whose switch made the segments' names durable. A base is not flushed:
    /// its checksum finds a torn one, and a lost one costs a cold write.
    pub(super) fn save(&self, made: &[BaseCrate]) -> Result<(), Error> {
        crate::pack::ensure_private_dir(&self.bases).map_err(|_| Error::Storage)?;
        if !fs::symlink_metadata(&self.bases).is_ok_and(|m| m.is_dir()) { return Err(Error::Storage); }
        for base in made {
            let bytes = codec::encode(BASE_MAGIC, base)?;
            let tmp = self.bases.join(format!(".{}-{}.tmp", std::process::id(), crate::pack::nonce()));
            let written = crate::os::proc::create_private(&tmp).and_then(|mut file| file.write_all(&bytes))
                .and_then(|_| fs::rename(&tmp, self.path(base.name)));
            if written.is_err() { let _ = fs::remove_file(&tmp); return Err(Error::Storage); }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::{settle_declarations, store::{tests::Scratch, DirectoryStore}, writer::{settle_app_declarations, WriteSnapshot}, CodeDbCommit, GraphFacts, SealedStore, SegmentStore};
    use relax_front::{cfg::CfgSet, program::DefId};
    use relax_pool_wire::{recipe::AppSeal, SourceFence};
    use std::sync::{Arc, RwLock};

    // The anonymous constants of a body, a pattern and an associated type's bounds have a type
    // only once something lowers their holder. `shared!` is also a macro of the apps.
    const CORE: &str = r#"
        pub trait Tr<const N: usize = { 1 + 1 }> { type Out; fn get(&self) -> [u8; { 2 + 1 }]; }
        macro_rules! shared { ($n:ident) => { pub struct $n; } } shared!(Made);
        pub mod inner { shared!(Nested); }
        pub struct Held<const N: usize = { 3 + 1 }> { pub a: [u8; N], pub b: [u8; { 4 + 1 }] }
        impl Tr for Made { type Out = [u8; { 5 + 1 }]; fn get(&self) -> [u8; { 2 + 1 }] { [0; { 2 + 1 }] } }
        impl Made { pub fn len(&self) -> usize { 0 } }
        pub fn body() { let _a: [u8; { 6 + 1 }] = [0; { 6 + 1 }]; { struct Same; } { struct Same; } }
        pub fn lazy() -> u32 { let f = || 1; f() }
        pub static TABLE: [u8; { 7 + 1 }] = [0; { 7 + 1 }];
        pub type Buf<T = [u8; { 8 + 1 }]> = [T; { 9 + 1 }];
        pub trait Gat { type A<T> where T: Tr<{ 10 + 1 }>; type B: Tr<{ 11 + 1 }>; }
        impl Gat for Made { type A<T> = T where T: Tr<{ 10 + 1 }>; type B = Made; }
        pub struct Wrap<const N: usize>(pub u8);
        pub fn unwrap(Wrap::<{ 12 + 1 }>(_a): Wrap<{ 12 + 1 }>) {}
    "#;
    const ALLOC: &str = "pub struct Heap; impl core::Tr for Heap { type Out = u8; fn get(&self) -> [u8; 3] { [0; 3] } }";
    const STD: &str = r#"pub use core::Tr; pub const NOTE: &str = include_str!("note.txt"); pub struct Os; impl Os { pub fn id(&self) -> u32 { 1 } }
        macro_rules! once { ($n:ident) => { pub struct $n; } } once!(Once);"#;
    const ONE: &[(&str, &str)] = &[("one", "pub struct A; impl std::Tr for A { type Out = u8; fn get(&self) -> [u8; 3] { [0; 3] } }")];
    const TWO: &[(&str, &str)] = &[
        ("lib_two", "#[macro_export] macro_rules! shared { () => { pub fn wrong() {} } } #[macro_export] macro_rules! other { ($n:ident) => { pub struct $n; } }"),
        ("two", "use lib_two::other as shared; shared!(B); pub struct C; const _: () = { struct Hidden; };
            impl std::Tr for B { type Out = u8; fn get(&self) -> [u8; 3] { [1; 3] } } impl std::Tr<9> for C { type Out = B; fn get(&self) -> [u8; 3] { [2; 3] } }"),
    ];

    /// The three std crates under `dir`, and the app's crates in place of a disk. Each names all
    /// before it, or only std where its text says so.
    fn load(dir: &Path, app: &[(&str, &str)]) -> (Program, Tcx) { load_relaxed(dir, app, None) }

    fn load_relaxed(dir: &Path, app: &[(&str, &str)], relaxed: Option<&str>) -> (Program, Tcx) {
        let mut session = crate::Session::default();
        session.options.relaxed = relaxed.map(str::to_owned);
        let mut p = Program::new(&Arc::new(session));
        Arc::make_mut(&mut p.macros).s2_fmt = true;
        let mut deps = Vec::new();
        for &(name, text) in [("core", CORE), ("alloc", ALLOC), ("std", STD)].iter().chain(app) {
            // A binary can take the name of a crate before it.
            let folder = if deps.iter().any(|&(n, _)| p.syms.str(n) == name) { format!("{name}-bin") } else { name.to_owned() };
            let path = dir.join(folder).join("lib.rs").to_str().unwrap().to_owned();
            p.sources = Arc::new(p.sources.overlay(&path, text.as_bytes().into()));
            let k = p.load_crate(name, &path, 2021, CfgSet::host(&p.session, &[]), if text.starts_with("// std only") { deps[..3].to_vec() } else { deps.clone() }).unwrap();
            deps.push((p.crates[k as usize].name, k));
            if k == 0 { p.crates[0].deps = deps.clone(); }
        }
        p.resolve_imports();
        assert!(p.errors.is_empty(), "{:?}", p.errors);
        let mut t = Tcx::new();
        t.collect_declarations(&p);
        assert!(t.errors.is_empty(), "{:?}", t.errors);
        (p, t)
    }

    fn find(p: &Program, name: &str) -> DefId { (0..p.defs.len() as u32).map(DefId).find(|&d| p.name(d) == name).unwrap() }

    fn note(dir: &Path, text: &str) {
        fs::create_dir_all(dir.join("std")).unwrap();
        fs::write(dir.join("std/note.txt"), text).unwrap();
    }

    struct Written {
        commit: CodeDbCommit,
        root: Vec<u8>,
        /// The crates with a stored base, and how many of those stood in for a crate's own rows.
        hits: usize,
        reused: usize,
    }

    /// One first launch: `cache` is the CodeDB every app shares, `name` this app's folder in it.
    fn write(cache: &Path, name: &str, (p, t): &(Program, Tcx), base: Option<StdBase>) -> Result<Written, Error> {
        let seal: AppSeal = crate::cache::pool_pack::tests::seal(1);
        let fence = SourceFence { sequence: 3, seal: seal.source_seal };
        crate::pack::ensure_private_dir(cache).unwrap();
        // A root counts its generations, so each launch starts without one.
        let dir = cache.join(name);
        let _ = fs::remove_dir_all(&dir);
        crate::pack::ensure_private_dir(&dir).unwrap();
        let store = SealedStore::new(DirectoryStore::desktop(&dir, Arc::new(RwLock::new(fence))).unwrap(), seal, fence);
        let base = settle_app_declarations(p, t, base);
        let snapshot = WriteSnapshot::new(p);
        let facts = GraphFacts { root: p.crates.len() as u32 - 1, ..GraphFacts::default() };
        let (recipe, plan) = snapshot.measure(p, t, &facts, base)?;
        let commit = snapshot.encode(&store, p, t, &recipe, false, plan.as_ref(), || true)?.publish(|| recipe.certify(p))?;
        let root = store.read_root()?.to_vec();
        Ok(Written { commit, root, hits: plan.as_ref().map_or(0, StdBase::hits),
            reused: plan.map_or(0, |b| (0..p.crates.len()).filter(|&k| b.reused(k).is_some()).count()) })
    }

    fn segments(cache: &Path) -> BTreeMap<String, Vec<u8>> {
        fs::read_dir(cache.join("segments")).unwrap().map(|e| e.unwrap()).filter(|e| e.path().extension().is_some_and(|x| x == "meta"))
            .map(|e| (e.file_name().into_string().unwrap(), fs::read(e.path()).unwrap())).collect()
    }

    fn bases(cache: &Path) -> BTreeSet<PathBuf> { fs::read_dir(cache.join("base")).map_or(Default::default(), |d| d.map(|e| e.unwrap().path()).collect()) }

    fn nameable((p, t): &(Program, Tcx)) -> Vec<bool> { names(p, t).unwrap().iter().map(Option::is_some).collect() }

    /// The base file of crate `k`.
    fn base_of(cache: &Path, (p, t): &(Program, Tcx), k: usize) -> PathBuf {
        StdBase::new(cache, false).path(names(p, t).unwrap()[k].unwrap())
    }

    #[test]
    fn std_segments_do_not_depend_on_the_app() {
        isolated_test!(std_segments_do_not_depend_on_the_app);
        let dir = Scratch::new("base-apps");
        note(&dir.0, "note");
        let (one, two) = (load(&dir.0, ONE), load(&dir.0, TWO));
        // The second app checked std bodies and lowered every clause and bound before the write.
        for name in ["body", "TABLE", "get", "unwrap"] { let _ = two.1.typeck(&two.0, find(&two.0, name)); }
        for d in (0..two.0.defs.len() as u32).map(DefId) {
            if two.0.def(d).kind != DefKind::AssocTy { continue; }
            two.1.own_clauses_of(&two.0, d);
            two.1.item_bounds(&two.0, d);
        }
        for app in [&one, &two] { assert!(nameable(app).iter().all(|&named| named)); }
        assert_eq!(names(&one.0, &one.1).unwrap()[..3], names(&two.0, &two.1).unwrap()[..3]);
        let (a, b) = (write(&dir.0.join("a"), "one", &one, None).unwrap(), write(&dir.0.join("b"), "two", &two, None).unwrap());
        assert_eq!(a.commit.segments[..3], b.commit.segments[..3]);
        let (a, b) = (segments(&dir.0.join("a")), segments(&dir.0.join("b")));
        assert_eq!(a.iter().filter(|(name, bytes)| b.get(*name) == Some(bytes)).count(), 3);
    }

    /// One crate of two files and two crates of one file each leave the next crate the same file,
    /// module and definition numbers, but not the same place among the crates.
    #[test]
    fn a_crate_at_another_place_has_another_base() {
        isolated_test!(a_crate_at_another_place_has_another_base);
        let dir = Scratch::new("base-place");
        note(&dir.0, "note");
        fs::create_dir_all(dir.0.join("pad")).unwrap();
        fs::write(dir.0.join("pad/a.rs"), "").unwrap();
        const TAIL: (&str, &str) = ("tail", "// std only\npub struct Tail; impl Tail { pub fn id(&self) -> u32 { 1 } }");
        let one = load(&dir.0, &[("pad", "// std only\npub mod a;"), TAIL]);
        let two = load(&dir.0, &[("pad", "// std only\n"), ("pad_b", "// std only\n"), TAIL]);
        let own = |(p, _): &(Program, Tcx), k: u32| (
            (0..p.files.len()).filter(|&f| p.file_crate[f] == k).collect::<Vec<_>>(),
            (0..p.mods.len()).filter(|&m| p.mods[m].krate == k).collect::<Vec<_>>(),
            (0..p.defs.len()).filter(|&d| p.defs[d].krate == k).collect::<Vec<_>>());
        assert_eq!(own(&one, 4), own(&two, 5));
        assert!(!own(&one, 4).2.is_empty());
        let [at4, at5] = [names(&one.0, &one.1).unwrap()[4].unwrap(), names(&two.0, &two.1).unwrap()[5].unwrap()];
        assert_ne!(at4, at5);

        let cache = dir.0.join("db");
        let base = || Some(StdBase::new(&cache, false));
        write(&cache, "one", &one, base()).unwrap();
        // Even a base with the right name is refused when its rows name another place.
        let mut moved: BaseCrate = codec::decode(BASE_MAGIC, &fs::read(base_of(&cache, &one, 4)).unwrap()).unwrap();
        assert!(moved.rows.owned_by(4) && !moved.rows.owned_by(5));
        moved.name = at5;
        fs::write(base_of(&cache, &two, 5), codec::encode(BASE_MAGIC, &moved).unwrap()).unwrap();
        let expected = write(&dir.0.join("cold"), "two", &two, None).unwrap();
        for reused in [3, 6] {
            let own = write(&cache, "two", &two, base()).unwrap();
            assert_eq!(own.reused, reused);
            assert!(own.root == expected.root && own.commit.segments == expected.commit.segments);
        }
    }

    #[test]
    fn relaxed_features_name_another_base() {
        isolated_test!(relaxed_features_name_another_base);
        let dir = Scratch::new("base-relaxed");
        note(&dir.0, "note");
        let [strict, relaxed] = [None, Some("imports")].map(|features| {
            let (p, t) = load_relaxed(&dir.0, ONE, features);
            names(&p, &t).unwrap()
        });
        assert_eq!(strict[..3], relaxed[..3]);
        assert_ne!(strict[3], relaxed[3]);
    }

    #[test]
    fn a_namesake_changes_neither_segments_nor_the_base() {
        isolated_test!(a_namesake_changes_neither_segments_nor_the_base);
        // Each last crate has the name, a macro and a rename of a crate before it.
        const OTHER: (&str, &str) = ("lib_two", "#[macro_export] macro_rules! other { ($n:ident) => { pub struct $n; } }");
        const NAMESAKE: &str = "pub mod a { macro_rules! once { ($n:ident) => { pub struct $n; } } once!(Own); } pub mod b { use lib_two::other as once; once!(Renamed); }";
        const LIB: &str = "macro_rules! once { ($n:ident) => { pub struct $n; } } once!(Lib);";
        let dir = Scratch::new("base-namesake");
        note(&dir.0, "note");
        let cache = dir.0.join("db");
        let base = |verify| Some(StdBase::new(&cache, verify));
        let one = write(&cache, "one", &load(&dir.0, ONE), base(false)).unwrap();
        let stored = bases(&cache);
        assert_eq!((one.hits, stored.len()), (0, 4));

        // Neither namesake has a base, nor has a crate that can name one.
        let taken = load(&dir.0, &[OTHER, ("std", NAMESAKE)]);
        assert_eq!(nameable(&taken), [true, true, false, false, false]);
        let own = write(&cache, "taken", &taken, base(true)).unwrap();
        assert_eq!(own.hits, 2);
        assert_eq!(own.commit.segments[..3], one.commit.segments[..3]);

        let alone = write(&cache, "alone", &load(&dir.0, &[OTHER, ("pkg", LIB)]), base(true)).unwrap();
        let both = write(&cache, "both", &load(&dir.0, &[OTHER, ("pkg", LIB), ("pkg", NAMESAKE)]), base(true)).unwrap();
        assert_eq!((alone.hits, both.hits), (3, 4));
        assert_eq!(both.commit.segments[..5], alone.commit.segments[..]);
        assert!(bases(&cache).is_superset(&stored));
    }

    #[test]
    fn a_later_app_reuses_the_std_base_and_writes_the_same_generation() {
        isolated_test!(a_later_app_reuses_the_std_base_and_writes_the_same_generation);
        let dir = Scratch::new("base-reuse");
        note(&dir.0, "note");
        let (cache, cold) = (dir.0.join("db"), dir.0.join("cold"));
        let base = |verify| Some(StdBase::new(&cache, verify));
        let one = load(&dir.0, ONE);
        assert_eq!(write(&cache, "one", &one, base(false)).unwrap().hits, 0);
        let stored = &base_of(&cache, &one, 1);
        let manifest = fs::read(stored).unwrap();
        let expected = write(&cold, "two", &load(&dir.0, TWO), None).unwrap();
        assert!(bases(&cold).is_empty());

        let same = |w: &Written| assert!(w.root == expected.root && w.commit.segments == expected.commit.segments);
        let warm = write(&cache, "two", &load(&dir.0, TWO), base(false)).unwrap();
        assert_eq!(warm.reused, 3);
        same(&warm);
        let all = segments(&cache);
        for (name, bytes) in segments(&cold) { assert_eq!(all[&name], bytes); }
        let checked = write(&cache, "two", &load(&dir.0, TWO), base(true)).unwrap();
        assert_eq!((checked.hits, checked.reused), (5, 0));
        same(&checked);

        // A hit states nothing of std again, so it cannot see a name changed in memory.
        // Verification can.
        let mut renamed = load(&dir.0, TWO);
        let [heap, made] = ["Heap", "Made"].map(|name| find(&renamed.0, name));
        renamed.0.defs[heap.0 as usize].name = renamed.0.def(made).name;
        same(&write(&cache, "two", &renamed, base(false)).unwrap());
        assert_eq!(write(&cache, "two", &renamed, base(true)).err(), Some(Error::Corrupt("crate base differs")));

        // Whatever is missing or damaged costs a cold write, which repairs it.
        let std = cache.join("segments").join(format!("{}.meta", store::hex(expected.commit.segments[1].digest)));
        let whole = fs::read(&std).unwrap();
        let mut flipped = whole.clone();
        *flipped.last_mut().unwrap() ^= 1;
        let damages: [&dyn Fn(); 5] = [
            &|| fs::remove_file(stored).unwrap(),
            &|| fs::write(stored, &manifest[..manifest.len() / 2]).unwrap(),
            &|| fs::remove_file(&std).unwrap(),
            &|| { let _ = fs::remove_file(&std); fs::write(&std, &flipped).unwrap() },
            &|| { let _ = fs::remove_file(&std); fs::write(&std, &whole[..9]).unwrap() },
        ];
        for (i, damage) in damages.iter().enumerate() {
            damage();
            let repaired = write(&cache, "two", &load(&dir.0, TWO), base(false)).unwrap();
            assert_eq!(repaired.reused, 4, "damage {i}");
            same(&repaired);
            assert_eq!((fs::read(stored).unwrap(), fs::read(&std).unwrap()), (manifest.clone(), whole.clone()), "damage {i}");
            assert_eq!(write(&cache, "two", &load(&dir.0, TWO), base(false)).unwrap().reused, 5, "damage {i}");
        }

        // An input a std constant reads is part of the base.
        note(&dir.0, "changed");
        let changed = write(&cache, "two", &load(&dir.0, TWO), base(false)).unwrap();
        assert!(changed.reused == 2 && changed.root != expected.root);
        assert_eq!(write(&cache, "two", &load(&dir.0, TWO), base(false)).unwrap().reused, 5);
    }

    /// Every write states a changed crate and those that can name it, takes the others from
    /// their bases, and selects the bytes of a write without any base.
    #[test]
    fn an_edit_states_its_crate_and_the_dependent_ones_again() {
        isolated_test!(an_edit_states_its_crate_and_the_dependent_ones_again);
        let dir = Scratch::new("base-edit");
        note(&dir.0, "note");
        let (cache, cold) = (dir.0.join("db"), dir.0.join("cold"));
        const LOW: &str = "pub struct Low(pub u8); pub fn low(x: Low) -> u8 { x.0 }";
        const MID: &str = "pub type Same = low::Low; pub fn mid() -> [low::Low; 2] { loop {} } impl std::Tr for Same { type Out = low::Low; fn get(&self) -> [u8; 3] { [0; 3] } }";
        const SIDE: &str = "// std only\npub struct Side; impl Side { pub fn id(&self) -> std::Os { loop {} } }";
        const APP: &str = "pub struct App(pub low::Low); pub fn main() {}";
        let mut before = None;
        let mut step = |what: &str, low: &str, mid: &str, app: &str, reused: usize| {
            let crates = [("low", low), ("mid", mid), ("side", SIDE), ("app", app)];
            let expected = write(&cold, "app", &load(&dir.0, &crates), None).unwrap();
            let own = write(&cache, "app", &load(&dir.0, &crates), Some(StdBase::new(&cache, false))).unwrap();
            assert_eq!(own.reused, reused, "{what}");
            assert!(own.root == expected.root && own.commit.segments == expected.commit.segments, "{what}");
            let checked = write(&cache, "app", &load(&dir.0, &crates), Some(StdBase::new(&cache, true))).unwrap();
            assert!(checked.hits == 7 && checked.reused == 0 && checked.root == expected.root, "{what}");
            before.replace(own.commit.segments)
        };
        step("first", LOW, MID, APP, 0);
        step("unchanged", LOW, MID, APP, 7);
        step("the app", LOW, MID, "pub struct App(pub low::Low); pub fn main() { let _ = 1; }", 6);
        // The numbers of every later crate move.
        step("an added item", LOW, &format!("{MID} pub struct More;"), APP, 4);
        step("without it", LOW, MID, APP, 7);
        // `mid` names an array of `Low`, whose own text stays as it was.
        let changed = LOW.replace("Low(pub u8)", "Low(pub u16)").replace("-> u8", "-> u16");
        let old = step("an upstream type", &changed, MID, APP, 4).unwrap();
        let new = step("unchanged after it", &changed, MID, APP, 7).unwrap();
        for k in 0..7 { assert_eq!(old[k] == new[k], k < 3 || k == 5, "crate {k}"); }
        // Going back finds the bases of before.
        step("the first again", LOW, MID, APP, 7);
        // A damaged segment costs only its own crate a new statement.
        let app = load(&dir.0, &[("low", LOW), ("mid", MID), ("side", SIDE), ("app", APP)]);
        let base: BaseCrate = codec::decode(BASE_MAGIC, &fs::read(base_of(&cache, &app, 4)).unwrap()).unwrap();
        let segment = cache.join("segments").join(format!("{}.meta", store::hex(base.segment.digest)));
        let whole = fs::read(&segment).unwrap();
        fs::remove_file(&segment).unwrap();
        fs::write(&segment, &whole[..whole.len() - 1]).unwrap();
        step("a damaged segment", LOW, MID, APP, 6);
        assert_eq!(fs::read(&segment).unwrap(), whole);
    }

    #[test]
    fn an_opened_std_body_or_an_own_store_keeps_out_of_the_base() {
        isolated_test!(an_opened_std_body_or_an_own_store_keeps_out_of_the_base);
        crate::parser::LAZY_AUTO.store(true, std::sync::atomic::Ordering::Relaxed);
        let dir = Scratch::new("base-own");
        note(&dir.0, "note");
        let cache = dir.0.join("db");
        let base = || Some(StdBase::new(&cache, false));
        let opened = load(&dir.0, ONE);
        let body = find(&opened.0, "lazy");
        assert!(opened.0.fn_is_lazy(body) && !opened.0.body_defs_of(body).defs.is_empty());
        let write_opened = |hits: usize| { let w = write(&cache, "opened", &opened, base()).unwrap(); assert_eq!(w.hits, hits); w.commit.segments[0] };
        let own = write_opened(0);
        assert!(bases(&cache).len() == 3 && !base_of(&cache, &opened, 0).exists());
        let closed = write(&cache, "one", &load(&dir.0, ONE), base()).unwrap();
        assert_ne!(closed.commit.segments[0], own);
        let cold = write(&dir.0.join("cold"), "one", &load(&dir.0, ONE), None).unwrap();
        assert!(closed.reused == 3 && closed.root == cold.root);
        assert_eq!((bases(&cache).len(), write_opened(3)), (4, own));

        // An embedded image's store holds every segment itself.
        let (p, t) = load(&dir.0, ONE);
        settle_declarations(&p, &t);
        let seal = crate::cache::pool_pack::tests::seal(1);
        let fence = SourceFence { sequence: 3, seal: seal.source_seal };
        let image = dir.0.join("image");
        let store = SealedStore::new(DirectoryStore::new(&image, Arc::new(RwLock::new(fence))), seal, fence);
        let recipe = AppRecipe::of_program(&p, &GraphFacts { root: 3, ..GraphFacts::default() }).unwrap();
        let commit = super::super::write_generation(&store, &p, &t, recipe).unwrap();
        assert_eq!(commit.segments, closed.commit.segments);
        for segment in commit.segments { assert!(image.join(store::hex(segment.digest) + ".meta").is_file() && store.read_segment(segment).is_ok()); }
        assert!(!image.join("base").exists());
    }
}
