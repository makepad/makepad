//! Random sequences of pool operations, checked against a small model of what they must leave.
//!
//! [`Model`] knows the sources and what each app stored; it never looks into the pool. Everything
//! that knows how this pool is driven is in [`driver`]: a new pool format changes that module, not
//! the operations or what must hold after each.
//!
//! A sequence is its seed's alone. A failure prints the seed, the step and the operations so far.
//! `RELAX_POOL_MODEL_SEEDS=n` runs the seeds `0..n` (`a..b`: those), `RELAX_POOL_MODEL_STEPS=n` as
//! many steps of each.

use std::collections::{BTreeMap, BTreeSet};

const APPS: [&str; 3] = ["model_a", "model_b", "model_c"];
/// The features each app builds `base` with: two apps share its code, the third must not.
const FEATURES: [&[&str]; 3] = [&[], &[], &["wide"]];
/// The entries of an app. `main` alone is one a prewarm starts from; it reaches the others through
/// `notify`, the launch callback.
const PROBES: [&str; 6] = ["main", "body", "field", "call", "wide", "generic"];

/// The programs' text, as the few values an edit changes.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Source {
    leaf: u64,
    copied: u64,
    konst: u64,
    /// `scaled` takes a second argument
    wider: bool,
    /// `Pair`'s fields the other way round
    swapped: bool,
    masks: [u64; APPS.len()],
}

/// No registry crate's text changes, and no live session watches it: where the lowering may, its
/// generic calls share a body per shape, whose key no cache can store. An app's two instances have
/// different shapes: one that ran the other's code would have none to store.
const VENDOR: &str = "#![no_std]
    #[lang = \"drop_glue\"] fn drop_in_place<T>(_: *mut T) {}
    pub struct Tagged<T> { pub value: T, pub tag: u64 }
    #[inline(never)] pub fn tag<T>(t: &Tagged<T>) -> u64 { t.tag }";

impl Source {
    const FIRST: Source = Source { leaf: 1, copied: 2, konst: 4, wider: false, swapped: false, masks: [8, 16, 32] };

    fn base(&self) -> String {
        let pair = if self.swapped { "b: u64, a: u32" } else { "a: u32, b: u64" };
        let (param, used, arg) = if self.wider { (", w: u64", " ^ w", ", 0x500") } else { ("", "", "") };
        format!("#![no_std]
            #[repr(C)] pub struct Pair {{ {pair} }}
            const KONST: u64 = {};
            #[inline(never)] fn leaf(v: u64) -> u64 {{ v ^ {} }}
            #[inline(always)] fn copied(v: u64) -> u64 {{ v ^ {} }}
            #[inline(never)] fn scaled(v: u64{param}) -> u64 {{ v ^ 0x30{used} }}
            #[inline(never)] fn read(p: &Pair) -> u64 {{ p.b }}
            #[inline(never)] pub fn mix(v: u64) -> u64 {{ leaf(v) ^ KONST }}
            #[inline(never)] pub fn inlines(v: u64) -> u64 {{ copied(v) ^ 5 }}
            #[inline(never)] pub fn field(v: u64) -> u64 {{ let p = Pair {{ a: 7, b: v }}; read(&p) }}
            #[inline(never)] pub fn call(v: u64) -> u64 {{ scaled(v{arg}) }}
            #[inline(never)] pub fn wide(v: u64) -> u64 {{ if cfg!(feature = \"wide\") {{ v ^ 0x70000 }} else {{ v ^ 0x10000 }} }}
        ", self.konst, self.leaf, self.copied)
    }

    fn app(&self, app: usize) -> String {
        let mask = self.masks[app];
        format!("#![no_std]
            use vendor::{{Tagged, tag}};
            struct Left(u64);
            struct Right(u32);
            #[inline(never)] fn own(v: u64) -> u64 {{ v ^ {mask} }}
            pub extern \"C\" fn main() -> u64 {{ own(base::mix(0x1000)) }}
            pub extern \"C\" fn body() -> u64 {{ base::inlines(0x2000) }}
            pub extern \"C\" fn field() -> u64 {{ base::field(0x3000) }}
            pub extern \"C\" fn call() -> u64 {{ base::call(0x4000) }}
            pub extern \"C\" fn wide() -> u64 {{ base::wide(0x5000) }}
            pub extern \"C\" fn generic() -> u64 {{
                tag(&Tagged {{ value: Left(1), tag: 0x6000 }}) ^ tag(&Tagged {{ value: Right(2), tag: {mask} }})
            }}
            pub fn settle() -> u64 {{ tag(&Tagged {{ value: Left(3), tag: 1 }}) }}
            pub extern \"C\" fn notify() -> u64 {{ body() ^ field() ^ call() ^ wide() ^ generic() }}
        ")
    }

