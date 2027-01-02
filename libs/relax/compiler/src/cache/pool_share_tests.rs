//! What two release apps of one target share, and what they must not.
//!
//! Each app is a graph of real crates recorded by [`MakepadOsTarget::prepare_target_pool`]. Two apps
//! hold one crate by building the same file with the same features and dependencies.

use super::pool_app::ReleaseArchive;
use super::pool_index::MappedImage;
use super::pool_pack as pack;
use super::pool_publish::{self, PoolPublisher, PublishRequest};
use super::pool_desktop::DesktopPool;
use super::pool_runtime::PoolGenerationLease;
use crate::codegen_id::{self, TargetKeyOverride};
use crate::jit::cache_target::{MakepadOsTarget, TargetFacts, TargetPool, TestCrate};
use crate::jit::pool_demand::{prepare_prelink, prepare_prelink_with_cohort, ClosedReach, PrelinkOrder};
use crate::jit::pool_link::{launch_archive, launch_paged, PoolHost, PoolLinkOutcome, PoolLinkRequest};
use crate::jit::PoolDemandRequest;
use relax_pool_wire::image::{check_image, SliceSource};
use relax_pool_wire::record::StampedFnRecord;
use relax_pool_wire::v3::{self, Body, Cursor, FnPlace, Section};
use relax_pool_wire::{recipe::AppSeal, Digest32 as Id, NeverCancel, PoolFile, PoolFileKind, PoolLease as _, PoolReader, SourceFence};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{atomic::Ordering, Arc, Mutex, RwLock};

struct Bench {
    dir: PathBuf,
    target: MakepadOsTarget,
    old: Option<TargetKeyOverride>,
}

/// One function's identity. The object is a digest of the whole record.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Row { sym: Id, family: Id, cert: Id, object: Id }

type Rows = BTreeMap<String, Row>;

struct Recorded { seal: AppSeal, session: Arc<crate::Session>, pool: TargetPool }

impl Recorded {
    fn rows(&self) -> Rows {
        let names: BTreeMap<Id, &str> = self.pool.startup_names().unwrap().into_iter().map(|(name, sym)| (sym, name)).collect();
        self.pool.functions.iter().map(|f| {
            let body = StampedFnRecord::decode_hot(&f.bytes).unwrap().body;
            (names[&f.sym].to_string(), Row { sym: f.sym, family: body.fn_code_key, cert: body.cert_digest, object: body.object_id })
        }).collect()
    }
}

/// The rows of the functions `krate` declares.
fn of(rows: &Rows, krate: &str) -> Rows {
    let own: Rows = rows.iter().filter(|(name, _)| name.starts_with(&format!("{krate}::"))).map(|(n, r)| (n.clone(), *r)).collect();
    assert!(!own.is_empty(), "{krate}: {:?}", rows.keys());
    own
}

fn families(rows: &Rows) -> BTreeSet<Id> { rows.values().map(|r| r.family).collect() }

impl Bench {
    fn new(name: &str) -> Self {
        crate::borrowck::lazy::disable_gandalf();
        let target = if cfg!(target_arch = "x86_64") { MakepadOsTarget::X86_64 } else { MakepadOsTarget::Arm64Llsc };
        Bench { dir: std::env::temp_dir().join(format!("relax-pool-share-{name}-{}", std::process::id())), target, old: None }
    }

    /// The app of the last crate.
    fn record(&mut self, crates: &[TestCrate]) -> Recorded {
        let mut graph = self.target.test_crates(&self.dir, crates, |_| {});
        let session = graph.unit.session.clone();
        let keys = TargetKeyOverride::for_prewarm(&session, self.target, 11, 12).unwrap();
        let old = codegen_id::set_target_key_override(Some(keys));
        if self.old.is_none() { self.old = old; }
        let app = crates.last().unwrap().name;
        let mut seal = self.target.test_seal();
        seal.key.profile_digest = pool_publish::release_profile();
        seal.key.app_id_digest = pack::digest(app.as_bytes());
        let facts = crate::codedb::GraphFacts { root: crates.len() as u32 - 1, ..Default::default() };
        let pool = self.target.prepare_target_pool(&mut graph, &facts, self.dir.join("rows"), seal, &Default::default(), &[]).unwrap();
        Recorded { seal, session, pool }
    }

    fn store(&self, name: &str) -> Arc<PoolPublisher<DesktopPool>> {
        crate::store::desktop_pool(&self.dir.join(name)).unwrap()
    }

    /// Links `seal`'s app from the pool's current generation, or from an archive of it.
    fn launch(&self, store: &Arc<PoolPublisher<DesktopPool>>, from: Option<&Arc<ReleaseArchive>>, seal: &AppSeal, session: &Arc<crate::Session>) -> PoolLinkOutcome {
        self.launch_by(store, from, seal, session, None)
    }

    /// As [`Bench::launch`], offered `slabs`.
    fn launch_by(&self, store: &Arc<PoolPublisher<DesktopPool>>, from: Option<&Arc<ReleaseArchive>>, seal: &AppSeal, session: &Arc<crate::Session>,
        slabs: Option<&crate::jit::SlabOffer>) -> PoolLinkOutcome {
        self.try_launch(store, from, seal, session, slabs, &NeverCancel, |why| panic!("the slabs failed: {why}")).unwrap()
    }

    /// As [`Bench::launch_by`]. `failed` hears why slabs that had places in the Unit did not serve.
    fn try_launch(&self, store: &Arc<PoolPublisher<DesktopPool>>, from: Option<&Arc<ReleaseArchive>>, seal: &AppSeal, session: &Arc<crate::Session>,
        slabs: Option<&crate::jit::SlabOffer>, cancel: &(dyn relax_pool_wire::Cancel + Sync), failed: impl FnOnce(&str)) -> Result<PoolLinkOutcome, crate::jit::pool_link::PoolLinkError> {
        let abi = codegen_id::pool_abi().0;
        let facts = Arc::new(TargetFacts::new(seal, abi).unwrap());
        let abi_flags = self.target.pool_features();
        let host = PoolHost::for_receiver(seal, abi, abi_flags, &[]).unwrap();
        let source = SourceFence { sequence: store.source_sequence(), seal: seal.source_seal };
        let req = PoolLinkRequest { session, seal: *seal, source, current: Arc::new(RwLock::new(source)), dispatch_abi: abi,
            routes_allocator: false, host: &host, facts: &*facts, callbacks: &[], workers: 2, cancel, slabs };
        let demand = || PoolDemandRequest { facts: facts.clone(), abi_flags, reach: ClosedReach::default(), cancel: Arc::default() };
        let mut out = crate::jit::pool_link::by_slabs(&req, || match from {
            Some(archive) => launch_archive(archive, &req, demand(), || Ok(()), || true),
            None => launch_paged(&PoolGenerationLease::pin(store.clone()).unwrap().unwrap(), &req, demand(), || Ok(())),
        }, failed)?.0;
        out.unit.retired = true;
        Ok(out)
    }

    fn end(self) {
        codegen_id::set_target_key_override(self.old);
        std::fs::remove_dir_all(self.dir).unwrap();
    }
}

/// Runs the app's `main`, which takes nothing and returns a word.
fn call(run: &mut PoolLinkOutcome) -> u64 {
    let main = run.main;
    let unit = &mut *run.unit as *mut crate::jit::Unit;
    // SAFETY: the unit stays where it is through the call, and `main` has this type.
    unsafe {
        let entry = (*unit).entry(main);
        crate::jit::set_runtime_unit(unit);
        crate::domain::enter((*unit).syms.dom0());
        let value = std::mem::transmute::<usize, unsafe extern "C" fn() -> u64>(entry as usize)();
        crate::jit::clear_runtime_unit_for_test(unit);
        value
    }
}

struct Held(Vec<u8>);
impl AsRef<[u8]> for Held { fn as_ref(&self) -> &[u8] { &self.0 } }
impl relax_pool_wire::MappedBytes for Held {}

fn open(bytes: Vec<u8>) -> Arc<ReleaseArchive> { ReleaseArchive::open(Arc::new(Held(bytes)), None).unwrap() }

/// Publishes `app`, then reads its rows back through the wire's own check.
fn publish(store: &Arc<PoolPublisher<DesktopPool>>, app: Recorded) {
    let source = SourceFence { sequence: store.source_sequence(), seal: app.seal.source_seal };
    app.pool.publish(store, PublishRequest { source, overlay_gen: 0, attempts: 1, cancel: &NeverCancel }).unwrap();
}

/// The app's rows, and the objects its own packs store.
fn stored(store: &Arc<PoolPublisher<DesktopPool>>, seal: &AppSeal) -> (Rows, BTreeSet<Id>) {
    let pin = PoolGenerationLease::pin(store.clone()).unwrap().unwrap();
    let page = pin.desktop_pages(seal.key.app_id_digest).unwrap()[0];
    let map = pin.map_file(&pin, PoolFile { kind: PoolFileKind::Index, id: page.file }).unwrap().unwrap();
    let bytes = map.as_ref().as_ref();
    check_image(bytes, Some(&page), &mut SliceSource(bytes), &pack::WireSha, &NeverCancel).unwrap();
    let image = MappedImage::open(&map, &page).unwrap();
    let mut own = BTreeSet::new();
    let rows = (0..image.total_syms()).map(|i| {
        let row = image.row(i).unwrap();
        if image.meta(i).unwrap().shared_len == 0 { own.insert(row.object_id); }
        (image.name(&row).unwrap().into_owned(), Row { sym: row.sym, family: row.family, cert: row.cert_digest, object: row.object_id })
    }).collect();
    (rows, own)
}

const PURE: &str = "#![no_std]
    #[inline(always)] pub fn copied(v: u64) -> u64 { v ^ 0x20 }
    #[inline(never)] pub fn mix(v: u64) -> u64 { copied(v) ^ 0x100 }";
const SHARED: &str = "#![no_std]
    #[inline(never)] pub fn wide(v: u64) -> u64 { if cfg!(feature = \"wide\") { v ^ 0x70000 } else { v ^ 0x10000 } }
    #[inline(never)] pub fn plain(v: u64) -> u64 { pure::mix(v) ^ 0x200 }";
const FIRST: &str = "#![no_std] pub extern \"C\" fn main() -> u64 { pure::mix(1) ^ shared::wide(2) ^ shared::plain(3) }";
const SECOND: &str = "#![no_std]
    #[inline(never)] fn own(v: u64) -> u64 { v ^ 0x1000 }
    pub extern \"C\" fn main() -> u64 { own(shared::plain(3)) ^ pure::mix(1) ^ shared::wide(2) }";