    /// What `probe` of `app` returns when it is built from this text: worked out here, by rustc.
    fn value(&self, app: usize, probe: &str) -> u64 {
        match probe {
            "main" => 0x1000 ^ self.leaf ^ self.konst ^ self.masks[app],
            "body" => 0x2000 ^ self.copied ^ 5,
            "field" => 0x3000,
            "call" => 0x4000 ^ 0x30 ^ if self.wider { 0x500 } else { 0 },
            "wide" => 0x5000 ^ if FEATURES[app].contains(&"wide") { 0x70000 } else { 0x10000 },
            "generic" => 0x6000 ^ self.masks[app],
            "notify" => PROBES[1..].iter().fold(0, |v, p| v ^ self.value(app, p)),
            _ => unreachable!("{probe}"),
        }
    }

    /// The part of the text `app` is built from.
    fn of(&self, app: usize) -> Source {
        let mut s = self.clone();
        for (i, mask) in s.masks.iter_mut().enumerate() { if i != app { *mask = 0; } }
        s
    }

    fn edited(&self, edit: Edit, app: usize, to: u64) -> Source {
        let mut s = self.clone();
        match edit {
            Edit::Body => s.leaf = to,
            Edit::Inlined => s.copied = to,
            Edit::Const => s.konst = to,
            Edit::Signature => s.wider = !s.wider,
            Edit::Layout => s.swapped = !s.swapped,
            Edit::App => s.masks[app] = to,
        }
        s
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Edit { Body, Inlined, Const, Signature, Layout, App }

const EDITS: [Edit; 6] = [Edit::Body, Edit::Inlined, Edit::Const, Edit::Signature, Edit::Layout, Edit::App];

#[derive(Clone, Copy, Debug)]
enum Op {
    /// A start of the app. One that still ran is gone as a killed process is: nothing more is stored.
    Install { app: usize },
    /// The first call of a function links it or compiles it.
    DemandLink { app: usize, probe: usize },
    /// The owner works on the cache, which is out of the unit, while every entry not yet built is
    /// lowered; then one is called.
    DetachAndReattach { app: usize, probe: usize },
    Store { app: usize },
    /// Stores, ends and starts again: what ran before links, all of it.
    Reopen { app: usize },
    /// A save no run sees.
    EditFile { edit: Edit, app: usize, to: u64 },
    /// The text before the last edit.
    Revert,
    /// Two saves the running app takes over, one after the other.
    Reload { app: usize, edit: Edit, then: Edit, to: u64 },
    /// The complete image of each app from `first` on, `apps` of them.
    Prewarm { first: usize, apps: usize },
    Boot { app: usize },
    Repack,
    RetireApp { app: usize },
    /// One file of the pool with a bit flipped, or cut short.
    Corrupt { file: usize, at: u64, cut: bool },
}

const OPS: usize = 13;

impl Op {
    fn index(&self) -> usize {
        match self {
            Op::Install { .. } => 0, Op::DemandLink { .. } => 1, Op::DetachAndReattach { .. } => 2, Op::Store { .. } => 3,
            Op::Reopen { .. } => 4, Op::EditFile { .. } => 5, Op::Revert => 6, Op::Reload { .. } => 7, Op::Prewarm { .. } => 8,
            Op::Boot { .. } => 9, Op::Repack => 10, Op::RetireApp { .. } => 11, Op::Corrupt { .. } => 12,
        }
    }
}

/// splitmix64
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize { (self.next() % n as u64) as usize }

    fn op(&mut self) -> Op {
        let (app, probe) = (self.below(APPS.len()), self.below(PROBES.len()));
        let edit = EDITS[self.below(EDITS.len())];
        // (few values: a text comes back, and with it the code of an earlier state)
        let to = 1 + self.below(4) as u64;
        match self.below(32) {
            0..=4 => Op::Install { app },
            5..=11 => Op::DemandLink { app, probe },
            12..=14 => Op::DetachAndReattach { app, probe },
            15..=16 => Op::Store { app },
            17..=20 => Op::Reopen { app },
            21..=22 => Op::EditFile { edit, app, to },
            23 => Op::Revert,
            24..=25 => Op::Reload { app, edit, then: EDITS[self.below(EDITS.len())], to },
            26 => Op::Prewarm { first: app, apps: 1 + self.below(2) },
            27 => Op::Boot { app },
            28 => Op::Repack,
            29 => Op::RetireApp { app },
            _ => Op::Corrupt { file: self.below(1 << 16), at: self.next(), cut: self.below(4) == 0 },
        }
    }
}

/// A running app, and what the model knows of it.
struct Live {
    run: driver::Run,
    source: Source,
    called: BTreeSet<usize>,
    /// Another app was retired while this one ran: what it linked from that one's store went with it,
    /// if no publication of its own had named it yet. It runs that code still, and the next start
    /// may make it again.
    outlived: bool,
}

/// What the runs so far found: a sequence that never shares, links or patches proves nothing.
#[derive(Debug, Default)]
struct Seen {
    ops: [usize; OPS],
    linked: usize,
    compiled: usize,
    /// calls of an app that has stored nothing, linked from what another did
    adopted: usize,
    /// bodies an app's first prewarm took from what others had made
    shared: u64,
    lowered_detached: usize,
    patched: usize,
    /// edits a run takes only by a restart
    restarts: usize,
    booted: usize,
    rejected: usize,
}

struct Model {
    pool: driver::Pool,
    source: Source,
    before: Source,
    live: BTreeMap<usize, Live>,
    /// Per app and the text it was built from: the entries whose code the pool holds, and how many
    /// starts ago they were last used.
    kept: BTreeMap<(usize, Source), (BTreeSet<usize>, u32)>,
    images: BTreeMap<usize, Source>,
    /// every text an app was prewarmed from
    imaged: BTreeSet<(usize, Source)>,
}

/// An app may drop the code of a state no start used for long. The model asks for none that old.
const STARTS_KEPT: u32 = 32;

impl Model {
    /// `initializers_run`: a const's value is made by running its code, not by the evaluator.
    fn new(initializers_run: bool) -> Self {
        let pool = driver::Pool::new(initializers_run);
        pool.write(&Source::FIRST);
        Model { pool, source: Source::FIRST, before: Source::FIRST, live: BTreeMap::new(), kept: BTreeMap::new(), images: BTreeMap::new(), imaged: BTreeSet::new() }
    }

    fn save(&mut self, to: Source) {
        self.pool.write(&to);
        self.before = std::mem::replace(&mut self.source, to);
    }

    /// Each app ends as a killed process does.
    fn kill_all(&mut self) { self.live.clear(); }

    fn install(&mut self, app: usize) {
        self.live.remove(&app);
        for ((of, source), (_, starts)) in &mut self.kept {
            if *of == app { *starts = if *source == self.source.of(app) { 0 } else { *starts + 1 }; }
        }
        self.kept.retain(|_, (_, starts)| *starts < STARTS_KEPT);
        let run = self.pool.start(app).unwrap_or_else(|e| panic!("{} does not start: {e}", APPS[app]));
        self.live.insert(app, Live { run, source: self.source.clone(), called: BTreeSet::new(), outlived: false });
    }

    fn started(&mut self, app: usize) -> &mut Live {
        if !self.live.contains_key(&app) { self.install(app); }
        self.live.get_mut(&app).unwrap()
    }

    /// Calls the entry: its value is that of the text the run was built from, and code the pool
    /// holds is not made again.
    fn call(&mut self, app: usize, probe: usize, seen: &mut Seen) {
        self.started(app);
        let live = self.live.get_mut(&app).unwrap();
        let (before, linked) = (live.run.compiled(), live.run.linked());
        let got = live.run.call(probe);
        assert_eq!(got, live.source.value(app, PROBES[probe]), "{} of {} is not what its text says: {:?}{}", PROBES[probe], APPS[app], live.source, live.run.edit());
        if live.run.patched() || !live.called.insert(probe) { return; }
        let built: Vec<_> = live.run.compiled().into_iter().filter(|f| !before.contains(f)).collect();
        let of = self.kept.get(&(app, live.source.of(app)));
        if of.is_some_and(|(kept, _)| kept.contains(&probe)) {
            assert!(built.is_empty(), "{} of {} was stored, and its code is lost: {built:?} built again", PROBES[probe], APPS[app]);
        }
        if built.is_empty() { seen.linked += 1; } else { seen.compiled += 1; }
        if live.run.linked() > linked && !self.kept.keys().chain(&self.imaged).any(|(of, _)| *of == app) { seen.adopted += 1; }
    }

    fn store(&mut self, app: usize) {
        self.started(app);
        let live = self.live.get_mut(&app).unwrap();
        let stored = live.run.store();
        // An edited session's code is its own: what it stores is only ever checked by its value.
        if live.run.patched() { return; }
        let compiled = live.run.compiled();
        let stored = stored.unwrap_or_else(|e| panic!("{} stores nothing: {e}", APPS[app]));
        assert_eq!(stored, compiled.len(), "{} compiled {compiled:?} and stored {stored} of them", APPS[app]);
        if live.outlived { return; }
        self.kept.entry((app, live.source.of(app))).or_default().0.extend(&live.called);
    }

    /// Every app starts again, and links all it stored.
    fn audit(&mut self, app: usize, seen: &mut Seen) {
        if !self.live.get(&app).is_some_and(|live| live.run.patched()) { self.store(app); }
        self.install(app);
        let kept = self.kept.get(&(app, self.source.of(app))).map(|k| k.0.clone()).unwrap_or_default();
        for probe in kept { self.call(app, probe, seen); }
    }