/// The target walk emits the native Linux TLS layout, and a runtime binds the key of its domains
/// only there.
const NATIVE_TLS: bool = cfg!(all(target_os = "linux", not(relax)));

/// `app` over `shared` over `pure`.
fn app<'a>(pure: &'a str, shared: &'a str, features: &'a [&'a str], name: &'a str, text: &'a str) -> [TestCrate<'a>; 3] {
    [TestCrate { name: "pure", text: pure, features: &[], deps: &[] },
        TestCrate { name: "shared", text: shared, features, deps: &[0] },
        TestCrate { name, text, features: &[], deps: &[0, 1] }]
}

#[test]
fn release_apps_share_exactly_what_they_build_alike() {
    isolated_test!(release_apps_share_exactly_what_they_build_alike);
    let mut bench = Bench::new("crates");
    let first = bench.record(&app(PURE, SHARED, &[], "first", FIRST)).rows();
    let mut second = |pure: &str, shared: &str, features: &[&str]| bench.record(&app(pure, shared, features, "second", SECOND)).rows();
    let apart = |other: &Rows, krate: &str| {
        let (a, b) = (of(&first, krate), of(other, krate));
        assert!(a.iter().all(|(name, row)| b[name].sym == row.sym), "the same functions");
        assert!(families(&a).is_disjoint(&families(other)) && families(&b).is_disjoint(&families(&first)), "{krate} is shared");
    };
    // Another app: every record of the crates both hold is the same bytes, and nothing else is.
    let same = second(PURE, SHARED, &[]);
    for krate in ["pure", "shared"] { assert_eq!(of(&first, krate), of(&same, krate)); }
    assert!(families(&of(&first, "first")).is_disjoint(&families(&same)));
    assert!(families(&of(&same, "second")).is_disjoint(&families(&first)));
    // A feature reaches the whole crate that has it, also the functions that do not read it.
    let wide = second(PURE, SHARED, &["wide"]);
    assert_eq!(of(&first, "pure"), of(&wide, "pure"));
    apart(&wide, "shared");
    assert_ne!(of(&first, "shared")["shared::wide"].object, of(&wide, "shared")["shared::wide"].object);
    // Another body in a dependency reaches the functions that read it, and no others.
    let only = |other: &Rows, edited: &[&str]| for krate in ["pure", "shared"] {
        for (name, row) in of(&first, krate) {
            let new = other[&name];
            assert_eq!(row.sym, new.sym, "{name}");
            assert_eq!([row.cert == new.cert, row.object == new.object], [!edited.contains(&&*name); 2], "{name} after an edit read by {edited:?}");
        }
    };
    only(&second(PURE, &SHARED.replace("0x200", "0x400"), &[]), &["shared::plain"]);
    // `mix` holds a copy of the edited body, `plain` only calls it.
    only(&second(&PURE.replace("0x20 ", "0x40 "), SHARED, &[]), &["pure::copied", "pure::mix"]);
    // An item more is another version of the crate for all that can see it.
    let newer = second(PURE, &format!("{SHARED} pub struct New;"), &[]);
    assert_eq!(of(&first, "pure"), of(&newer, "pure"));
    apart(&newer, "shared");
    bench.end();
}

#[test]
fn a_global_allocator_splits_only_the_bodies_that_reach_it() {
    isolated_test!(a_global_allocator_splits_only_the_bodies_that_reach_it);
    let main = "pub extern \"C\" fn main() -> u64 { core::heap::alloc(core::heap::round(3)) }";
    let heap = |mask: &str| format!("#![no_std]
        struct Heap;
        impl core::heap::Take for Heap {{ fn take(&self, size: u64) -> u64 {{ size ^ {mask} }} }}
        #[global_allocator] static HEAP: Heap = Heap;
        {main}");
    let plain = format!("#![no_std] {main}");
    let mut bench = Bench::new("allocator");
    let mut rows = |name: &str, text: &str| bench.record(&[TestCrate { name: "core", text: HEAP, features: &[], deps: &[] },
        TestCrate { name, text, features: &[], deps: &[0] }]).rows();
    let apps = [rows("plain", &plain), rows("other_plain", &plain), rows("heap", &heap("2")), rows("other_heap", &heap("4"))];
    let alloc = apps.each_ref().map(|rows| rows["core::heap::alloc"]);
    let round = apps.each_ref().map(|rows| rows["core::heap::round"]);
    assert!(round.iter().all(|row| *row == round[0]), "a body that allocates nothing");
    assert_eq!(alloc[0], alloc[1], "both use the default allocator");
    // The function is the same one; what it was compiled against is not.
    let certs: BTreeSet<_> = alloc.iter().map(|row| row.cert).collect();
    let objects: BTreeSet<_> = alloc.iter().map(|row| row.object).collect();
    assert_eq!((certs.len(), objects.len()), (3, 3), "{alloc:?}");
    bench.end();
}

#[test]
fn a_shared_crates_statics_and_thread_locals_stay_each_apps_own() {
    isolated_test!(a_shared_crates_statics_and_thread_locals_stay_each_apps_own);
    let tls = NATIVE_TLS;
    let local = |text| if tls { text } else { "" };
    let counter = format!("#![no_std] #![feature(thread_local)]
        pub static mut HITS: u64 = 3;
        #[inline(never)] pub fn bump() -> u64 {{ unsafe {{ HITS = HITS + 1; HITS }} }}
        #[inline(never)] pub fn pure(v: u64) -> u64 {{ v ^ 0 }}
        {}", local("#[thread_local] pub static mut LOCAL: u64 = 0x70;
        #[inline(never)] pub fn touch() -> u64 { unsafe { LOCAL = LOCAL + 0x10; LOCAL } }"));
    let first = format!("#![no_std]
        static mut OWN: u64 = 0x1000;
        pub extern \"C\" fn main() -> u64 {{ unsafe {{ counter::pure(counter::bump()) + OWN {} }} }}", local("+ counter::touch()"));
    // Its own storage comes ahead of the shared crate's.
    let second = format!("#![no_std] #![feature(thread_local)]
        static mut AHEAD: u64 = 0x20000;
        {}
        pub extern \"C\" fn main() -> u64 {{ unsafe {{ AHEAD {} + counter::pure(counter::bump()) {} }} }}",
        local("#[thread_local] static mut EARLY: u64 = 0x300000;"), local("+ EARLY"), local("+ counter::touch()"));
    let mut bench = Bench::new("statics");
    let mut record = |name: &str, text: &str| bench.record(&[TestCrate { name: "counter", text: &counter, features: &[], deps: &[] },
        TestCrate { name, text, features: &[], deps: &[0] }]);
    let apps = [record("first", &first), record("second", &second)];
    let [a, b] = apps.each_ref().map(Recorded::rows);
    assert_eq!(a["counter::pure"], b["counter::pure"]);
    for name in ["counter::bump", "counter::touch"].into_iter().take(1 + tls as usize) {
        assert_eq!(a[name].family, b[name].family);
        assert!(a[name].cert != b[name].cert && a[name].object != b[name].object, "{name} names the app's own storage");
    }
    if !tls { return bench.end(); }
    let launched = apps.map(|app| (app.seal, app.session.clone(), publish(&bench.store("pool"), app)));
    let store = bench.store("pool");
    let (bytes, _) = archive(&store);
    let archive = open(bytes);
    // Both apps live at once, whichever file they are linked from.
    for from in [None, Some(&archive)] {
        let mut runs = launched.each_ref().map(|(seal, session, ())| bench.launch(&store, from, seal, session));
        let expected = |app: usize, n: u64| [0x1000, 0x320000][app] + 3 + n + 0x70 + 0x10 * n;
        for (app, n) in [(0, 1), (0, 2), (1, 1), (0, 3), (1, 2)] { assert_eq!(call(&mut runs[app]), expected(app, n), "app {app}, call {n}"); }
    }
    assert_eq!(archive.line_reads.load(Ordering::Relaxed), 0);
    bench.end();
}

/// The logical crate of the function `sym` in `seal`'s app.
fn crate_of(archive: &Arc<ReleaseArchive>, seal: &AppSeal, facts: &TargetFacts, sym: &Id) -> Id {
    let (app, _) = super::pool_app::ArchiveApp::open(archive, seal, facts.environment, 1).unwrap().unwrap();
    let arena = app.arena().unwrap();
    arena.krate(arena.lookup(sym).unwrap())
}

const COUNTER: &str = "#![no_std] #![feature(thread_local)]
    pub static mut HITS: u64 = 3;
    static STEPS: [fn(u64) -> u64; 2] = [pure, twice];
    #[inline(never)] pub fn bump() -> u64 { unsafe { HITS = HITS + 1; HITS } }
    #[inline(never)] pub fn pure(v: u64) -> u64 { v ^ 0 }
    #[inline(never)] pub fn twice(v: u64) -> u64 { v * 2 }
    #[inline(never)] pub fn step(i: usize, v: u64) -> u64 { STEPS[i & 1](v) }";

/// As a release installs them: slabs built from the finished archive. The apps launch at once,
/// each with its own offer, and run beside one another with the thread-locals' places both have.
#[test]
fn an_archives_apps_run_from_their_slabs_beside_one_another() {
    isolated_test!(an_archives_apps_run_from_their_slabs_beside_one_another);
    use crate::jit::{self, slab_load::runs_slabs, SlabOffer};
    use pool_publish::slab_build;
    // The archive's code finds its thread's block as MakepadOS does, which only a Linux process has.
    if !NATIVE_TLS || crate::os::mem::seal_kind() == crate::os::mem::Seal::None { return; }
    let block = jit::cache_target::slab_tls().unwrap();
    crate::run::VERBOSE.store(true, Ordering::Relaxed);
    let counter = format!("{COUNTER}
    #[thread_local] pub static mut LOCAL: u64 = 0x70;
    #[inline(never)] pub fn touch() -> u64 {{ unsafe {{ LOCAL = LOCAL + 0x10; LOCAL }} }}");
    let first = "#![no_std]
        static mut OWN: u64 = 0x1000;
        pub extern \"C\" fn main() -> u64 { unsafe { counter::step(0, counter::bump()) + OWN + counter::touch() } }";
    let second = "#![no_std] #![feature(thread_local)]
        static mut AHEAD: u64 = 0x20000;
        #[thread_local] static mut EARLY: u64 = 0x300000;
        pub extern \"C\" fn main() -> u64 { unsafe { AHEAD + EARLY + counter::step(1, counter::bump()) + counter::touch() } }";
    // The n-th call of the app's run, and the m-th on its thread.
    let expected = |app: usize, n: u64, m: u64| [0x1000 + 3 + n, 0x320000 + 2 * (3 + n)][app] + 0x70 + 0x10 * m;
    let mut bench = Bench::new("archive-slabs");
    let mut record = |name: &str, text: &str| bench.record(&[TestCrate { name: "counter", text: &counter, features: &[], deps: &[] },
        TestCrate { name, text, features: &[], deps: &[0] }]);
    let apps = [record("first", first), record("second", second)];
    let pure = apps[0].rows()["counter::pure"].sym;
    let store = bench.store("pool");
    let apps = apps.map(|app| (app.seal, app.session.clone(), publish(&store, app)));
    let archive = open(archive(&store).0);
    let dir = bench.dir.join("slabs");
    let build = || apps.each_ref().map(|(seal, ..)| {
        let facts = TargetFacts::new(seal, codegen_id::pool_abi().0).unwrap();
        let immutable = [crate_of(&archive, seal, &facts, &pure)].into_iter().collect();
        slab_build::archive_slabs(&archive, seal, &facts, &immutable, (block, None), &dir, 2, &NeverCancel).unwrap().unwrap()
    });
    for report in build() { assert!(!report.reused && report.slabs[0].functions >= 3 && report.slabs[1].functions >= 1, "{report:?}"); }
    assert!(build().iter().all(|r| r.reused), "the same archive gives the same slabs");

    let offer = |app: usize| SlabOffer::of_dir(&dir, &apps[app].0);
    let launch = |app: usize, from, offer: Option<SlabOffer>| bench.launch_by(&store, from, &apps[app].0, &apps[app].1, offer.as_ref());
    struct Moved(PoolLinkOutcome);
    // SAFETY: the thread that linked it is joined before anything else has it.
    unsafe impl Send for Moved {}
    for round in 0..2 {
        let mut runs = std::thread::scope(|s| {
            let offers = [offer(0), offer(1)];
            let launch = &launch;
            let archive = &archive;
            let mut app = 0..;
            let jobs = offers.map(|offer| { let app = app.next().unwrap(); s.spawn(move || Moved(launch(app, Some(archive), offer))) });
            jobs.map(|job| job.join().unwrap().0)
        });
        assert!(runs.iter().all(|r| runs_slabs(&r.unit)), "round {round}");
        // One of the first two has its thread-locals in the block of every thread. Its places there
        // stay taken when it is gone, so each later domain has a layout of its own.
        assert_eq!(runs.iter().filter(|r| r.unit.tls_layout.is_some()).count(), 1 + round, "round {round}");
        for (app, n) in [(0, 1), (0, 2), (1, 1), (0, 3), (1, 2)] { assert_eq!(call(&mut runs[app]), expected(app, n, n), "app {app}, call {n}"); }
        // Another thread has thread-locals of its own, in each domain.
        let mut moved = runs.map(Moved);
        std::thread::scope(|s| {
            let moved = &mut moved;
            s.spawn(move || {
                let [Moved(a), Moved(b)] = moved;
                assert_eq!([call(a), call(b), call(a), call(b)], [expected(0, 4, 1), expected(1, 3, 1), expected(0, 5, 2), expected(1, 4, 2)]);
            }).join().unwrap();
        });
        let mut runs = moved.map(|m| m.0);
        assert_eq!([call(&mut runs[1]), call(&mut runs[0])], [expected(1, 5, 3), expected(0, 6, 4)]);

        // A third domain, of code that one of the two runs already.
        let mut again = launch(0, Some(&archive), offer(0));
        assert!(runs_slabs(&again.unit) && again.unit.tls_layout.is_some());
        assert_eq!([call(&mut again), call(&mut runs[0]), call(&mut again)], [expected(0, 1, 1), expected(0, 7, 5), expected(0, 2, 2)]);

        // Calls from one domain into another, and back into the first, find each its own block.
        let [a, b, c] = [&runs[0], &runs[1], &again].map(|r| r.unit.syms.dom0());
        let in_domain = |base: u64| { let was = jit::enter_tls(base); let block = jit::tls_block_if_any(); assert_eq!(jit::enter_tls(was), base); block };
        let blocks = [a, b, c].map(in_domain);
        assert_eq!(BTreeSet::from(blocks).len(), 3);
        let host = jit::enter_tls(a);
        for (enter, was, block) in [(b, a, 1), (a, b, 0), (c, a, 2), (b, c, 1)] {
            assert_eq!((jit::enter_tls(enter), jit::tls_block_if_any()), (was, blocks[block]));
        }
        for (back, was, block) in [(c, b, 2), (a, c, 0), (b, a, 1), (a, b, 0)] {
            assert_eq!((jit::enter_tls(back), jit::tls_block_if_any()), (was, blocks[block]));
        }
        assert_eq!(jit::enter_tls(host), a);
        assert_eq!(call(&mut runs[1]), expected(1, 6, 4));
    }

    // Beside the pool's own image they are another image's: that launch links.
    let mut linked = launch(0, None, offer(0));
    assert!(!runs_slabs(&linked.unit));
    assert_eq!(call(&mut linked), expected(0, 1, 1));
    bench.end();
}

/// Whatever is wrong with an app's slabs, the archive they were made from starts it. What the launch
/// from slabs had is gone by then: its Unit, its places in the threads' block, its files' mappings.
#[test]
fn an_archive_starts_the_app_whose_slabs_fail_it() {
    isolated_test!(an_archive_starts_the_app_whose_slabs_fail_it);
    use crate::jit::{self, pool_link::PoolLinkError, slab_load::{self, runs_slabs}, SlabOffer};
    use pool_publish::slab_build::{self, Launch};
    use relax_pool_wire::slab::{SlabSegment, SlabView};
    if !NATIVE_TLS || crate::os::mem::seal_kind() == crate::os::mem::Seal::None { return; }
    let counter = format!("{COUNTER}
    #[thread_local] pub static mut LOCAL: u64 = 0x70;
    #[inline(never)] pub fn touch() -> u64 {{ unsafe {{ LOCAL = LOCAL + 0x10; LOCAL }} }}
    #[inline(never)] pub fn rest() -> u64 {{ unsafe {{ (LOCAL as f64 % 16.0) as u64 }} }}");
    let main = "#![no_std] pub extern \"C\" fn main() -> u64 { counter::step(0, counter::bump()) + counter::touch() + counter::rest() }";
    let expected = |n: u64, m: u64| 3 + n + 0x70 + 0x10 * m;
    let mut bench = Bench::new("slabs-fail");
    let app = bench.record(&[TestCrate { name: "counter", text: &counter, features: &[], deps: &[] }, TestCrate { name: "app", text: main, features: &[], deps: &[0] }]);
    let pure = app.rows()["counter::pure"].sym;
    let (seal, session, store) = (app.seal, app.session.clone(), bench.store("pool"));
    publish(&store, app);
    let archive = open(archive(&store).0);
    let dir = bench.dir.join("slabs");
    let facts = TargetFacts::new(&seal, codegen_id::pool_abi().0).unwrap();
    let immutable = [crate_of(&archive, &seal, &facts, &pure)].into_iter().collect();
    slab_build::archive_slabs(&archive, &seal, &facts, &immutable, (jit::cache_target::slab_tls().unwrap(), None), &dir, 2, &NeverCancel).unwrap().unwrap();

    let launch = |cancel: &(dyn relax_pool_wire::Cancel + Sync)| {
        let mut why = None;
        let offer = SlabOffer::of_dir(&dir, &seal);
        let out = bench.try_launch(&store, Some(&archive), &seal, &session, offer.as_ref(), cancel, |w| why = Some(w.to_string()));
        (out, why)
    };
    let mapped = || std::fs::read_to_string("/proc/self/maps").unwrap();
    // How many mappings `n` more launches leave. A Unit that ends leaves its addresses reserved, with slabs or without.
    let left = |n: usize, launch: &dyn Fn()| {
        let before = mapped().lines().count();
        for _ in 0..n { launch(); }
        mapped().lines().count().saturating_sub(before)
    };
    let gone = || assert!(slab_load::live() == 0 && !mapped().contains(dir.to_str().unwrap()));

    // A launch stopped once its slabs are in place: nothing else starts, and nothing of it stays.
    struct Failed;
    impl relax_pool_wire::Cancel for Failed { fn cancelled(&self) -> bool { slab_load::FAIL_LOAD.load(Ordering::Acquire) == 2 } }
    let stopped = || {
        slab_load::FAIL_LOAD.store(1, Ordering::Release);
        let (out, why) = launch(&Failed);
        assert!(matches!(out.map(|_| ()), Err(PoolLinkError::Cancelled)) && why.is_none());
        gone();
    };
    for _ in 0..3 { stopped(); }
    slab_load::FAIL_LOAD.store(0, Ordering::Release);

    // The next one has the places in the threads' block that those gave back.
    let (out, why) = launch(&NeverCancel);
    let mut shared = out.unwrap();
    assert_eq!((runs_slabs(&shared.unit), shared.unit.tls_layout.is_none(), why), (true, true, None));
    assert!(slab_load::live() == 1 && !mapped().contains(dir.to_str().unwrap()), "the files are not kept mapped");
    assert_eq!([call(&mut shared), call(&mut shared)], [expected(1, 1), expected(2, 2)]);

    // A new native thread starts in the runtime's domain, and in the block that has its thread-locals.
    let mut own = launch(&NeverCancel).0.unwrap();
    assert!(runs_slabs(&own.unit) && own.unit.tls_layout.is_some());
    let (own_base, shared_base, main) = (own.unit.syms.dom0(), shared.unit.syms.dom0(), own.unit.entry(own.main) as usize);
    let unit = &mut *own.unit as *mut crate::jit::Unit;
    // SAFETY: the unit stays where it is until the thread is joined, and `main` has this type.
    unsafe {
        jit::set_runtime_unit(unit);
        std::thread::spawn(move || {
            let run = || std::mem::transmute::<usize, unsafe extern "C" fn() -> u64>(main)();
            let block = jit::tls_block();
            assert_eq!(*(block as *const u64), own_base);
            assert_ne!(jit::first_block(block), block, "its own block, not the one every thread has");
            assert_eq!([run(), run()], [expected(1, 1), expected(2, 2)]);
            assert_eq!(jit::enter_tls(shared_base), own_base);
            assert_eq!(jit::tls_block_if_any(), jit::first_block(block));
            assert_eq!(jit::enter_tls(own_base), shared_base);
            assert_eq!((jit::tls_block_if_any(), run()), (block, expected(3, 3)));
        }).join().unwrap();
        jit::clear_runtime_unit_for_test(unit);
    }
    assert_eq!(call(&mut shared), expected(3, 3));
    drop((own, shared));
    gone();

    // Slabs that run and go, again and again.
    let runs = || {
        let mut out = launch(&NeverCancel).0.unwrap();
        assert!(runs_slabs(&out.unit));
        assert_eq!(call(&mut out), expected(1, 1));
        drop(out);
        gone();
    };
    let without = || drop(bench.launch(&store, Some(&archive), &seal, &session));
    let [ran, ended, usual] = [&runs as &dyn Fn(), &stopped, &without].map(|launch| left(12, launch));
    assert!(ran.max(ended) <= usual + 12, "{ran} mappings more after 12 launches, {ended} after 12 stopped ones, {usual} without slabs");
    slab_load::FAIL_LOAD.store(0, Ordering::Release);

    // The last step fails: the archive's own code runs, from its first call.
    slab_load::FAIL_LOAD.store(1, Ordering::Release);
    let (out, why) = launch(&NeverCancel);
    let mut linked = out.unwrap();
    assert_eq!((why.as_deref(), runs_slabs(&linked.unit), slab_load::live()), (Some("a test failed the last step"), false, 0));
    assert_eq!([call(&mut linked), call(&mut linked)], [expected(1, 1), expected(2, 2)]);

    // So does an import that is not this app's, and a static that is where it does not fit.
    let path = dir.join(slab_build::launch_name(&seal.key.app_id_digest));
    let record = std::fs::read(&path).unwrap();
    let l = Launch::decode(&record).unwrap();
    // (an archive's launch has its statics by the rows of its data)
    let mut objects = l.objects.to_vec();
    let at = objects.chunks_exact(4).position(|at| *at == l.statics[Id::LEN..][..4]).unwrap();
    objects[at * 4] += 1;
    // A row that no launch could bind is refused with the file: nothing has a place by then. An import
    // that only this launch does not know (`rest` calls the runtime's `fmod`) fails once the slabs have theirs.
    let symbol = |row: &[u8]| row[..4] == (slab_build::Bound::Symbol as u32).to_le_bytes();
    let with = |part: std::ops::Range<usize>| {
        let k = l.imports.iter().position(|rows| rows.chunks_exact(Launch::IMPORT).any(symbol)).expect("an import by its symbol");
        let mut rows = l.imports[k].to_vec();
        for row in rows.chunks_exact_mut(Launch::IMPORT).filter(|row| symbol(row)) { row[part.clone()].fill(9); }
        let mut imports = l.imports;
        imports[k] = &rows;
        Launch { imports, ..l }.encode().unwrap()
    };
    for (bad, late) in [(Launch { objects: &objects, ..l }.encode().unwrap(), true), (with(0..4), false), (with(4..Launch::IMPORT), true)] {
        std::fs::write(&path, bad).unwrap();
        let (out, why) = launch(&NeverCancel);
        let mut linked = out.unwrap();
        assert_eq!((why.is_some(), runs_slabs(&linked.unit)), (late, false), "{why:?}");
        assert_eq!(call(&mut linked), expected(1, 1));
        gone();
    }
    std::fs::write(&path, &record).unwrap();

    // One byte of an installed slab, in what nothing but its digest covers: no code of it is copied.
    for file in std::fs::read_dir(&dir).unwrap().map(|f| f.unwrap().path()).filter(|p| p.extension().is_some_and(|e| e == "slab")) {
        let whole = std::fs::read(&file).unwrap();
        let view = SlabView::parse(&whole).unwrap();
        for part in [SlabSegment::Code, SlabSegment::Rodata, SlabSegment::RwData] {
            let part = view.segment(part).unwrap();
            if part.len == 0 { continue; }
            let mut bad = whole.clone();
            bad[(part.off + part.len / 2) as usize] ^= 1;
            assert!(SlabView::parse(&bad).is_ok(), "only the digest tells");
            std::fs::write(&file, bad).unwrap();
            let (out, why) = launch(&NeverCancel);
            let mut linked = out.unwrap();
            assert!(why.is_none() && !runs_slabs(&linked.unit), "{}", file.display());
            assert_eq!(call(&mut linked), expected(1, 1));
        }
        std::fs::write(&file, whole).unwrap();
    }
    assert!(runs_slabs(&launch(&NeverCancel).0.unwrap().unit));
    bench.end();
}

/// A build machine gives an ARM64 board slabs in pages of 16 KiB, whatever its own are, with the
/// thread's block where the board's control block names it.
#[test]
fn slabs_for_a_board_have_its_pages_and_its_control_block() {
    isolated_test!(slabs_for_a_board_have_its_pages_and_its_control_block);
    use pool_publish::slab_build;
    use relax_pool_wire::slab::{SlabArch, SlabSegment, SlabView};
    for (name, target, arch, page) in [("arm64", MakepadOsTarget::Arm64Llsc, SlabArch::Arm64, 16384), ("x64", MakepadOsTarget::X86_64, SlabArch::X64, 4096)] {
        let mut bench = Bench { target, ..Bench::new(&format!("board-slabs-{name}")) };
        let app = bench.record(&[TestCrate { name: "counter", text: COUNTER, features: &[], deps: &[] },
            TestCrate { name: "board", text: "#![no_std] pub extern \"C\" fn main() -> u64 { counter::step(1, counter::bump()) }", features: &[], deps: &[0] }]);
        let (seal, pure) = (app.seal, app.rows()["counter::pure"].sym);
        let store = bench.store("pool");
        publish(&store, app);
        let archive = open(archive(&store).0);
        let facts = TargetFacts::new(&seal, codegen_id::pool_abi().0).unwrap();
        let immutable = [crate_of(&archive, &seal, &facts, &pure)].into_iter().collect();
        let dir = bench.dir.join("slabs");
        let build = |seal: &AppSeal| slab_build::materialize_from_archive(&archive, seal, &facts, &immutable, target, &dir, 2, &NeverCancel);
        let report = build(&seal).unwrap().unwrap();
        for slab in &report.slabs {
            let bytes = std::fs::read(dir.join(&slab.name)).unwrap();
            let view = SlabView::parse(&bytes).unwrap();
            assert_eq!((view.arch, view.page_size), (arch, page), "{name}");
            assert!([SlabSegment::Code, SlabSegment::Rodata, SlabSegment::IatGot].into_iter().all(|s| view.segment(s).unwrap().off % u64::from(page) == 0), "{name}");
            assert_eq!(view.tls.key as i64, crate::os::tls::makepados_block_offset(target == MakepadOsTarget::X86_64), "{name}");
        }
        let record = std::fs::read(dir.join(slab_build::launch_name(&seal.key.app_id_digest))).unwrap();
        let launch = slab_build::Launch::decode(&record).unwrap();
        assert_eq!(launch.image, archive.root());
        // An app the archive lacks has none.
        let mut other = seal;
        other.key.app_id_digest = Id([9; 32]);
        assert!(build(&other).is_ok_and(|r| r.is_none()));
        bench.end();
    }
}

#[test]
fn a_pool_holds_the_same_apps_in_either_order() {
    isolated_test!(a_pool_holds_the_same_apps_in_either_order);
    let mut bench = Bench::new("order");
    let mut record = |name: &str| bench.record(&app(PURE, SHARED, &[], name, if name == "first" { FIRST } else { SECOND }));
    // A recording is used up by its publication: record each app for each pool.
    let mut pools = Vec::new();
    for order in [&["first"][..], &["second"], &["first", "second"], &["second", "first"]] {
        pools.push(order.iter().map(|name| record(name)).collect::<Vec<_>>());
    }
    let pools: Vec<_> = pools.into_iter().enumerate().map(|(i, apps)| {
        let store = bench.store(&format!("pool-{i}"));
        let seals: Vec<_> = apps.iter().map(|app| app.seal).collect();
        for app in apps { publish(&store, app); }
        let apps: BTreeMap<_, _> = seals.iter().map(|seal| (seal.key.app_id_digest, stored(&store, seal))).collect();
        apps
    }).collect();
    let rows = |pool: &BTreeMap<Id, (Rows, BTreeSet<Id>)>| pool.iter().map(|(app, (rows, _))| (*app, rows.clone())).collect::<BTreeMap<_, _>>();
    let objects = |pool: &BTreeMap<Id, (Rows, BTreeSet<Id>)>| pool.values().flat_map(|(_, own)| own.iter().copied()).collect::<BTreeSet<_>>();
    let mut alone = rows(&pools[0]);
    alone.extend(rows(&pools[1]));
    let mut each = objects(&pools[0]);
    each.extend(objects(&pools[1]));
    for both in &pools[2..] {
        assert_eq!(rows(both), alone);
        assert_eq!(objects(both), each);
        let stored: usize = both.values().map(|(_, own)| own.len()).sum();
        assert_eq!(stored, each.len(), "an object both apps hold is stored once");
    }
    bench.end();
}

/// The generation in `store` as one archive, checked whole.
fn archive(store: &Arc<PoolPublisher<DesktopPool>>) -> (Vec<u8>, relax_pool_wire::v3::Model) {
    let bytes = super::pool_archive::release_archive(&**store, &NeverCancel).unwrap();
    let model = relax_pool_wire::v3::Archive::open(&bytes[..], None, pack::WireSha).unwrap().check().unwrap();
    (bytes, model)
}

#[test]
fn an_archive_holds_the_same_bytes_in_either_order() {
    isolated_test!(an_archive_holds_the_same_bytes_in_either_order);
    let mut bench = Bench::new("archive-order");
    let files = [["first", "second"], ["second", "first"]].map(|order| {
        let store = bench.store(&order.concat());
        for name in order { publish(&store, bench.record(&app(PURE, SHARED, &[], name, if name == "first" { FIRST } else { SECOND }))); }
        archive(&store)
    });
    assert!(files[0].0 == files[1].0, "insertion order shows");
    let model = &files[0].1;
    assert_eq!(model.apps.len(), 2);
    let keys: BTreeSet<_> = model.functions.iter().map(|f| f.key).collect();
    assert_eq!(keys.len(), model.functions.len(), "crates built alike have one body per function");
    for name in ["pure::mix", "shared::plain", "shared::wide"] {
        let f = model.functions.iter().position(|f| model.strings[f.name as usize] == name).unwrap() as u32;
        assert!(model.apps.iter().all(|app| app.has(f)), "{name}");
    }
    bench.end();
}

/// The parts of core an allocator's intrinsics name.
const HEAP: &str = "#![no_std]
    pub mod intrinsics_rt { extern \"relax-intrinsic\" { pub fn rust_alloc(size: u64) -> u64; } }
    pub mod heap {
        pub trait Take { fn take(&self, size: u64) -> u64; }
        #[inline(never)] pub fn __rdl_alloc(size: u64) -> u64 { size ^ 1 }
        #[inline(never)] pub fn __rg_alloc<A: Take>(a: &A, size: u64) -> u64 { a.take(size) }
        #[inline(never)] pub fn alloc(size: u64) -> u64 { unsafe { crate::intrinsics_rt::rust_alloc(size) } }
        #[inline(never)] pub fn round(size: u64) -> u64 { size ^ 8 }
    }";

/// An app that differs from another one only in what a shared crate was built against runs its own
/// variant: the same startup set, bodies and result as from the pool, at addresses of its own.
#[test]
fn each_app_of_an_archive_runs_its_own_variants() {
    isolated_test!(each_app_of_an_archive_runs_its_own_variants);
    let mut bench = Bench::new("variants");
    let plain = "#![no_std] pub extern \"C\" fn main() -> u64 { core::heap::alloc(core::heap::round(3)) }";
    let heap = "#![no_std] struct Heap;
        impl core::heap::Take for Heap { fn take(&self, size: u64) -> u64 { size ^ 2 } }
        #[global_allocator] static OWN: Heap = Heap;
        pub extern \"C\" fn main() -> u64 { core::heap::alloc(core::heap::round(3)) }";
    let allocates = |name, text| vec![TestCrate { name: "core", text: HEAP, features: &[], deps: &[] }, TestCrate { name, text, features: &[], deps: &[0] }];
    // Each case: the apps, what they return, and the function that has two bodies.
    let cases = [
        ("features", [app(PURE, SHARED, &[], "first", FIRST).into(), app(PURE, SHARED, &["wide"], "second", SECOND).into()],
            [0x121 ^ 0x10002 ^ 0x323, 0x1323 ^ 0x121 ^ 0x70002], "shared::wide"),
        ("allocator", [allocates("first", plain), allocates("second", heap)], [3 ^ 8 ^ 1, 3 ^ 8 ^ 2], "core::heap::alloc"),
    ];
    for (case, apps, want, variant) in cases {
        let files = [[0, 1], [1, 0]].map(|order| {
            let store = bench.store(&format!("{case}-{}", order[0]));
            let seals = order.map(|i| {
                let mut app = bench.record(&apps[i]);
                let names = app.pool.startup_names().unwrap();
                // One body of the shared crates is left to a demand.
                let hot: Vec<_> = names.iter().filter(|(name, _)| !name.ends_with("::plain") && !name.ends_with("::round")).map(|n| n.1).collect();
                assert!(hot.len() < names.len());
                app.pool.set_startup_cohort(&hot).unwrap();
                let kept = (i, app.seal, app.session.clone());
                publish(&store, app);
                kept
            });
            (store, seals)
        });
        let [(bytes, model), (other, _)] = files.each_ref().map(|(store, _)| archive(store));
        assert!(bytes == other, "{case}: insertion order shows");
        let rows: Vec<_> = model.functions.iter().filter(|f| model.strings[f.name as usize] == variant).collect();
        assert_eq!(rows.len(), 2, "{case}: two variants of one symbol");
        assert!(rows[0].key == rows[1].key && rows[0].body != rows[1].body, "{case}");
        // An allocator call reads a thread local.
        if case == "allocator" && !NATIVE_TLS { continue; }
        let archive = open(bytes);
        let (store, seals) = &files[0];
        for (i, seal, session) in seals {
            let [pool, own] = [None, Some(&archive)].map(|from| {
                let mut run = bench.launch(store, from, seal, session);
                let gate = run.unit.hydrate.clone();
                let bridge = gate.pool_bridge().unwrap();
                // SAFETY: this test owns the quiescent unit until the workers have joined.
                if let Some(task) = unsafe { prepare_prelink(&mut *run.unit, PrelinkOrder::Observed) } { task(); }
                let installed = |id: &u32| bridge.installed(*id).is_some();
                let named = |id: u32| bridge.slot_name(id).unwrap().into_owned();
                let startup: BTreeSet<_> = (0..bridge.slot_count() as u32).filter(installed).map(named).collect();
                assert_eq!(call(&mut run), want[*i], "{case}: app {i}, archive {}", from.is_some());
                let mut places = BTreeMap::new();
                for id in 0..bridge.slot_count() as u32 {
                    // SAFETY: as above.
                    let at = unsafe { crate::jit::pool_demand::demand(&mut *run.unit, id) };
                    if bridge.physical(id) == id { places.insert(named(id), (at.is_some(), run.unit.fns[id as usize].code_len, at)); }
                }
                let at: Vec<_> = places.values().filter_map(|p| p.2).collect();
                assert!(at.len() > startup.len(), "{case}: a body is left to a demand");
                assert_eq!(at.iter().collect::<BTreeSet<_>>().len(), at.len(), "{case}: functions share an address");
                (startup, places.into_iter().map(|(name, p)| (name, (p.0, p.1))).collect::<BTreeMap<_, _>>())
            });
            assert_eq!(own, pool, "{case}: app {i}");
        }
        assert_eq!(archive.line_reads.load(Ordering::Relaxed), 0, "{case}: linking read the line tables");
    }
    bench.end();
}

/// What a launch demanded beyond the archive's startup set links before the next launch's entry.
#[test]
fn an_archive_launch_learns_the_calls_its_startup_set_misses() {
    isolated_test!(an_archive_launch_learns_the_calls_its_startup_set_misses);
    let mut bench = Bench::new("archive-learns");
    let store = bench.store("pool");
    // No startup function calls `deep`: only the kept cohort names it.
    let shared = SHARED.replace("pure::mix(v) ^ 0x200 }", "deep(v) ^ 0x200 }\n    #[inline(never)] fn deep(v: u64) -> u64 { pure::mix(v) ^ 0x400 }");
    let mut app = bench.record(&app(PURE, &shared, &[], "first", FIRST));
    let hot: Vec<_> = app.pool.startup_names().unwrap().iter().filter(|(name, _)| !name.starts_with("shared::")).map(|n| n.1).collect();
    app.pool.set_startup_cohort(&hot).unwrap();
    let (seal, session) = (app.seal, app.session.clone());
    publish(&store, app);
    let archive = open(archive(&store).0);
    let root = bench.dir.join("run-state");
    let mut startups = Vec::new();
    for round in 0..3 {
        let mut run = bench.launch(&store, Some(&archive), &seal, &session);
        let gate = run.unit.hydrate.clone();
        let bridge = gate.pool_bridge().unwrap();
        let derived = archive.derived.load(Ordering::Relaxed);
        // SAFETY: this test owns the quiescent unit until the workers have joined.
        let launch = unsafe { prepare_prelink_with_cohort(&mut *run.unit, PrelinkOrder::Observed, Some(&root)) }.unwrap();
        launch.task.unwrap()();
        // The cohort names its slots: linking them reads no identity.
        if round != 0 { assert_eq!(archive.derived.load(Ordering::Relaxed), derived); }
        let linked: BTreeSet<_> = (0..bridge.slot_count() as u32).filter(|&id| bridge.installed(id).is_some())
            .map(|id| bridge.slot_name(id).unwrap().into_owned()).collect();
        let slot = |name: &str| (0..bridge.slot_count() as u32).find(|&id| bridge.slot_name(id).unwrap() == name).unwrap();
        // SAFETY: as above.
        let added = unsafe {
            for name in ["shared::plain", "shared::deep"] { assert!(crate::jit::pool_demand::demand(&mut *run.unit, slot(name)).is_some()); }
            launch.record.unwrap().record(&mut *run.unit).unwrap().0
        };
        startups.push((launch.cohort, linked, added));
    }
    let [(built, first, 2), (kept, second, 0), third] = &startups[..] else { panic!("{startups:?}") };
    assert!(*built > 0 && !first.contains("shared::plain") && !first.contains("shared::wide"), "{first:?}");
    assert_eq!(*kept, built + 2);
    assert_eq!(second.difference(first).collect::<Vec<_>>(), ["shared::deep", "shared::plain"]);
    assert_eq!((third.0, &third.1, third.2), (*kept, second, 0));
    bench.end();
}

/// A kept cohort names slots of this build or of another. An archive takes a name only for the
/// function whose key it has, and the slot then answers with it.
#[test]
fn an_archive_learns_only_the_symbols_its_keys_state() {
    isolated_test!(an_archive_learns_only_the_symbols_its_keys_state);
    let mut bench = Bench::new("archive-names");
    let store = bench.store("pool");
    let app = bench.record(&app(PURE, SHARED, &[], "first", FIRST));
    let seal = app.seal;
    publish(&store, app);
    let archive = open(archive(&store).0);
    let image = || MappedImage::from_archive(&archive, &seal, TargetFacts::new(&seal, codegen_id::pool_abi().0).unwrap().environment, 1).unwrap().unwrap();
    let known = image();
    let syms: Vec<_> = (0..known.total_syms()).map(|id| known.digest(id).unwrap().sym).collect();
    let (fresh, moved) = (image(), image());
    let derived = archive.derived.load(Ordering::Relaxed);
    for (id, sym) in syms.iter().enumerate() {
        assert!(!fresh.learn(id as u32, &syms[(id + 1) % syms.len()]), "{id} took another function's symbol");
        assert!(fresh.learn(id as u32, sym));
        assert_eq!(fresh.digest(id as u32).unwrap().sym, *sym);
        assert_eq!(moved.slot_learned(sym), Some(id as u32));
    }
    assert!(!fresh.learn(syms.len() as u32, &syms[0]));
    assert_eq!(moved.slot_learned(&Id([7; 32])), None);
    assert_eq!(archive.derived.load(Ordering::Relaxed), derived);
    bench.end();
}

/// What stays resident between launches is the sections every launch reads, not identities or bodies.
#[test]
fn an_archive_keeps_only_the_sections_every_launch_reads() {
    isolated_test!(an_archive_keeps_only_the_sections_every_launch_reads);
    #[derive(Default)]
    struct Map(Vec<u8>, Mutex<Vec<std::ops::Range<usize>>>);
    impl AsRef<[u8]> for Map { fn as_ref(&self) -> &[u8] { &self.0 } }
    impl relax_pool_wire::MappedBytes for Map {
        fn keep_resident(&self, range: std::ops::Range<usize>) { self.1.lock().unwrap().push(range); }
    }
    let mut bench = Bench::new("archive-keeps");
    let store = bench.store("pool");
    let app = bench.record(&app(PURE, SHARED, &[], "first", FIRST));
    publish(&store, app);
    let map = Arc::new(Map(archive(&store).0, Mutex::default()));
    ReleaseArchive::open(map.clone(), None).unwrap().keep_launch_sections();
    let header = v3::Header::decode(&map.0).unwrap();
    let kept = map.1.lock().unwrap();
    for s in Section::ALL {
        let at = header.range(s);
        let whole = kept.iter().any(|k| k.start as u64 <= at.start && at.end <= k.end as u64);
        assert_eq!(whole, !matches!(s, Section::Strings | Section::Dict | Section::Edges | Section::Frames | Section::Lines), "{}", s.name());
    }
    drop(kept);
    bench.end();
}

/// Attaches the front of `graph`, whose files the bench holds, to its launched app.
fn attach(bench: &Bench, graph: &[TestCrate], session: &Arc<crate::Session>, run: &mut PoolLinkOutcome) {
    use crate::jit::{HydrateDemand, Unit};
    let gate = run.unit.hydrate.clone();
    gate.request(HydrateDemand::Host);
    let mut prog = crate::program::Program::new(session);
    for krate in graph {
        let deps = krate.deps.iter().map(|&k| (prog.crates[k as usize].name, k)).collect();
        let features: Vec<_> = krate.features.iter().map(|f| f.to_string()).collect();
        prog.load_crate(krate.name, bench.dir.join(krate.name).with_extension("rs").to_str().unwrap(), 2021,
            crate::cfg::CfgSet::host(session, &features), deps).unwrap();
    }
    prog.resolve_imports();
    let mut tcx = crate::tcx::Tcx::new();
    tcx.collect(&prog);
    let ids = super::pool_runtime::front_ids_for_program(&gate, &prog, crate::dirs::Anchors::current(&crate::std_dir())).unwrap();
    let stage = Unit::stage_pool_front(&gate, prog, tcx, 0, vec![], ids).unwrap();
    // An edit finds the readers of a const through the cache's keys.
    let cache = crate::cache::Cache::open_pool_only(&stage).unwrap();
    // SAFETY: the test owns the quiescent unit, which stays where it is.
    unsafe { Unit::attach_pool_front_with_cache(&mut *run.unit, stage, Some(cache), |_| {}).unwrap(); }
    assert!(gate.is_ready());
}

/// An app with a trait, an impl and a const of its own.
const EDITED: &str = "#![no_std]
    const STEP: u64 = 0x1000;
    const BASE: u64 = 0x100000;
    const FAR: u64 = BASE << 1;
    pub trait Say { const TAG: u64; fn say(&self) -> u64; }
    impl Say for u64 { const TAG: u64 = 0x1000000; #[inline(never)] fn say(&self) -> u64 { *self ^ 0x2000 } }
    #[inline(never)] fn generic<T: Say>(v: T) -> u64 { v.say() ^ T::TAG }
    #[inline(never)] fn own(v: u64) -> u64 { v ^ STEP }
    #[inline(never)] fn far(v: u64) -> u64 { v ^ FAR }
    pub extern \"C\" fn main() -> u64 { own(3) + generic(5u64) + far(0) }";

/// A front attached to an app that was linked from an archive finds each function under the key and
/// identity the pool's own page gives it, and compiles it.
#[test]
fn a_front_attaches_to_an_app_of_an_archive() {
    isolated_test!(a_front_attaches_to_an_app_of_an_archive);
    use crate::jit::{compile_fn, Unit};
    use crate::owner;
    let mut bench = Bench::new("archive-front");
    let graphs = [app(PURE, SHARED, &[], "first", FIRST), app(PURE, SHARED, &["wide"], "second", SECOND)];
    let store = bench.store("pool");
    let apps = graphs.each_ref().map(|graph| {
        let app = bench.record(graph);
        let kept = (app.seal, app.session.clone());
        publish(&store, app);
        kept
    });
    let archive = open(archive(&store).0);
    for (graph, (seal, session)) in graphs.iter().zip(&apps) {
        let [pool, own] = [None, Some(&archive)].map(|from| {
            let mut run = bench.launch(&store, from, seal, session);
            let result = call(&mut run);
            attach(&bench, graph, session, &mut run);
            let gate = run.unit.hydrate.clone();
            let bridge = gate.pool_bridge().unwrap();
            let arena = bridge.arena().unwrap();
            let slots: Vec<u32> = (0..bridge.slot_count() as u32).collect();
            let u = &mut *run.unit as *mut Unit;
            let functions: BTreeMap<_, _> = slots.iter().map(|&id| {
                let sym = bridge.symbol(id).unwrap();
                let key = format!("{:?}", run.unit.fns[id as usize].key());
                // SAFETY: the test owns the quiescent unit, which stays where it is, and the owner compiles.
                let (code, ..) = owner::call(owner::Class::Program, || unsafe { compile_fn(u, id) }).unwrap();
                assert!(!code.is_empty());
                (sym, (bridge.slot_name(id).unwrap().into_owned(), arena.expanded(arena.lookup(&sym).unwrap()), key))
            }).collect();
            (result, functions)
        });
        assert!(own.1.len() > 3);
        assert_eq!(own, pool);
    }
    bench.end();
}

/// An edit rebuilds the same functions of an app from an archive as of one from the pool's page,
/// and either then returns what a fresh build of the edited text does.
#[test]
fn an_edit_reaches_the_same_code_of_an_archive() {
    isolated_test!(an_edit_reaches_the_same_code_of_an_archive);
    use crate::reload::{apply, Edit, Rung};
    let texts = [PURE, SHARED, EDITED];
    let names = ["pure", "shared", "alone"];
    fn graph_of<'a>(file: usize, texts: [&'a str; 3]) -> Vec<TestCrate<'a>> {
        if file < 2 { app(texts[0], texts[1], &[], "second", "#![no_std] pub extern \"C\" fn main() -> u64 { shared::plain(3) + pure::mix(1) }").into() } else { vec![TestCrate { name: "alone", text: texts[2], features: &[], deps: &[] }] }
    }
    let mut bench = Bench::new("archive-edit");
    let mut fresh = Bench::new("archive-edit-fresh");
    let store = bench.store("pool");
    let apps = [0, 2].map(|file| {
        let recorded = bench.record(&graph_of(file, texts));
        let kept = (recorded.seal, recorded.session.clone());
        publish(&store, recorded);
        kept
    });
    let archive = open(archive(&store).0);
    let edits: [(&str, usize, &[(&str, &str)]); 8] = [
        ("a copied body", 0, &[("v ^ 0x20 ", "v ^ 0x60 ")]),
        ("a body", 1, &[("^ 0x200 ", "^ 0x600 ")]),
        ("a const", 2, &[("STEP: u64 = 0x1000", "STEP: u64 = 0x3000")]),
        ("a const another is made from", 2, &[("BASE: u64 = 0x100000", "BASE: u64 = 0x300000")]),
        ("an impl's const", 2, &[("TAG: u64 = 0x1000000", "TAG: u64 = 0x3000000")]),
        ("an impl's body", 2, &[("^ 0x2000", "^ 0x6000")]),
        ("a signature", 2, &[("own(v: u64) -> u64 { v ^ STEP }", "own(v: u64, w: u64) -> u64 { v ^ w ^ STEP }"), ("own(3)", "own(3, 0x70000000)")]),
        ("another impl", 2, &[("#[inline(never)] fn generic", "impl Say for u32 { const TAG: u64 = 0x2000000; #[inline(never)] fn say(&self) -> u64 { 0x50000000 } }\n    #[inline(never)] fn generic"), ("generic(5u64)", "generic(5u32)")]),
    ];
    for (i, (what, file, subs)) in edits.into_iter().enumerate() {
        let mut text = texts[file].to_string();
        for (from, to) in subs {
            assert_eq!(text.matches(from).count(), 1, "{what}: {from}");
            text = text.replacen(from, to, 1);
        }
        let mut edited = texts;
        edited[file] = &text;
        let graph = graph_of(file, texts);
        let (seal, session) = &apps[file / 2];
        let again = fresh.record(&graph_of(file, edited));
        let (seal_again, session_again) = (again.seal, again.session.clone());
        let built = fresh.store(&format!("pool-{i}"));
        publish(&built, again);
        let want = call(&mut fresh.launch(&built, None, &seal_again, &session_again));
        let [pool, own] = [None, Some(&archive)].map(|from| {
            let mut run = bench.launch(&store, from, seal, session);
            let before = call(&mut run);
            attach(&bench, &graph, session, &mut run);
            let path = bench.dir.join(names[file]).with_extension("rs").to_str().unwrap().to_string();
            let at = run.unit.prog.file_paths.iter().position(|p| *p == path).unwrap() as u32;
            let u = &mut *run.unit as *mut crate::jit::Unit;
            // SAFETY: the test owns the quiescent unit, and nothing runs in it during the edit.
            let mut out = unsafe {
                crate::jit::set_runtime_unit(u);
                let out = apply(u, vec![Edit { file: at, path, src: text.clone().into_bytes() }]);
                crate::jit::clear_runtime_unit_for_test(u);
                out
            };
            assert_eq!(out.rung, Rung::Patch, "{what}, archive {}: {:?}", from.is_some(), out.lines);
            let after = call(&mut run);
            assert!(after == want && after != before, "{what}, archive {}: {after:#x}, fresh {want:#x}, before {before:#x}", from.is_some());
            out.names.sort();
            out.names
        });
        assert!(!pool.is_empty());
        assert_eq!(own, pool, "{what}");
    }
    fresh.end();
    bench.end();
}

/// As MakepadOS hydrates an app that runs from its archive's slabs: they stay, and an edit of a
/// function that slab code inlined reaches its callers, called since or not. In Base, whose calls
/// have no pad, it is a restart and nothing changes.
#[test]
fn an_edit_reaches_what_slab_code_inlined() {
    isolated_test!(an_edit_reaches_what_slab_code_inlined);
    use crate::jit::{self, slab_load::runs_slabs, SlabOffer};
    use crate::reload::{apply, Edit, Rung};
    use pool_publish::slab_build;
    if !NATIVE_TLS || crate::os::mem::seal_kind() == crate::os::mem::Seal::None { return; }
    let mut bench = Bench::new("slabs-edit");
    let graph = app(PURE, SHARED, &[], "first", "#![no_std] pub extern \"C\" fn main() -> u64 { pure::mix(1) + shared::plain(3) }");
    let recorded = bench.record(&graph);
    let pure = recorded.rows()["pure::mix"].sym;
    let (seal, session, store) = (recorded.seal, recorded.session.clone(), bench.store("pool"));
    publish(&store, recorded);
    let archive = open(archive(&store).0);
    let facts = TargetFacts::new(&seal, codegen_id::pool_abi().0).unwrap();
    let text = PURE.replace("v ^ 0x20 ", "v ^ 0x60 ");
    assert_ne!(text, PURE);
    let path = bench.dir.join("pure").with_extension("rs").to_str().unwrap().to_string();
    for (called, in_base) in [(false, false), (true, false), (true, true)] {
        let dir = bench.dir.join(if in_base { "slabs-base" } else { "slabs" });
        let immutable = in_base.then(|| crate_of(&archive, &seal, &facts, &pure)).into_iter().collect();
        slab_build::archive_slabs(&archive, &seal, &facts, &immutable, (jit::cache_target::slab_tls().unwrap(), None), &dir, 2, &NeverCancel).unwrap().unwrap();
        let mut run = bench.launch_by(&store, Some(&archive), &seal, &session, SlabOffer::of_dir(&dir, &seal).as_ref());
        assert!(runs_slabs(&run.unit));
        assert_eq!(call(&mut run), 0x121 + 0x323);
        attach(&bench, &graph, &session, &mut run);
        assert!(runs_slabs(&run.unit));
        if called { assert_eq!(call(&mut run), 0x121 + 0x323); }
        let file = run.unit.prog.file_paths.iter().position(|p| *p == path).unwrap() as u32;
        let u = &mut *run.unit as *mut jit::Unit;
        // SAFETY: the test owns the quiescent unit, and nothing runs in it during the edit.
        let out = unsafe {
            jit::set_runtime_unit(u);
            let out = apply(u, vec![Edit { file, path: path.clone(), src: text.clone().into_bytes() }]);
            jit::clear_runtime_unit_for_test(u);
            out
        };
        assert!(runs_slabs(&run.unit));
        if in_base {
            assert_eq!(out.rung, Rung::Restart, "{:?}", out.lines);
            assert!(out.lines.iter().any(|l| l.contains("Base slab")), "{:?}", out.lines);
            assert_eq!(call(&mut run), 0x121 + 0x323);
            continue;
        }
        assert_eq!(out.rung, Rung::Patch, "called {called}: {:?}", out.lines);
        assert_eq!(call(&mut run), 0x161 + 0x363, "called {called}");
    }
    bench.end();
}

/// A function that calls itself and compares its own address with the one its caller holds.
#[test]
fn a_function_names_itself_as_its_callers_do() {
    isolated_test!(a_function_names_itself_as_its_callers_do);
    let mut bench = Bench::new("archive-self");
    let shared = "#![no_std]
        #[inline(never)] pub fn me(at: u64) -> u64 { if me as fn(u64) -> u64 as usize as u64 == at { 0x40 } else { 0x80 } }
        #[inline(never)] pub fn down(v: u64) -> u64 { if v == 0 { 1 } else { down(v & 0) ^ v } }";
    let app = bench.record(&[TestCrate { name: "shared", text: shared, features: &[], deps: &[] },
        TestCrate { name: "first", text: "#![no_std] pub extern \"C\" fn main() -> u64 { shared::me(shared::me as fn(u64) -> u64 as usize as u64) ^ shared::down(6) }", features: &[], deps: &[0] }]);
    let (seal, session) = (app.seal, app.session.clone());
    let store = bench.store("pool");
    publish(&store, app);
    let archive = open(archive(&store).0);
    for from in [None, Some(&archive)] { assert_eq!(call(&mut bench.launch(&store, from, &seal, &session)), 0x47, "archive {}", from.is_some()); }
    bench.end();
}

/// Two builds of one crate with other line numbers store its code once and its lines twice.
#[test]
fn a_shared_body_keeps_each_apps_lines() {
    isolated_test!(a_shared_body_keeps_each_apps_lines);
    let mut bench = Bench::new("archive-lines");
    let moved = PURE.replacen('\n', "\n\n\n", 1);
    let store = bench.store("pool");
    let apps = [("first", PURE, FIRST), ("second", &moved, SECOND)].map(|(name, pure, text)| {
        let app = bench.record(&app(pure, SHARED, &[], name, text));
        let kept = (app.seal, app.session.clone());
        publish(&store, app);
        kept
    });
    let (bytes, model) = archive(&store);
    let rows: Vec<_> = (0..model.functions.len()).filter(|&i| model.strings[model.functions[i].name as usize] == "pure::mix").collect();
    let [a, b] = rows[..] else { panic!("{} rows", rows.len()) };
    assert!(model.functions[a].body == model.functions[b].body && model.functions[a].lines != model.functions[b].lines);
    let file = v3::Archive::open(&bytes[..], None, pack::WireSha).unwrap();
    let mut cur = Cursor::default();
    let places = [a, b].map(|i| file.row(i as u32, &mut cur).unwrap().place);
    assert!(matches!(places, [FnPlace::Code { offset: a, .. }, FnPlace::Code { offset: b, .. }] if a == b), "{places:?}");
    let Body::Code(code) = &model.functions[a].body else { panic!("a body") };
    let mut seen = Vec::new();
    for (i, app) in model.apps.iter().enumerate() {
        let [row] = [a, b].into_iter().filter(|&f| app.has(f as u32)).collect::<Vec<_>>()[..] else { panic!("app {i} holds one variant") };
        // The first instruction of the call `mix` copied in.
        let stack = (0..code.code.len() as u32).step_by(4).map(|pc| file.resolve(row as u32, pc, &mut cur).unwrap()).find(|s| s.len() == 2).unwrap();
        assert!(stack[0].function.ends_with("copied") && stack[1].function.ends_with("mix"), "{stack:?}");
        seen.push((stack[0].line, stack[1].line));
    }
    seen.sort_unstable();
    assert_eq!(seen, [(2, 3), (4, 5)]);
    let archive = open(bytes);
    for (seal, session) in &apps { call(&mut bench.launch(&store, Some(&archive), seal, session)); }
    assert_eq!(archive.line_reads.load(Ordering::Relaxed), 0);
    bench.end();
}

/// No code runs from an archive with a changed byte in what it is linked from.
#[test]
fn a_changed_archive_links_nothing() {
    isolated_test!(a_changed_archive_links_nothing);
    let mut bench = Bench::new("archive-damage");
    let store = bench.store("pool");
    let app = bench.record(&app(PURE, SHARED, &[], "first", FIRST));
    let (seal, session) = (app.seal, app.session.clone());
    publish(&store, app);
    let (bytes, _) = archive(&store);
    let file = v3::Archive::open(&bytes[..], None, pack::WireSha).unwrap();
    let (root, frames) = (file.header().root, file.header().range(Section::Frames));
    let want = call(&mut bench.launch(&store, Some(&open(bytes.clone())), &seal, &session));
    assert_eq!(want, 0x121 ^ 0x10002 ^ 0x323);
    for at in [frames.start, frames.end - 1] {
        let mut changed = bytes.clone();
        changed[at as usize] ^= 1;
        let archive = open(changed);
        let abi = codegen_id::pool_abi().0;
        let facts = Arc::new(TargetFacts::new(&seal, abi).unwrap());
        let abi_flags = bench.target.pool_features();
        let host = PoolHost::for_receiver(&seal, abi, abi_flags, &[]).unwrap();
        let source = SourceFence { sequence: store.source_sequence(), seal: seal.source_seal };
        let req = PoolLinkRequest { session: &session, seal, source, current: Arc::new(RwLock::new(source)), dispatch_abi: abi,
            routes_allocator: false, host: &host, facts: &*facts, callbacks: &[], workers: 1, cancel: &NeverCancel, slabs: None };
        let demand = PoolDemandRequest { facts: facts.clone(), abi_flags, reach: ClosedReach::default(), cancel: Arc::default() };
        assert!(launch_archive(&archive, &req, demand, || Ok(()), || true).is_err(), "byte {at}");
    }
    // The receiver's own root names one archive only.
    let mut other = root;
    other.0[0] ^= 1;
    assert!(ReleaseArchive::open(Arc::new(Held(bytes.clone())), Some(&root)).is_ok());
    assert!(ReleaseArchive::open(Arc::new(Held(bytes)), Some(&other)).is_err());
    bench.end();
}

/// A store of files that nothing maps.
struct Unmapped<'a>(&'a PoolPublisher<DesktopPool>);

impl PoolReader for Unmapped<'_> {
    type Lease = <PoolPublisher<DesktopPool> as PoolReader>::Lease;
    fn pin_generation(&self) -> Result<Option<Self::Lease>, relax_pool_wire::PoolError> { self.0.pin_generation() }
    fn pin_unrepaired(&self) -> Result<Option<Self::Lease>, relax_pool_wire::PoolError> { self.0.pin_unrepaired() }
    fn file_len(&self, lease: &Self::Lease, file: PoolFile) -> Result<u64, relax_pool_wire::PoolError> { PoolReader::file_len(self.0, lease, file) }
    fn read_at(&self, lease: &Self::Lease, file: PoolFile, offset: u64, out: &mut [u8]) -> Result<(), relax_pool_wire::PoolError> {
        PoolReader::read_at(self.0, lease, file, offset, out)
    }
}

/// Code with vtables, and what unsizing to a trait object asks of a unit without core. `areas` of a multiple of 8 is 0.
const SHAPES: &str = r#"
    #[lang = "sized"] pub trait Sized: MetaSized {}
    #[lang = "meta_sized"] pub trait MetaSized: PointeeSized {}
    #[lang = "pointee_sized"] pub trait PointeeSized {}
    #[lang = "unsize"] pub trait Unsize<T: PointeeSized>: PointeeSized {}
    #[lang = "dispatch_from_dyn"] pub trait DispatchFromDyn<T>: Sized {}
    impl<'a, T: PointeeSized + Unsize<U>, U: PointeeSized> DispatchFromDyn<&'a U> for &'a T {}
    #[lang = "coerce_unsized"] pub trait CoerceUnsized<T: PointeeSized> {}
    impl<'a, 'b: 'a, T: PointeeSized + Unsize<U>, U: PointeeSized> CoerceUnsized<&'a U> for &'b T {}
    pub trait Shape { fn area(&self) -> u64; }
    pub struct Square(u64);
    pub struct Strip(u64);
    impl Shape for Square { fn area(&self) -> u64 { self.0 * self.0 & 7 } }
    impl Shape for Strip { fn area(&self) -> u64 { self.0 & 7 } }
    #[inline(never)] pub fn area(shape: &dyn Shape) -> u64 { shape.area() }
    #[inline(never)] pub fn areas(x: u64) -> u64 { area(&Strip(x)) + area(&Square(x)) }"#;

/// An app of a pool, and where the slabs made from its image are installed.
struct Installed { bench: Bench, store: Arc<PoolPublisher<DesktopPool>>, seal: AppSeal, session: Arc<crate::Session>, immutable: crate::fxhash::HashSet<Id>, dir: PathBuf }

impl Installed {
    /// None: this process does not run the code as MakepadOS does.
    fn new(name: &str) -> Option<Self> {
        if !NATIVE_TLS || crate::os::mem::seal_kind() == crate::os::mem::Seal::None { return None; }
        let mut bench = Bench::new(name);
        let store = bench.store("pool");
        let (seal, session, pure) = Self::publish(&mut bench, &store, 0x1000);
        let facts = TargetFacts::new(&seal, codegen_id::pool_abi().0).unwrap();
        let immutable = [crate_of(&open(archive(&store).0), &seal, &facts, &pure)].into_iter().collect();
        let dir = bench.dir.join("slabs");
        Some(Installed { bench, store, seal, session, immutable, dir })
    }

    /// The app adds `own` to what its counter gives: see [`Installed::expected`].
    fn publish(bench: &mut Bench, store: &Arc<PoolPublisher<DesktopPool>>, own: u64) -> (AppSeal, Arc<crate::Session>, Id) {
        let counter = format!("{COUNTER}
    #[thread_local] pub static mut LOCAL: u64 = 0x70;
    #[inline(never)] pub fn touch() -> u64 {{ unsafe {{ LOCAL = LOCAL + 0x10; LOCAL }} }}{SHAPES}");
        let main = format!("#![no_std]
        static mut OWN: u64 = {own};
        pub extern \"C\" fn main() -> u64 {{ unsafe {{ counter::step(0, counter::bump()) + OWN + counter::touch() + counter::areas(OWN) }} }}");
        let app = bench.record(&[TestCrate { name: "counter", text: &counter, features: &[], deps: &[] }, TestCrate { name: "app", text: &main, features: &[], deps: &[0] }]);
        let out = (app.seal, app.session.clone(), app.rows()["counter::pure"].sym);
        publish(store, app);
        out
    }

    /// What the app's `n`-th call gives.
    fn expected(own: u64, n: u64) -> u64 { own + 3 + n + 0x70 + 0x10 * n }

    /// Makes the slabs of the image that `lease` has.
    fn build(&self, lease: &<PoolPublisher<DesktopPool> as PoolReader>::Lease) -> Option<pool_publish::slab_build::Report> {
        self.build_in(&*self.store, lease, &self.dir, 2)
    }

    fn build_in<R: PoolReader>(&self, store: &R, lease: &R::Lease, dir: &std::path::Path, workers: usize) -> Option<pool_publish::slab_build::Report> {
        pool_publish::slab_build::pool_image_slabs(store, lease, lease.selector().current, &self.seal, &self.immutable,
            (crate::jit::cache_target::slab_tls().unwrap(), None), dir, workers, &NeverCancel).unwrap()
    }

    fn lease(&self) -> <PoolPublisher<DesktopPool> as PoolReader>::Lease { self.store.pin_generation().unwrap().unwrap() }

    /// A launch from the pool that is offered the slabs, and why those failed it once they had places.
    fn launch(&self) -> (PoolLinkOutcome, Option<String>) {
        let mut why = None;
        let offer = crate::jit::SlabOffer::of_dir(&self.dir, &self.seal);
        let out = self.bench.try_launch(&self.store, None, &self.seal, &self.session, offer.as_ref(), &NeverCancel, |w| why = Some(w.to_string())).unwrap();
        (out, why)
    }
}

/// Slabs made from a pool's own image, installed as an archive's are: the launch that maps the image
/// runs by them, and links nothing.
#[test]
fn a_pools_image_runs_from_its_installed_slabs() {
    isolated_test!(a_pools_image_runs_from_its_installed_slabs);
    use crate::jit::{pool_demand, slab_load::runs_slabs};
    use pool_publish::slab_build::{launch_name, slab_name, Launch};
    use relax_pool_wire::slab::{slab_file_digest, SlabKind};
    let Some(app) = Installed::new("pool-slabs") else { return };
    let report = app.build(&app.lease()).unwrap();
    assert!(report.slabs[0].functions >= 3 && report.slabs[1].functions >= 1, "{report:?}");

    let pin = PoolGenerationLease::pin(app.store.clone()).unwrap().unwrap();
    let page = pin.desktop_pages(app.seal.key.app_id_digest).unwrap()[0];
    let record = std::fs::read(app.dir.join(launch_name(&app.seal.key.app_id_digest))).unwrap();
    let launch = Launch::decode(&record).unwrap();
    let index = app.store.map_file(&app.lease(), PoolFile { kind: PoolFileKind::Index, id: page.file }).unwrap().unwrap();
    let rows = MappedImage::open(&index, &page).unwrap().data_head().unwrap().data_map_count as usize;
    assert!(rows != 0 && launch.objects.len() == 4 * rows);
    // A store that maps no file gives the same slabs, on any number of workers.
    let read = app.bench.dir.join("slabs-read");
    app.build_in(&Unmapped(&app.store), &app.lease(), &read, 1).unwrap();
    assert!(std::fs::read(read.join(launch_name(&app.seal.key.app_id_digest))).unwrap() == record);
    assert_eq!((launch.seal, launch.image), (page.seal, pool_demand::cohort::identity(&page)));
    for (k, kind) in [SlabKind::Base, SlabKind::App].into_iter().enumerate() {
        let file = std::fs::read(app.dir.join(slab_name(kind, &launch.keys[k]))).unwrap();
        assert_eq!(launch.digests[k], slab_file_digest(&file, &pack::WireSha), "{kind:?}");
        assert!(std::fs::read(read.join(slab_name(kind, &launch.keys[k]))).unwrap() == file, "{kind:?}");
    }

    let (mut run, why) = app.launch();
    assert_eq!((runs_slabs(&run.unit), why), (true, None));
    for n in 1..4 { assert_eq!(call(&mut run), Installed::expected(0x1000, n)); }
    assert_eq!(pool_demand::stats(&run.unit.hydrate), Some(pool_demand::Stats::default()), "a body was linked on demand");
    // Each launch has statics of its own.
    let (mut other, _) = app.launch();
    assert!(runs_slabs(&other.unit));
    assert_eq!([call(&mut other), call(&mut run)], [Installed::expected(0x1000, 1), Installed::expected(0x1000, 4)]);
    drop((run, other, pin));
    app.bench.end();
}

/// The constants of a Base are constants wherever it is, also above all memory of a Unit that runs it.
#[test]
fn a_pools_image_has_its_constants_in_a_base_above_its_units() {
    isolated_test!(a_pools_image_has_its_constants_in_a_base_above_its_units);
    use crate::jit::slab_load::{constants_in_base_above, runs_slabs, BASE_ABOVE};
    let Some(app) = Installed::new("pool-slabs-above") else { return };
    app.build(&app.lease()).unwrap();
    BASE_ABOVE.store(true, Ordering::Relaxed);
    let runs = [app.launch(), app.launch()];
    for (mut run, why) in runs {
        assert_eq!((runs_slabs(&run.unit), why), (true, None));
        assert!(constants_in_base_above(&run) > 0);
        assert_eq!([call(&mut run), call(&mut run)], [1, 2].map(|n| Installed::expected(0x1000, n)));
    }
    app.bench.end();
}

/// Whatever is wrong with installed slabs, the pool's mapped image starts the app.
#[test]
fn a_pools_image_starts_the_app_whose_slabs_fail_it() {
    isolated_test!(a_pools_image_starts_the_app_whose_slabs_fail_it);
    use crate::jit::slab_load::{live, runs_slabs, FAIL_LOAD};
    use relax_pool_wire::slab::{SlabSegment, SlabView};
    let Some(app) = Installed::new("pool-slabs-fail") else { return };
    app.build(&app.lease()).unwrap();
    let links = |late: bool, what: &str| {
        let (mut run, why) = app.launch();
        assert_eq!((runs_slabs(&run.unit), why.is_some(), live()), (false, late, 0), "{what}: {why:?}");
        assert_eq!([call(&mut run), call(&mut run)], [1, 2].map(|n| Installed::expected(0x1000, n)), "{what}");
    };
    // A byte that nothing but the file's digest covers.
    for file in std::fs::read_dir(&app.dir).unwrap().map(|f| f.unwrap().path()).filter(|p| p.extension().is_some_and(|e| e == "slab")) {
        let whole = std::fs::read(&file).unwrap();
        let part = SlabView::parse(&whole).unwrap().segment(SlabSegment::Code).unwrap();
        let mut bad = whole.clone();
        bad[(part.off + part.len / 2) as usize] ^= 1;
        assert!(SlabView::parse(&bad).is_ok(), "only the digest tells");
        std::fs::write(&file, bad).unwrap();
        links(false, &file.display().to_string());
        // Building them again vouches for no file that is there.
        app.build(&app.lease()).unwrap();
        assert!(std::fs::read(&file).unwrap() == whole, "{}", file.display());
        assert!(runs_slabs(&app.launch().0.unit));
    }
    // The last step fails, with the slabs in place.
    FAIL_LOAD.store(1, Ordering::Release);
    links(true, "the last step");
    FAIL_LOAD.store(0, Ordering::Release);
    assert!(runs_slabs(&app.launch().0.unit));
    app.bench.end();
}

/// Slabs serve the one image they were made from: a newer one of the app runs its own code.
#[test]
fn a_newer_image_takes_no_slabs_of_the_one_before() {
    isolated_test!(a_newer_image_takes_no_slabs_of_the_one_before);
    use crate::jit::slab_load::runs_slabs;
    let Some(mut app) = Installed::new("pool-slabs-stale") else { return };
    let before = app.lease();
    app.build(&before).unwrap();
    assert!(runs_slabs(&app.launch().0.unit));
    let (seal, session, _) = Installed::publish(&mut app.bench, &app.store, 0x2000);
    assert!(seal == app.seal, "the image alone tells the two apart");
    app.session = session;
    let (mut run, why) = app.launch();
    assert_eq!((runs_slabs(&run.unit), why), (false, None));
    assert_eq!(call(&mut run), Installed::expected(0x2000, 1));
    drop(run);

    // A build that the newer image overtook installs nothing.
    assert!(app.build(&before).is_none());
    assert!(!runs_slabs(&app.launch().0.unit));
    drop(before);
    app.build(&app.lease()).unwrap();
    let (mut run, why) = app.launch();
    assert_eq!((runs_slabs(&run.unit), why), (true, None));
    assert_eq!(call(&mut run), Installed::expected(0x2000, 1));
    drop(run);
    app.bench.end();
}