    fn step(&mut self, op: Op, seen: &mut Seen) {
        // An edit is the whole process's: a run that took one is followed by a new process.
        let goes_on = matches!(op, Op::DemandLink { app, .. } | Op::Store { app } if self.live.get(&app).is_some_and(|l| l.run.patched()));
        if !goes_on && self.live.values().any(|l| l.run.patched()) {
            self.kill_all();
            self.pool.new_process();
        }
        match op {
            Op::Install { app } => self.install(app),
            Op::DemandLink { app, probe } => self.call(app, probe, seen),
            Op::DetachAndReattach { app, probe } => {
                seen.lowered_detached += self.started(app).run.lower_detached();
                self.call(app, probe, seen);
            }
            Op::Store { app } => self.store(app),
            Op::Reopen { app } => self.audit(app, seen),
            Op::EditFile { edit, app, to } => self.save(self.source.edited(edit, app, to)),
            Op::Revert => self.save(self.before.clone()),
            Op::Reload { app, edit, then, to } => {
                self.kill_all();
                self.install(app);
                self.call(app, 0, seen);
                for edit in [edit, then] {
                    let next = self.source.edited(edit, app, to);
                    if next == self.source { continue; }
                    self.save(next.clone());
                    let live = self.live.get_mut(&app).unwrap();
                    let took = live.run.reload(&self.pool, app, &next);
                    if took { live.source = next; seen.patched += 1; } else { seen.restarts += 1; }
                    for probe in 0..PROBES.len() { self.call(app, probe, seen); }
                    if !took { break; }
                }
            }
            Op::Prewarm { first, apps } => {
                self.kill_all();
                for app in (first..first + apps).map(|a| a % APPS.len()) {
                    let reused = self.pool.prewarm(app).unwrap_or_else(|e| panic!("prewarm of {}: {e}", APPS[app]));
                    if !self.imaged.iter().any(|(of, _)| *of == app) { seen.shared += reused; }
                    self.images.insert(app, self.source.of(app));
                    self.imaged.insert((app, self.source.of(app)));
                }
                for app in (first..first + apps).map(|a| a % APPS.len()) { self.boot(app, seen); }
            }
            Op::Boot { app } => { self.kill_all(); self.boot(app, seen); }
            Op::Repack => self.pool.repack(),
            Op::RetireApp { app } => {
                self.live.remove(&app);
                self.pool.retire(app);
                for live in self.live.values_mut() { live.outlived = true; }
                self.kept.retain(|(of, _), _| *of != app);
                self.images.remove(&app);
                self.imaged.retain(|(of, _)| *of != app);
                for app in 0..APPS.len() { self.boot_if_live_ends(app, seen); }
            }
            Op::Corrupt { file, at, cut } => {
                self.kill_all();
                let Some(damage) = self.pool.damage(file, at, cut) else { return };
                for app in 0..APPS.len() {
                    // It starts without the damaged part, or says why not. It never runs it.
                    match self.pool.start(app) {
                        Ok(mut run) => {
                            for (probe, name) in PROBES.iter().enumerate() {
                                assert_eq!(run.call(probe), self.source.value(app, name), "{name} of {} after {damage}", APPS[app]);
                            }
                            if !run.compiled().is_empty() { seen.rejected += 1; }
                        }
                        Err(_) => seen.rejected += 1,
                    }
                    if self.pool.refuses_image(app) { seen.rejected += 1; }
                }
                self.pool.repair(damage);
            }
        }
    }

    /// The image of `app` boots when it is of the current text, and then runs without a compile.
    fn boot(&mut self, app: usize, seen: &mut Seen) {
        let now = self.source.of(app);
        let Some(ran) = self.pool.boot(app).unwrap_or_else(|e| panic!("the image of {} does not boot: {e}", APPS[app])) else {
            assert_ne!(self.images.get(&app), Some(&now), "the image of {} is lost", APPS[app]);
            return;
        };
        assert!(self.imaged.contains(&(app, now.clone())), "{} booted an image of another text than {now:?}", APPS[app]);
        assert_eq!((ran.main, ran.notify, ran.compiled), (now.value(app, "main"), now.value(app, "notify"), 0), "the image of {} for {now:?}", APPS[app]);
        seen.booted += 1;
    }

    /// `boot`, where no run is up to be disturbed.
    fn boot_if_live_ends(&mut self, app: usize, seen: &mut Seen) { if self.live.is_empty() { self.boot(app, seen); } }
}

/// Says where a sequence stopped, when it did not come to its end.
struct Trace { seed: u64, ops: Vec<Op> }

impl Drop for Trace {
    fn drop(&mut self) {
        if !std::thread::panicking() { return; }
        let Trace { seed, ops } = self;
        eprintln!("pool model: seed {seed} failed at step {} ({:?}); again: RELAX_POOL_MODEL_SEEDS={seed}..{} RELAX_POOL_MODEL_STEPS={}",
            ops.len(), ops.last(), *seed + 1, ops.len());
        for (i, op) in ops.iter().enumerate() { eprintln!("  {:>3} {op:?}", i + 1); }
    }
}

fn sequence(seed: u64, steps: usize, seen: &mut Seen) {
    let mut trace = Trace { seed, ops: Vec::new() };
    let mut rng = Rng(seed);
    let mut model = Model::new(seed % 2 == 1);
    for _ in 0..steps {
        let op = rng.op();
        trace.ops.push(op);
        seen.ops[op.index()] += 1;
        model.step(op, seen);
    }
    // The end of a sequence is a restart of every app.
    if model.live.values().any(|l| l.run.patched()) { model.kill_all(); model.pool.new_process(); }
    for app in 0..APPS.len() { if model.live.contains_key(&app) { model.audit(app, seen); } }
    model.kill_all();
}

/// Runs the smoke's seeds, or those of the environment; what the smoke's did.
fn run(smoke: &[u64], steps: usize) -> Option<Seen> {
    let var = |name| std::env::var(name).ok();
    let number = |s: &str| s.trim().parse::<u64>().unwrap_or_else(|_| panic!("not a number: {s}"));
    let asked: Option<Vec<u64>> = var("RELAX_POOL_MODEL_SEEDS").map(|s| match s.split_once("..") {
        Some((a, b)) => (number(a)..number(b)).collect(),
        None => (0..number(&s)).collect(),
    });
    let steps = var("RELAX_POOL_MODEL_STEPS").map_or(steps, |s| number(&s) as usize);
    let whole = asked.is_none();
    let mut seen = Seen::default();
    let t = std::time::Instant::now();
    for seed in asked.unwrap_or_else(|| smoke.to_vec()) { sequence(seed, steps, &mut seen); }
    eprintln!("pool model: {seen:?} in {:.2} s", t.elapsed().as_secs_f64());
    whole.then_some(seen)
}

#[test]
fn pool_operations_keep_what_the_model_expects() {
    isolated_test!(pool_operations_keep_what_the_model_expects);
    let Some(seen) = run(&[1, 3, 7, 53], 24) else { return };
    assert!(seen.ops.iter().all(|&n| n > 0), "an operation the smoke seeds never do: {seen:?}");
    assert!(seen.linked > 0 && seen.compiled > 0 && seen.adopted > 0 && seen.shared > 0 && seen.lowered_detached > 0 && seen.patched > 0
        && seen.booted > 0 && seen.rejected > 0, "the smoke seeds miss a path: {seen:?}");
}

/// The operations on the pool as it is now. The only part that names its types.
mod driver {
    use super::{Source, APPS, FEATURES, PROBES, VENDOR};
    use crate::cache::pool_gc::{CompactPolicy, GcPolicy};
    use crate::cache::pool_desktop::DesktopPool;
    use crate::cache::pool_pack::PoolOpError;
    use crate::cache::pool_publish::{PoolPublisher, PublishOutcome, PublishRequest};
    use crate::cache::pool_runtime::{attach_desktop, desktop, desktop_key, host_abi_flags, DesktopLaunch, LivePoolSession};
    use crate::cache::{Cache, CacheCell, Mode, OpenFrom, PoolBackendMode};
    use crate::jit::{self, FnKey, Unit};
    use crate::owner::{call, Class};
    use crate::program::{DefId, Program};
    use crate::reload;
    use crate::run::desktop_pool_tests::Checkout;
    use relax_pool_wire::{recipe::AppKey, Digest32, NeverCancel, SourceFence};
    use std::path::PathBuf;
    use std::sync::Arc;

    pub(super) struct Pool {
        checkout: Checkout,
        initializers_run: bool,
        /// the apps the pool was asked to keep
        keys: std::cell::RefCell<Vec<(usize, AppKey)>>,
    }

    /// What a damaged file was.
    pub(super) struct Damage { path: PathBuf, bytes: Vec<u8>, at: usize, cut: bool }

    impl std::fmt::Display for Damage {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            let what = if self.cut { "a cut at" } else { "a flipped bit in byte" };
            write!(f, "{what} {} of {} in {}", self.at, self.bytes.len(), self.path.file_name().unwrap().to_string_lossy())
        }
    }

    pub(super) struct Ran { pub main: u64, pub notify: u64, pub compiled: u64 }

    fn named(prog: &Program, krate: u32, name: &str) -> DefId {
        (0..prog.defs.len() as u32).map(DefId).find(|&d| prog.def(d).krate == krate && prog.name(d) == name).unwrap()
    }

    fn enter(unit: &mut Unit, slot: u32) -> u64 {
        let up = unit as *mut Unit;
        let entry = unit.entry(slot);
        // SAFETY: the unit stays where it is through the call, and every slot asked for is a probe's.
        unsafe {
            jit::set_runtime_unit(up);
            crate::domain::enter((*up).syms.dom0());
            let value = std::mem::transmute::<usize, unsafe extern "C" fn() -> u64>(entry as usize)();
            jit::clear_runtime_unit_for_test(up);
            value
        }
    }

    impl Pool {
        pub fn new(initializers_run: bool) -> Self {
            crate::borrowck::lazy::disable_gandalf();
            PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
            let checkout = Checkout::new();
            crate::dirs::set_workspace_dir(checkout.path().into());
            std::fs::write(checkout.0.join("Cargo.toml"), "[workspace]\n").unwrap();
            std::fs::create_dir_all(checkout.0.join(".cargo/registry")).unwrap();
            std::fs::write(checkout.0.join(".cargo/registry/vendor.rs"), VENDOR).unwrap();
            Pool { checkout, initializers_run, keys: Default::default() }
        }

        pub fn write(&self, source: &Source) {
            let write = |file: &str, text: String| {
                let path = self.checkout.0.join(file);
                if std::fs::read(&path).ok().as_deref() != Some(text.as_bytes()) { std::fs::write(path, text).unwrap(); }
            };
            write("base.rs", source.base());
            for (i, app) in APPS.iter().enumerate() { write(&format!("{app}.rs"), source.app(i)); }
        }

        /// The process an edit was applied in is over.
        pub fn new_process(&self) {
            // SAFETY: every unit of the test ended before.
            unsafe { crate::reload::reset_statics(); }
        }

        fn session(&self, precompile: bool) -> Arc<crate::Session> {
            let mut session = crate::Session::default();
            if self.initializers_run && !precompile { session.options.ctfe = crate::options::Ctfe::Off; }
            session.options.tier1 = true;
            session.options.live = true;
            session.options.tyck_ahead = false;
            Arc::new(session)
        }

        fn load(&self, app: usize, precompile: bool) -> (Program, crate::tcx::Tcx, u32) {
            // (what the start before read is none of this one's)
            crate::sip::reset_late();
            let session = self.session(precompile);
            let mut prog = Program::new(&session);
            let file = |name: &str| self.checkout.0.join(name).to_str().unwrap().to_owned();
            let plain = crate::cfg::CfgSet::host(&session, &[]);
            let features: Vec<String> = FEATURES[app].iter().map(|f| f.to_string()).collect();
            let vendor = prog.load_crate("vendor", &file(".cargo/registry/vendor.rs"), 2021, plain.clone(), vec![]).unwrap();
            let base = prog.load_crate("base", &file("base.rs"), 2021, crate::cfg::CfgSet::host(&session, &features), vec![]).unwrap();
            let deps = [vendor, base].map(|k| (prog.crates[k as usize].name, k)).to_vec();
            let root = prog.load_crate(APPS[app], &file(&format!("{}.rs", APPS[app])), 2021, plain, deps).unwrap();
            prog.resolve_imports();
            let mut tcx = crate::tcx::Tcx::new();
            tcx.collect(&prog);
            assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
            (prog, tcx, root)
        }

        fn launch_of(app: usize, prog: &Program, root: u32) -> DesktopLaunch<'static> {
            DesktopLaunch { app: APPS[app], mode: "run", root, abi_flags: host_abi_flags(&prog.session.options) }
        }

        pub fn start(&self, app: usize) -> Result<Run, String> {
            let (prog, tcx, root) = self.load(app, false);
            let mut cache = Cache::open_from(&OpenFrom::from_boot(&prog, &tcx, &[], None), Mode::On, self.checkout.0.join("run"), None)?;
            let session = attach_desktop(&mut cache, &self.checkout.0, &prog, &Self::launch_of(app, &prog, root))?.ok_or("no store")?;
            self.note_key(app, &prog, root);
            let defs = PROBES.map(|name| named(&prog, root, name));
            let settle = named(&prog, root, "settle");
            Ok(call(Class::Program, || {
                let tables = Unit::alloc_tables(&prog, 0, &[]);
                let mut unit = Unit::assemble(prog, tcx, 0, vec![], tables, false);
                unit.cache = Some(Box::new(CacheCell::new(cache)));
                let slots = defs.map(|d| unit.fn_id(FnKey::Inst(d, vec![])));
                let settle = unit.fn_id(FnKey::Inst(settle, vec![]));
                let up = &mut *unit as *mut Unit;
                // SAFETY: this is the unit's owner, and the unit stays where it is.
                unsafe {
                    // The first call lowered decides whether the session stores code: here its cache is in place.
                    jit::set_runtime_unit(up);
                    jit::build_rir(up, settle).unwrap();
                    jit::clear_runtime_unit_for_test(up);
                }
                Run { unit, slots, session, stored: 0, edit: None }
            }))
        }

        /// A pool names an app by what built it: a start and a prewarm have their own options.
        fn note_key(&self, app: usize, prog: &Program, root: u32) {
            let key = desktop_key(prog, &Self::launch_of(app, prog, root)).unwrap();
            let mut keys = self.keys.borrow_mut();
            if !keys.contains(&(app, key)) { keys.push((app, key)); }
        }

        /// The app's whole reach at the release tier, in one publication; the bodies it found made.
        pub fn prewarm(&self, app: usize) -> Result<u64, String> {
            let (prog, tcx, root) = self.load(app, true);
            self.note_key(app, &prog, root);
            let mut cache = Cache::open_pool_from(OpenFrom::from_boot(&prog, &tcx, &[], None), Mode::On, None)?;
            let live = attach_desktop(&mut cache, &self.checkout.0, &prog, &Self::launch_of(app, &prog, root))?.ok_or("no store")?;
            let (main, notify) = (named(&prog, root, "main"), named(&prog, root, "notify"));
            let facts = crate::codedb::GraphFacts { root, ..Default::default() };
            let (mut unit, writer) = call(Class::Program, || {
                let mut tables = Unit::alloc_tables(&prog, 0, &[]);
                tables.cache_target_only = true;
                let mut unit = Unit::assemble(prog, tcx, 0, vec![], tables, false);
                let writer = live.record_desktop(&mut cache, &mut unit, self.checkout.path(), &[], facts, main, desktop::WINDOW_HOST, &[notify],
                    desktop::GraphStart::new(std::time::SystemTime::now()));
                unit.cache = Some(Box::new(CacheCell::new(cache)));
                (unit, writer)
            });
            unit.retired = true;
            let (recorder, roots, recording) = writer?.precompile(None)?;
            recording.finish()?;
            live.begin_precompile(&recorder, &unit, &roots, false)?;
            let walk = jit::cache_target::DesktopWalk::new(&unit, &recorder);
            let up = &mut *unit as *mut Unit;
            // SAFETY: the unit stays where it is until every worker has joined, and runs no code.
            let built = unsafe {
                jit::set_runtime_unit(up);
                let built = jit::try_precompile_o3_parallel_into(up, &roots, 1, &|| Ok(false), &|_| {}, Some(&walk));
                jit::clear_runtime_unit_for_test(up);
                built?.0
            };
            let mut pending = call(Class::Program, || live.prepare_desktop(&unit))?;
            assert!(pending.take_unbuilt().is_empty(), "the walk missed what the app reaches");
            let retire = pending.certify_precompile()?;
            retire();
            let stored = live.publish_desktop(pending.finish()?)? as u64;
            assert_eq!(stored, built.visited, "a body the walk made is not in the image");
            live.collect_precompile()?;
            Ok(built.linked_from_cache)
        }

        fn find(&self, app: usize) -> Result<Option<(desktop::Candidate, Arc<crate::Session>)>, String> {
            crate::sip::reset_late();
            let session = self.session(true);
            Ok(desktop::Candidate::find(self.checkout.path(), APPS[app], &[], &session, false, None)?.map(|boot| (boot, session)))
        }

        /// None: no image of the app is of the text on disk.
        pub fn boot(&self, app: usize) -> Result<Option<Ran>, String> {
            let Some((boot, session)) = self.find(app)? else { return Ok(None) };
            jit::jit_obs().reset();
            let mut out = boot.launch(&session)?;
            out.unit.retired = true;
            // (a miss would wait for a front no one loads)
            let gate = Arc::downgrade(&out.unit.hydrate);
            out.unit.hydrate.set_on_urgent(Box::new(move || gate.upgrade().unwrap().mark_failed("the image misses a body".into())));
            let (main, notify) = (enter(&mut out.unit, out.main), enter(&mut out.unit, out.callbacks[0]));
            let counts = jit::jit_obs().snapshot().counters;
            Ok(Some(Ran { main, notify, compiled: counts.fns_compiled + counts.frontend_starts + counts.genuine_misses }))
        }

        /// Whether the app has an image for the text on disk that does not launch.
        pub fn refuses_image(&self, app: usize) -> bool {
            match self.find(app) {
                Ok(None) => false,
                Ok(Some((boot, session))) => match boot.launch(&session) {
                    Ok(mut out) => { out.unit.retired = true; false }
                    Err(_) => true,
                },
                Err(_) => true,
            }
        }

        fn root(&self) -> Option<PathBuf> { crate::run::desktop_pool_root(self.checkout.path(), false).ok() }

        fn write_pool(&self, write: impl FnOnce(&PoolPublisher<DesktopPool>, PublishRequest<'static>)) {
            let Some(root) = self.root() else { return };
            let publisher = crate::store::desktop_pool(&root).unwrap();
            let source = SourceFence { sequence: publisher.source_sequence(), seal: Digest32([1; 32]) };
            write(&publisher, PublishRequest { source, overlay_gen: 0, attempts: 16, cancel: &NeverCancel });
        }

        /// The live records of packs with any dead ones go into new packs, and what nothing names goes.
        pub fn repack(&self) {
            self.write_pool(|pool, request| {
                let outcome = pool.retire_previous(request);
                assert!(matches!(outcome, PublishOutcome::Committed(_)), "{outcome:?}");
                let policy = CompactPolicy { dead_ratio: (1, 1000), ..Default::default() };
                let outcome = pool.run_gc_and_compact(request, &GcPolicy { sweep: true, measure_dead: true }, Some(&policy));
                assert!(matches!(outcome, PublishOutcome::Committed(_)), "{outcome:?}");
            });
        }

        pub fn retire(&self, app: usize) {
            let keys: Vec<_> = self.keys.borrow().iter().filter(|k| k.0 == app).map(|k| k.1).collect();
            self.write_pool(|pool, request| for key in keys {
                let outcome = pool.retire_app(request, key);
                // (an app that never stored has nothing to retire)
                assert!(matches!(outcome, PublishOutcome::Committed(_) | PublishOutcome::Failed { error: PoolOpError::NoApp { .. }, committed: None }), "{outcome:?}");
            });
            // The bytes go too: what another app still names must not be among them.
            self.repack();
        }

        /// None: the pool has no file yet. The files are taken by kind and size: their names differ
        /// from run to run.
        pub fn damage(&self, file: usize, at: u64, cut: bool) -> Option<Damage> {
            let mut files = Vec::new();
            let mut dirs = vec![self.root()?];
            while let Some(dir) = dirs.pop() {
                for entry in std::fs::read_dir(dir).unwrap().map(Result::unwrap) {
                    let (path, meta) = (entry.path(), entry.metadata().unwrap());
                    let kind = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_owned();
                    if meta.is_dir() { dirs.push(path); } else if matches!(&*kind, "pack" | "idx" | "bin") && meta.len() > 0 { files.push((kind, meta.len(), path)); }
                }
            }
            files.sort();
            let (_, len, path) = files.get(file.checked_rem(files.len())?)?.clone();
            let bytes = std::fs::read(&path).unwrap();
            let at = (at % len) as usize;
            let mut damaged = bytes.clone();
            if cut { damaged.truncate(at); } else { damaged[at] ^= 1; }
            Self::replace(&path, &damaged);
            Some(Damage { path, bytes, at, cut })
        }

        pub fn repair(&self, damage: Damage) { Self::replace(&damage.path, &damage.bytes); }

        /// A new file under the name: the old one may still be mapped.
        fn replace(path: &std::path::Path, bytes: &[u8]) {
            std::fs::remove_file(path).unwrap();
            std::fs::write(path, bytes).unwrap();
        }
    }

    pub(super) struct Run {
        unit: Box<Unit>,
        slots: [u32; PROBES.len()],
        session: Arc<LivePoolSession>,
        stored: usize,
        /// what the reload said
        edit: Option<String>,
    }

    impl Run {
        fn cache(&self) -> &Cache {
            // SAFETY: the test owns the run, and nothing works on its cache between two operations.
            unsafe { &*self.unit.cache.as_ref().unwrap().get() }
        }

        pub fn call(&mut self, probe: usize) -> u64 { enter(&mut self.unit, self.slots[probe]) }

        /// Whether the run took an edit, or was asked to.
        pub fn patched(&self) -> bool { self.edit.is_some() }

        pub fn edit(&self) -> &str { self.edit.as_deref().unwrap_or("") }

        /// The functions this run compiled: the others with code were linked.
        pub fn compiled(&self) -> Vec<String> {
            let cache = self.cache();
            self.unit.fns.iter().enumerate().filter(|(i, f)| f.is_compiled() && !cache.linked_key.contains_key(&(*i as u32)))
                .map(|(i, f)| format!("{}#{i}", f.name())).collect()
        }

        pub fn linked(&self) -> usize { self.cache().linked_key.len() }

        /// Lowers the entries without code while the cache is out of the unit, as it is whenever its
        /// owner works on it: how many.
        pub fn lower_detached(&mut self) -> usize {
            let slots: Vec<u32> = self.slots.iter().copied().filter(|&s| !self.unit.fns[s as usize].is_compiled()).collect();
            call(Class::Program, || {
                let up = &mut *self.unit as *mut Unit;
                // SAFETY: this is the unit's owner, and the unit stays where it is.
                unsafe {
                    jit::set_runtime_unit(up);
                    let cache = (*up).cache.take();
                    let lowered: Vec<_> = slots.iter().map(|&slot| jit::build_rir(up, slot)).collect();
                    (*up).cache = cache;
                    jit::clear_runtime_unit_for_test(up);
                    for r in lowered { r.unwrap(); }
                }
            });
            slots.len()
        }

        /// How many bodies the run stored so far, with those it now had to store.
        pub fn store(&mut self) -> Result<usize, String> {
            let Run { unit, session, .. } = self;
            let write = call(Class::Program, || {
                unit.flush_cache_records();
                // SAFETY: as in `cache`, on the program's owner.
                session.snapshot(unsafe { &mut *unit.cache.as_ref().unwrap().get() })
            });
            let Some(mut write) = write else { return Ok(self.stored) };
            self.stored = write.store()?;
            let (stores, batch) = write.reopened().ok_or("the store does not open again")?;
            call(Class::Program, || unsafe { &mut *self.unit.cache.as_ref().unwrap().get() }.reopen_stores(stores, batch));
            Ok(self.stored)
        }

        /// Whether the running code is that of `to` now. False: some of it waits for a restart.
        pub fn reload(&mut self, checkout: &Pool, app: usize, to: &Source) -> bool {
            let mut edits = Vec::new();
            for (name, text) in [("base.rs".to_owned(), to.base()), (format!("{}.rs", APPS[app]), to.app(app))] {
                let path = checkout.checkout.0.join(name).to_str().unwrap().to_owned();
                let (path, file) = self.unit.prog.current_source_files(|p| p == path).into_iter().next().unwrap();
                if self.unit.prog.files[file as usize].src[..] != *text.as_bytes() { edits.push(reload::Edit { file, path, src: text.into_bytes() }); }
            }
            let up = &mut *self.unit as *mut Unit;
            // SAFETY: the live transaction owns the unit until it returns.
            let patch = unsafe {
                jit::set_runtime_unit(up);
                let patch = reload::apply_update(up, edits);
                jit::clear_runtime_unit_for_test(up);
                patch
            };
            assert_ne!(patch.rung, reload::Rung::Refuse, "{:?}", patch.lines);
            self.edit = Some(format!("; reload: {} of {:?}, {:?}", patch.rung.name(), patch.names, patch.lines));
            // (a patch of what needs no restart says what it kept)
            patch.rung == reload::Rung::Patch && !patch.lines.iter().any(|l| l.starts_with(reload::HELD))
        }
    }

    /// It ends as a killed process does: what it did not store is gone, and no other run stops with it.
    impl Drop for Run { fn drop(&mut self) { self.unit.retired = true; } }
}
