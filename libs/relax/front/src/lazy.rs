//! A conservative demand closure, completed before dense program IDs are assigned.
//! This is a child of preload so discovery uses exactly its module/cfg scanner.
use super::*;
use std::collections::{BTreeMap, BTreeSet};
#[path = "demand.rs"]
pub(super) mod demand;
#[path = "rs_items.rs"]
pub(crate) mod items;
use demand::Names;
#[path = "plan_close.rs"]
mod plan_close;
#[path = "plan_outline.rs"]
mod plan_outline;
use plan_outline::{Outline, Outlined, PlanCx};
#[path = "demand_part.rs"]
mod part;
pub use part::DemandPart;

#[derive(Clone)]
pub struct FileIndex {
    pub ci: usize,
    pub path: String,
    pub module: String,
    pub names: BTreeSet<String>,
    pub glob_names: BTreeSet<String>,
    pub impls: Vec<(Option<String>, String)>,
    pub blankets: BTreeSet<String>,
    pub force: bool,
}

/// A certified demand closure. Per-file index projections are retained beside
/// their paths; a warm load decodes these rather than indexing again.
#[derive(Clone, Default)]
pub struct DemandImage {
    pub graph: u128,
    pub fingerprint: u128,
    pub inputs: Vec<(String, u128)>,
    pub probes: Vec<(String, bool)>,
    pub late_inputs: Vec<(String, u8, String, u128)>,
    pub files: Vec<FileIndex>,
    pub reached: BTreeSet<(usize, String)>,
    pub opaque_crates: usize,
    /// A load-order Rust prefix retained in full to overlap collection and lowering.
    pub eager_prefix: usize,
    pub parts: Vec<Arc<DemandPart>>,
    pub(crate) recording: Option<Arc<part::Recording>>,
}

#[derive(Default)]
struct EarlyCrates {
    prefix: std::sync::atomic::AtomicUsize,
    notify: std::sync::OnceLock<Box<dyn Fn() + Send + Sync>>,
    /// wakes `PendingPlan::wait_progress` (a publication or the plan's completion)
    wake: (relax_session::sync::Mutex<()>, relax_session::sync::Condvar),
}
impl EarlyCrates {
    fn publish(&self, prefix: usize) {
        self.prefix.fetch_max(prefix, std::sync::atomic::Ordering::Release);
        if let Some(notify) = self.notify.get() { notify(); }
        self.wake_all();
    }
    fn wake_all(&self) {
        let _g = self.wake.0.lock().unwrap_or_else(|e| e.into_inner());
        self.wake.1.notify_all();
    }
}

pub type CfgBarrier = Arc<dyn Fn() -> Result<Vec<CfgSet>, String> + Send + Sync>;

/// Cold planning runs on a preload worker. A conservative Rust-only prefix can
/// collect once its expansion surfaces are published.
/// The final closure retains that prefix in full. A restored certificate is
/// ready synchronously so ordinary crate-image restoration remains unchanged.
pub struct PendingPlan {
    cfg_barrier: Option<CfgBarrier>,
    resolved_crates: std::sync::OnceLock<Vec<PreCrate>>,
    pending_crates: Vec<PreCrate>,
    pending_contexts: Vec<Arc<crate::source_context::Context>>,
    plan: std::sync::OnceLock<Plan>,
    /// A thread is making the plan, or made it.
    started: std::sync::atomic::AtomicBool,
    early: EarlyCrates,
    parts: Option<crate::crate_image::DemandParts>,
    /// the stored plan of an earlier load, taken over without planning (`carried`): its inputs
    /// and probes are that load's, not this one's
    carried: bool,
    /// planned again for its outline (outline_macros), when `plan` is a restored one
    outlined: std::sync::OnceLock<Plan>,
    /// the planning thread panicked (`complete`): no plan comes from it, and its waiters fail
    failed: std::sync::atomic::AtomicBool,
}
impl PendingPlan {
    /// The plan an earlier load of these crates recorded (`image`), taken as it is: an edited start
    /// whose last crate is unchanged and was selected in full loads every crate in full whatever
    /// the edit (a full selection is always a sound one), so nothing is planned. Its parts stay
    /// the stored ones (the next plan validates them by their own inputs).
    pub fn carried(crates: &[PreCrate], contexts: Vec<Arc<crate::source_context::Context>>, image: Arc<DemandImage>) -> Self {
        let pending = Self { cfg_barrier: None, resolved_crates: Default::default(), pending_crates: crates.to_vec(), pending_contexts: contexts, plan: std::sync::OnceLock::new(), started: Default::default(), early: EarlyCrates::default(), parts: None, carried: true, outlined: std::sync::OnceLock::new(), failed: Default::default() };
        let plan = Plan::build(&pending.pending_crates, pending.pending_contexts.clone(), Some(image), &pending.early, None);
        let _ = pending.plan.set(plan);
        pending
    }
    pub fn is_carried(&self) -> bool { self.carried }
    pub fn new(crates: &[PreCrate], contexts: Vec<Arc<crate::source_context::Context>>, images: Option<&dyn crate::crate_image::CrateImages>, parallel: bool) -> Self {
        let image = if crates.iter().any(|c| c.cfg.session.runtime.lazy_verify) { None }
            else { images.and_then(|images| images.demand_image(crates, recipe_identity(crates))) };
        // an edited start whose stored plan selected everything: that plan, not a new closure
        // over every crate (nor its parts encoded again)
        if image.is_none() && !crates.iter().any(|c| c.cfg.session.runtime.lazy_verify) {
            if let Some(stored) = images.and_then(|images| images.carried_demand_image(crates)) {
                if trace() { eprintln!("boot-trace: demand plan carried: its inputs changed, it selected every file"); }
                return Self::carried(crates, contexts, stored);
            }
        }
        let parts = if image.is_none() && crates.first().is_some_and(|c| c.cfg.session.options.rs_lazy)
            && !crates.iter().any(|c| c.cfg.session.runtime.lazy_verify) {
            images.and_then(|i| i.demand_parts(crates, recipe_identity(crates)))
        } else { None };
        let pending = Self { cfg_barrier: None, resolved_crates: Default::default(), pending_crates: crates.to_vec(), pending_contexts: contexts, plan: std::sync::OnceLock::new(), started: Default::default(), early: EarlyCrates::default(), parts, carried: false, outlined: std::sync::OnceLock::new(), failed: Default::default() };
        // The crates selected in full (Plan::build) are known before planning.
        pending.early.publish(selected_prefix(crates, pending.parts.as_ref()));
        if image.is_some() || !parallel {
            let plan = Plan::build(&pending.pending_crates, pending.pending_contexts.clone(), image, &pending.early, pending.parts.as_ref());
            let _ = pending.plan.set(plan);
        }
        pending
    }
    pub fn new_streaming(crates: &[PreCrate], contexts: Vec<Arc<crate::source_context::Context>>, first_pending: usize, barrier: CfgBarrier) -> Self {
        let pending = Self { cfg_barrier: Some(barrier), resolved_crates: Default::default(),
            pending_crates: crates.to_vec(), pending_contexts: contexts, plan: Default::default(),
            started: Default::default(), early: Default::default(), parts: None, carried: false,
            outlined: Default::default(), failed: Default::default() };
        pending.early.publish(selected_prefix(crates, None).min(first_pending));
        pending
    }

    pub(super) fn publish_unlocked_prefix(&self, prefix: usize) {
        let prefix = prefix.min(selected_prefix(&self.pending_crates, None));
        if prefix > self.early_prefix() { self.early.publish(prefix); }
    }

    pub(super) fn fail(&self) {
        self.failed.store(true, std::sync::atomic::Ordering::Release);
        self.early.wake_all();
    }

    fn resolve_cfgs(&self) -> Result<(), String> {
        if let Some(barrier) = &self.cfg_barrier {
            if self.resolved_crates.get().is_none() {
                let cfgs = barrier()?;
                let mut crates = self.pending_crates.clone();
                assert_eq!(cfgs.len(), crates.len());
                for (c, cfg) in crates.iter_mut().zip(cfgs) { c.cfg = cfg; }
                let _ = self.resolved_crates.set(crates);
            }
        }
        Ok(())
    }

    /// Plans on this thread (the pool's planning thread). A panic here is the plan's failure:
    /// its waiters are woken and fail (`failed`), none waits for a plan nobody makes.
    pub fn complete(&self) {
        struct Failing<'a>(&'a PendingPlan);
        impl Drop for Failing<'_> {
            fn drop(&mut self) {
                if std::thread::panicking() {
                    self.0.fail();
                }
            }
        }
        let _failing = Failing(self);
        if self.resolve_cfgs().is_err() {
            self.fail();
            return;
        }
        let _reads = self.pending_contexts.first().map(|c| c.bind_source_reads());
        let _ = std::ops::Deref::deref(self);
        self.early.wake_all();
        // The allocator's free pages go back to the system now that the plan is ready: on a large
        // app's cold load about 0.6 GB is free then (parse and planning churn) and still resident,
        // under the load's peak. On this thread, whose work is done.
        let (r0, t) = (if trace() { crate::memstat::resident() } else { 0 }, std::time::Instant::now());
        crate::memstat::trim();
        if trace() { eprintln!("boot-trace: plan ready, heap trimmed: rss {} -> {} MB in {:.1} ms", r0 >> 20, crate::memstat::resident() >> 20, t.elapsed().as_secs_f64() * 1e3); }
    }
    /// Planning panicked: on the planning thread (`complete`), or on a writer that made the plan (`settle`).
    pub fn failed(&self) -> bool { self.failed.load(std::sync::atomic::Ordering::Acquire) }
    pub fn ready(&self) -> Option<&Plan> { self.plan.get() }
    /// The plan for a caller off the compiler's owner thread that needs it made (a graph writer):
    /// made here when no thread is making it, as a dereference would; else waited for on the
    /// plan's condvar (never polled). None: its planning failed.
    pub fn settle(&self) -> Option<&Plan> { self.settle_with(None) }
    /// `settle`, calling `report` with the time waited so far each `every` it waits for another
    /// thread's planning (an exit says it waits instead of hanging silently). A report never ends
    /// the wait.
    pub fn settle_reporting(&self, every: std::time::Duration, report: &mut dyn FnMut(std::time::Duration)) -> Option<&Plan> {
        self.settle_with(Some((every, report)))
    }
    fn settle_with(&self, mut report: Option<(std::time::Duration, &mut dyn FnMut(std::time::Duration))>) -> Option<&Plan> {
        let start = std::time::Instant::now();
        // a deadline, not each wait's timeout: the early publications wake the condvar often
        let mut next = report.as_ref().map(|(every, _)| start + *every);
        loop {
            if let Some(plan) = self.ready() { return Some(plan); }
            if self.failed() { return None; }
            if !self.started.load(std::sync::atomic::Ordering::Acquire) {
                // made here: a panic is the plan's failure, as on its planning thread (`complete`),
                // so no writer makes it again and again
                if self.resolve_cfgs().is_err() { self.fail(); return None; }
                return match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| std::ops::Deref::deref(self))) {
                    Ok(plan) => Some(plan),
                    Err(_) => {
                        self.failed.store(true, std::sync::atomic::Ordering::Release);
                        self.early.wake_all();
                        None
                    }
                };
            }
            let mut g = self.early.wake.0.lock().unwrap_or_else(|e| e.into_inner());
            while self.ready().is_none() && !self.failed() {
                let Some(at) = next else {
                    g = self.early.wake.1.wait(g).unwrap_or_else(|e| e.into_inner());
                    continue;
                };
                let now = std::time::Instant::now();
                if now >= at {
                    // reported without the condvar's lock, then checked again from the top
                    drop(g);
                    if let Some((every, report)) = report.as_mut() {
                        report(start.elapsed());
                        next = Some(at + *every);
                    }
                    break;
                }
                g = self.early.wake.1.wait_timeout(g, at - now).map(|(g, _)| g).unwrap_or_else(|e| e.into_inner().0);
            }
        }
    }
    /// The macro definitions the outline of crate `ci` found, its expansions' included (what
    /// the raw scan a crate's files parse against lacks). Waits for the plan. A restored plan
    /// (an earlier load's, whose inputs the sources still match) holds no outline: the crates
    /// are planned again for it, once, from their sources as they are now.
    pub(crate) fn outline_macros(&self, ci: usize) -> Option<Vec<crate::macros::MacroRef>> {
        self.resolve_cfgs().ok()?;
        if let Some(defs) = std::ops::Deref::deref(self).image.outline_macros(ci) {
            return Some(defs);
        }
        self.outlined.get_or_init(|| Plan::build(self.crates(), self.pending_contexts.clone(), None, &EarlyCrates::default(), None))
            .image.outline_macros(ci)
    }
    /// The imports the outline's expansions of crate `ci` wrote, with outline_macros' plan.
    pub(crate) fn outline_expansions(&self, ci: usize) -> Option<Arc<HashMap<(String, String), Vec<crate::macros::ExpUse>>>> {
        self.resolve_cfgs().ok()?;
        if let Some(uses) = std::ops::Deref::deref(self).image.outline_expansions(ci) {
            return Some(uses);
        }
        self.outlined.get_or_init(|| Plan::build(self.crates(), self.pending_contexts.clone(), None, &EarlyCrates::default(), None))
            .image.outline_expansions(ci)
    }
    /// The crates' source contexts (the plan's own, without waiting for it).
    pub fn contexts(&self) -> &[Arc<crate::source_context::Context>] { &self.pending_contexts }
    /// The crates the plan is for (without waiting for it).
    pub fn crates(&self) -> &[PreCrate] { self.resolved_crates.get().unwrap_or(&self.pending_crates) }
    /// How many load-order crates are selected in full so far (`eagerly_selected`).
    pub fn early_prefix(&self) -> usize { self.early.prefix.load(std::sync::atomic::Ordering::Acquire) }
    /// Waits until the early prefix passes `seen` or the plan is complete (a caller that needs
    /// the selection of a crate: its early selection, or the plan's).
    pub fn wait_progress(&self, seen: usize) {
        let mut g = self.early.wake.0.lock().unwrap_or_else(|e| e.into_inner());
        while self.ready().is_none() && self.early_prefix() <= seen {
            if self.failed() { panic!("the demand plan failed on its thread: the selection past its first {seen} crates never comes"); }
            // (re-checked now and then: a plan made by another dereference wakes nobody)
            g = self.early.wake.1.wait_timeout(g, std::time::Duration::from_millis(20)).unwrap_or_else(|e| e.into_inner()).0;
        }
    }
    pub fn eagerly_selected(&self, ci: usize) -> bool {
        ci < self.early.prefix.load(std::sync::atomic::Ordering::Acquire)
    }
    pub fn on_early_publish(&self, notify: impl Fn() + Send + Sync + 'static) {
        let _ = self.early.notify.set(Box::new(notify));
    }
    pub fn skips(&self, root: &str, test: bool, path: &str) -> bool {
        let ci = self.crates().iter().position(|c| c.root == root && c.cfg.holds("test") == test);
        self.skips_at(ci, root, test, path)
    }

    pub(super) fn skips_at(&self, ci: Option<usize>, root: &str, test: bool, path: &str) -> bool {
        if !self.pending_crates.first().is_some_and(|c| c.cfg.session.options.rs_lazy) { return false; }
        // RELAX_LAZY_DEFER forces these files into the post-boot loader.
        if forced_deferral(path) { return true; }
        !ci.is_some_and(|ci| self.eagerly_selected(ci)) && std::ops::Deref::deref(self).skips(root, test, path)
    }
}
impl std::ops::Deref for PendingPlan {
    type Target = Plan;
    fn deref(&self) -> &Plan {
        if let Some(plan) = self.plan.get() { return plan; }
        let plan = self.plan.get_or_init(|| {
            self.started.store(true, std::sync::atomic::Ordering::Release);
            // an unwind leaves the plan unmade and nobody making it: a waiter (`settle`) makes it
            // then. Not the plan's failure: that is its planning thread's (`complete`) or a
            // writer's (`settle`), and an unwind here may be a preemption the caller retries
            struct Unwound<'a>(&'a PendingPlan);
            impl Drop for Unwound<'_> {
                fn drop(&mut self) {
                    if std::thread::panicking() {
                        self.0.started.store(false, std::sync::atomic::Ordering::Release);
                        self.0.early.wake_all();
                    }
                }
            }
            let _unwound = Unwound(self);
            self.resolve_cfgs().unwrap_or_else(|e| panic!("build scripts: {e}"));
            Plan::build(self.crates(), self.pending_contexts.clone(), None, &self.early, self.parts.as_ref())
        });
        self.early.wake_all();
        plan
    }
}

pub struct Plan {
    pub crates: Vec<PreCrate>,
    pub contexts: Vec<Arc<crate::source_context::Context>>,
    pub probes: Vec<(String, bool)>,
    pub image: Arc<DemandImage>,
    indexed: BTreeSet<(usize, String)>,
    reached: BTreeSet<(usize, String)>,
    selection: Vec<u128>,
}

impl Plan {
    fn build(crates: &[PreCrate], contexts: Vec<Arc<crate::source_context::Context>>, image: Option<Arc<DemandImage>>, early: &EarlyCrates, stored: Option<&crate::crate_image::DemandParts>) -> Self {
        let _mem = crate::memstat::tag(crate::memstat::Tag::Planner);
        let rust_lazy = crates.first().is_some_and(|c| c.cfg.session.options.rs_lazy);
        let profile = crate::why::enabled() || crates.first().is_some_and(|c| c.cfg.session.runtime.profile);
        let _profile = crate::load_profile::span(profile, "rust-demand", "load");
        let graph = recipe_identity(crates);
        if !crates.iter().any(|c| c.cfg.session.runtime.lazy_verify) {
            if let Some(image) = image {
                let indexed = image.files.iter().map(|f| (f.ci, f.path.clone())).collect::<BTreeSet<_>>();
                early.publish(image.eager_prefix);
                let mut plan = Self { crates: crates.to_vec(), contexts,
                    probes: image.probes.clone(),
                    reached: image.reached.clone(), indexed, image, selection: Vec::new() };
                plan.set_selection_identities();
                if profile {
                    eprintln!("rust-lazy: reached={} total={} opaque_scopes={}", plan.reached.len(), plan.indexed.len(), plan.image.opaque_crates);
                    eprintln!("rust-lazy: restored demand; indexes=0 schemas=0");
                    plan.report_counts();
                }
                return plan;
            }
        }
        if profile {
            if let Some(c) = crates.last() { eprintln!("context-graph-root: {:?}", c.root); }
            for c in crates {
                let deps: Vec<_> = c.image_deps.iter().filter_map(|&i| crates.get(i)).map(|c| c.root.clone()).collect();
                eprintln!("context-crate: {:?} {:?}", c.root, deps);
            }
        }
        let previous = stored.map(|parts| (parts.load)()).unwrap_or_default();
        let predecoded = demand::Predecoded::start(previous.clone(), jobs());
        let dependency_names = Names::new(crates);
        let dependency_crates = (0..crates.len()).map(|ci| dependency_names.reference_crates(ci).into_iter().filter(|&d| d < ci).collect::<Vec<_>>()).collect::<Vec<_>>();
        let mut saved = previous.clone();
        // Keep stale parts only for boundary comparison, never as current input.
        for ci in 0..saved.len() {
            if !stored.is_some_and(|s| s.valid[ci]) { saved[ci] = None; }
        }
        let verify_restore = std::env::var_os("RELAX_DEMAND_RESTORE_CHECK").is_some_and(|v| v == "1");
        let discovery_profile = crate::load_profile::span(profile, "rust-demand-discovery", "load");
        // The closure selects among the last crate's files (`lazy_from`); the load takes the
        // last crate in full too when the plan these parts come from deferred none of its files
        // (`eager_prefix`).
        let lazy_from = eager_prefix(crates);
        let eager_prefix = selected_prefix(crates, stored);
        early.publish(eager_prefix);
        // The last crate is selected whole when it is built with cfg(test) (its own items are all
        // demanded, below): the load takes it in full now instead of waiting for the closure
        // (the plan's eager prefix, part of its image, stays as computed)
        if rust_lazy && crates.last().is_some_and(|c| c.cfg.set.iter().any(|x| x == "test")) { early.publish(crates.len()); }
        let cx = PlanCx { crates, contexts: &contexts, by_name: crate_indices_by_name(crates), early, dependency_crates, previous, saved, predecoded, rust_lazy, profile, verify_restore };
        let (outline, discovered) = plan_outline::discover_and_outline(&cx, Names::new(crates), vec![DemandPart::default(); crates.len()]);
        let Outline { mut names, mut parts, mut files, unindexed, reused, outlined } = outline;
        let merge_profile = crate::load_profile::span(profile, "rust-demand-discovery-merge", "load");
        let plan_close::Discovered { rust, inputs, probes, mut forced } = plan_close::merge_discovered(&cx, discovered, &mut names, &mut parts);
        drop(merge_profile);
        drop(discovery_profile);
        names.finish_prepare();
        let sources = plan_close::sources_of(&rust);
        let demands = plan_close::demand_roots(&cx, &names, &mut files, &outlined, &sources, &rust, &mut forced);
        let roots = plan_close::Roots { demands, forced, lazy_from };
        let indexed: BTreeSet<_> = files.iter().map(|f| (f.ci, f.path.clone())).collect();
        let mut reached = BTreeSet::new();
        // A valid complete certificate was restored above. After invalidation,
        // references are recomputed: reusing a leaf's old references here could
        // conceal a changed external schema source.
        let closure_profile = crate::load_profile::span(profile, if rust_lazy { "rust-demand-selection" } else { "rust-demand-closure" }, "load");
        let kept_delta = if rust_lazy {
            plan_close::select_reached(&cx, &mut names, &files, &unindexed, &mut parts, &reused, &outlined, &sources, &roots, &mut reached)
        } else { None };
        drop(closure_profile);
        let finish_profile = crate::load_profile::span(profile, "rust-demand-certify", "load");
        let opaque_crates = roots.forced.len();
        if profile || crates.first().is_some_and(|c| c.cfg.session.runtime.lazy_verify) {
            eprintln!("rust-lazy: reached={} total={} opaque_scopes={}", reached.len(), indexed.len(), opaque_crates);
        }
        let plan_close::Certificate { inputs, probes, late_inputs, fingerprint } = plan_close::certify(&cx, graph, inputs, probes, &parts, &reused);
        // The closure is certified. Transient glob lookup results are not part
        // of the per-file index and need not be decoded on a warm load.
        for f in &mut files { f.glob_names.clear(); }
        if rust_lazy { plan_close::certify_parts(&cx, &mut parts, &reused, &late_inputs); }
        let image_profile = crate::load_profile::span(profile, "rust-demand-certify-image", "load");
        let headers = parts.iter().map(|p| Arc::new(DemandPart { key: p.key, ..DemandPart::default() })).collect();
        let recording = rust_lazy.then(|| Arc::new(part::Recording::new(crates, names, parts, kept_delta)));
        drop(cx);
        let image = Arc::new(DemandImage { graph, fingerprint, inputs,
            probes: probes.clone(), late_inputs, files, reached: reached.clone(),
            opaque_crates, eager_prefix,
            parts: if rust_lazy { headers } else { Vec::new() }, recording });
        let mut plan = Self { crates: crates.to_vec(), contexts, probes, image, indexed, reached, selection: Vec::new() };
        plan.set_selection_identities();
        plan.dump();
        if profile { plan.report_counts(); }
        drop(image_profile);
        drop(finish_profile);
        {
            let _profile = crate::load_profile::span(profile, "rust-demand-discovery-release", "load");
            drop(sources);
            drop((outlined, rust));
        }
        plan
    }

    pub fn deferred(&self, ci: usize) -> Vec<String> {
        if ci < self.image.eager_prefix { return Vec::new(); }
        self.indexed.range((ci, String::new())..(ci + 1, String::new()))
            .filter(|k| !self.reached.contains(*k)).map(|k| k.1.clone()).collect()
    }

    pub fn skips(&self, root: &str, test: bool, path: &str) -> bool {
        self.crates.iter().position(|c| c.root == root && c.cfg.holds("test") == test).is_some_and(|ci| {
            if ci < self.image.eager_prefix { return false; }
            let mut key = (ci, path.to_owned());
            // A carried CodeDB index uses VFS paths. A #[path] join can still contain "..".
            if !self.indexed.contains(&key) {
                key.1 = crate::vfs::normalize_path(path);
                if key.1 == path || !self.indexed.contains(&key) { return false; }
            }
            !self.reached.contains(&key)
        })
    }

    pub fn indexed_paths(&self) -> Vec<String> { self.indexed.iter().map(|(_, p)| p.clone()).collect() }
    pub fn counts(&self) -> (usize, usize) { (self.reached.len(), self.indexed.len()) }
    fn report_counts(&self) {
        if self.image.eager_prefix != 0 { eprintln!("source-lazy: early_crates={}", self.image.eager_prefix); }
        for extension in ["rs"] {
            let suffix = format!(".{extension}");
            let indexed = self.indexed.iter().filter(|(_, path)| path.ends_with(&suffix)).count();
            let reached = self.reached.iter().filter(|(_, path)| path.ends_with(&suffix)).count();
            eprintln!("source-lazy: language={extension} indexed={indexed} reached={reached} deferred={}", indexed - reached);
        }
    }
    /// RELAX_DEMAND_DUMP=<file>: the plan's observable result (per-crate selection
    /// identity and deferred list, reached/indexed counts), to diff an incremental
    /// plan against one built from scratch (RELAX_LAZY_VERIFY=1) for the same sources.
    fn dump(&self) {
        let Some(path) = std::env::var_os("RELAX_DEMAND_DUMP") else { return; };
        use std::fmt::Write as _;
        let mut out = String::new();
        let _ = writeln!(out, "reached={} indexed={}", self.reached.len(), self.indexed.len());
        for (ci, c) in self.crates.iter().enumerate() {
            let _ = writeln!(out, "{ci} {} {:032x} deferred={:?}", c.name, self.selection[ci], self.deferred(ci));
        }
        let _ = std::fs::write(path, out);
    }
    pub fn selection_identity(&self, ci: usize) -> u128 {
        self.selection[ci]
    }

    fn set_selection_identities(&mut self) {
        // Collection loads whole files. Item demand, forced/opaque scopes and
        // expansion fallbacks affect that final choice, not the contents of a
        // reached file. Hash exactly the indexed/reached projection consumed by
        // skips(), in path order, without any other crate's sources or index.
        // Early crates are retained in full and can fingerprint before the
        // closure finishes: zero is their eager identity (also for unindexed
        // crates). Becoming selective gives the crate a nonzero identity.
        let mut hashes = vec![None; self.crates.len()];
        for key in &self.indexed {
            if key.0 < self.image.eager_prefix { continue; }
            let hash = hashes[key.0].get_or_insert_with(|| {
                let mut hash = crate::sip::Sip128::new();
                hash.str("source-demand-crate-v1");
                hash
            });
            hash.str(&crate::dirs::anchored(&key.1));
            hash.u8(self.reached.contains(key) as u8);
        }
        self.selection = hashes.into_iter().map(|h| h.map_or(0, |h| h.finish128())).collect();
        // A crate whose indexed files are all reached loads exactly what an eager crate loads: its
        // identity is the eager one. Otherwise the same crate would carry an identity that depends
        // on whether the early prefix had reached it when its image was recorded or looked up (a
        // timing accident), and no two programs could share its image or its fingerprint.
        for ci in 0..self.selection.len() {
            if self.selection[ci] != 0 && self.indexed.range((ci, String::new())..(ci + 1, String::new())).all(|k| self.reached.contains(k)) {
                self.selection[ci] = 0;
            }
        }
        for (context, &identity) in self.contexts.iter().zip(&self.selection) {
            if identity != 0 { context.set_demand_identity(identity); }
        }
    }

    pub fn force_remaining(&self) -> Result<(), String> {
        for (ci, path) in &self.indexed {
            {
                let source = self.contexts[*ci].read_source(path)?;
                let cfg = &self.crates[*ci].cfg;
                let outline = self.contexts[*ci].rust_outline(path, &source.src, self.crates[*ci].edition, cfg)
                    .ok_or_else(|| format!("{path}: Rust outline unavailable during verification"))?;
                let mut tokens = Vec::new();
                crate::lexer::lex(&source.src, self.crates[*ci].edition, &mut tokens).map_err(|e| format!("{path}: {}", e.msg))?;
                let active = crate::preload::configured_tokens(&source.src, &tokens, cfg);
                // Independent full token-tree indexing checks that skipping body
                // groups did not erase a module, import, impl head or declaration.
                let stream = crate::pm_tokens::from_toks(&source.src, &active, &|lo, hi| crate::pm_tokens::Span {
                    lo, hi, ..crate::pm_tokens::Span::DUMMY
                }).map_err(|e| e.to_string())?;
                let eager = crate::rs_index::of_tokens(&stream);
                if outline.index != eager { return Err(format!("RELAX_LAZY_VERIFY: Rust outline differs: {path}")); }
            }
        }
        Ok(())
    }
}

/// The load-order prefix selected in full: every crate but the last (whose selection is the closure's
/// result). Only a Rust-lazy plan selects at all.
/// A part's dependency pin: the surface identities of the crates its namespace read, as a set
/// (sorted), so a crate whose dependencies load in another relative order (a reordered load moves
/// changed crates last) keeps its part.
pub(super) fn dependency_identities(crates: &[usize], identities: &[u128]) -> Vec<u128> {
    let mut v: Vec<u128> = crates.iter().map(|&d| identities[d]).collect();
    v.sort_unstable();
    v
}

/// A certificate's inputs, (path, content hash), in path order.
fn by_path(inputs: HashMap<String, u128>) -> Vec<(String, u128)> {
    let mut inputs: Vec<_> = inputs.into_iter().collect();
    inputs.sort_unstable();
    inputs
}

/// `crates`' load-order indices by crate name (a library and its binary share one).
fn crate_indices_by_name(crates: &[PreCrate]) -> HashMap<&str, Vec<usize>> {
    let mut by_name = HashMap::<&str, Vec<usize>>::default();
    for (ci, c) in crates.iter().enumerate() { by_name.entry(c.name.as_str()).or_default().push(ci); }
    by_name
}

/// The crates an unindexed expansion in crate `ci` forces whole: `ci` and every crate it depends
/// on, by image dependency and by name (`by_name`: crate_indices_by_name).
fn forced_crates(crates: &[PreCrate], by_name: &HashMap<&str, Vec<usize>>, ci: usize) -> Vec<usize> {
    let mut todo = vec![ci];
    let mut seen = vec![false; crates.len()];
    let mut forced = Vec::new();
    while let Some(ci) = todo.pop() {
        if std::mem::replace(&mut seen[ci], true) { continue; }
        forced.push(ci);
        todo.extend(crates[ci].image_deps.iter().copied());
        for (_, name) in &crates[ci].deps {
            todo.extend(by_name.get(name.as_str()).into_iter().flatten().copied());
        }
    }
    forced
}

fn eager_prefix(crates: &[PreCrate]) -> usize {
    if crates.first().is_some_and(|c| c.cfg.session.options.rs_lazy) { crates.len().saturating_sub(1) } else { 0 }
}

/// The load-order prefix the load takes in full: `eager_prefix`, and the last crate too when the plan
/// the stored parts come from reached all of its files (a full selection is always a sound one, and
/// nothing then waits for the closure; the closure still runs and records what it would defer, so a
/// later start whose plan defers part of the last crate selects again).
fn selected_prefix(crates: &[PreCrate], stored: Option<&crate::crate_image::DemandParts>) -> usize {
    let prefix = eager_prefix(crates);
    prefix + usize::from(prefix + 1 == crates.len() && stored.is_some_and(|p| p.last_selected))
}

type RawFile = (usize, String, String, bool, BTreeSet<String>);

/// One file's declaration index projection (unqualified names, impl heads).
fn file_index(crates: &[PreCrate], contexts: &[Arc<crate::source_context::Context>],
    outlined: &Outlined, profile: bool,
    (ci, path, module, force, parameters): &RawFile,
) -> FileIndex {
    let mut file = FileIndex { ci: *ci, path: path.clone(), module: module.clone(), names: BTreeSet::new(), glob_names: BTreeSet::new(), impls: Vec::new(), blankets: BTreeSet::new(), force: *force };
    let index = if let Some(index) = outlined.get(&(*ci, path.clone(), module.clone())).and_then(|file| file.index.as_ref()) {
        Ok(index.clone())
    } else {
        contexts[*ci].read_source(path).ok()
            .and_then(|source| contexts[*ci].rust_outline(path, &source.src, crates[*ci].edition, &crates[*ci].cfg))
            .map(|outline| Arc::new(outline.index.clone()))
            .ok_or_else(|| "Rust outline unavailable; collect the file to report its error".to_owned())
    };
    match index {
        Ok(index) => {
            index_names(&index, parameters, &mut file, &crates[*ci].cfg);
            if profile && file.force { eprintln!("rs-force: {path:?} index {:?}", index.impls.iter().map(|i| (&i.trait_path, &i.self_path)).collect::<Vec<_>>()); }
            // Nested modules may be generated, have #[path], or carry
            // textual macro scope. Their parent must be present.
            // Prescan already followed the sibling's configured
            // modules. A child demand also reaches its parent.
        }
        // An index is an optimization, never a reason to swallow an error.
        Err(error) => {
            file.force = true;
            if profile { eprintln!("rs-index-fallback: {path:?} {error}"); }
            crate::why::event("index-fallback", path, 0, "", Some(crate::why::Cause::new(path, 1, "index-unavailable", &error)));
        },
    }
    file.force |= *path == crates[*ci].root;
    file
}

/// Scan authored inputs; also used when a changed dependency invalidates an outline.
fn discover_crate(c: &PreCrate, ci: usize, context: &crate::source_context::Context, template: &Names, rust_lazy: bool, profile: bool)
    -> (Vec<part::Scan>, Vec<(String, String)>, Names) {
    let mut todo = vec![(c.root.clone(), crate::program::dir_of(&c.root).to_owned(), c.name.clone())];
    let mut seen = BTreeSet::new();
    let mut scans = Vec::new();
    let mut local_names = template.fork();
    let mut aliases = Vec::new();
    while let Some((path, dir, module)) = todo.pop() {
        if !seen.insert(path.clone()) {
            aliases.push((path, module));
            continue;
        }
        let source = context.read_source(&path).ok();
        let hash = source.as_ref().map(|source| source.hash_for(&path));
        let scan = source.and_then(|source| scan_text_mode(&path, &dir, &module, &c.name, c.edition, &c.cfg, (&source.src).into(), context, true)).map(Arc::new);
        let parameters = BTreeSet::new();
        let mut opaque = Vec::new();
        if let Some(scan) = &scan {
            todo.extend(scan.children.iter().rev().cloned());
            {
                let _profile = crate::load_profile::span(profile, "rust-demand-names", &path);
                if !rust_lazy { local_names.add(ci, &module, &scan.src, &scan.toks, &scan.uses, &scan.mods, &scan.inner_macro_use); }
            }
            // These token walks belong to the file worker;
            // only their stable publication needs the merge.
            let _profile = crate::load_profile::span(profile, "rust-demand-file-metadata", &path);
            if profile { opaque = opaque_sites(&scan.src, &scan.toks); }
        }
        scans.push((path, module, hash, scan, parameters, opaque));
    }
    (scans, aliases, local_names)
}

/// Namespace-dependent impl heads, compiler derive heads and the unindexed-item
/// check of one file. Returns whether an item is invisible to the index.
fn macro_surface(names: &Names, crates: &[PreCrate], contexts: &[Arc<crate::source_context::Context>],
    outlined: &Outlined, profile: bool,
    file: &mut FileIndex, source: Option<(&[u8], &[Tok])>, parameters: Option<&BTreeSet<String>>,
) -> bool {
    let _profile = crate::load_profile::span(profile, "rust-demand-macro-surface", &file.path);
    names.qualify_impls(file);
    let initial_force = file.force;
    let Some((src, toks)) = source else { return false; };
    {
        let c = &crates[file.ci];
        let index = outlined.get(&(file.ci, file.path.clone(), file.module.clone())).and_then(|file| file.index.clone())
            .or_else(|| contexts[file.ci].rust_outline(&file.path, src, c.edition, &c.cfg).map(|o| Arc::new(o.index.clone())));
        if let Some(index) = index {
            let scanned = parameters.is_none().then(|| impl_parameters(src, toks));
            let parameters = parameters.or(scanned.as_ref()).unwrap();
            names.qualify_rust_impls(file, &index, parameters, &c.cfg);
            let module = file.module.clone();
            index_builtin_derives(file, &index, &module, src, toks, &c.cfg);
        }
    }
    let unindexed = unindexed_items(src, toks, names, file.ci, &file.module);
    if profile && unindexed { eprintln!("rs-force: {:?} unindexed-item", file.path); }
    file.force |= unindexed;
    if profile && file.force && !initial_force { eprintln!("rs-force: {:?} impl-or-item", file.path); }
    unindexed
}

/// The module scopes each Rust file's opaque expansions reach (their attributes replace items in
/// the enclosing module), scanned on the planner's workers.
fn opaque_module_scopes(names: &Names, rust: &[(usize, String, String, Arc<Scanned>)]) -> Vec<String> {
    crate::pool::scope(|scope| {
        let chunk = rust.len().div_ceil(jobs().max(1)).max(1);
        let handles = rust.chunks(chunk).map(|files| {
            scope.spawn(move || { let _mem = crate::memstat::tag(crate::memstat::Tag::Planner); files.iter().flat_map(|(ci, _, module, scan)| names.opaque_scopes(*ci, &scan.src, &scan.toks, module)).collect::<Vec<_>>() })
        }).collect::<Vec<_>>();
        handles.into_iter().flat_map(|h| h.join().expect("context reference worker")).collect()
    })
}

fn opaque_sites(src: &[u8], toks: &[Tok]) -> Vec<(String, usize)> {
    let lines = crate::lexer::LineIndex::new(src);
    let mut out = Vec::new();
    let mut depth = 0;
    for (i, t) in toks.iter().enumerate() {
        match t.kind {
            T::OpenBracket if depth != 0 || i > 0 && toks[i - 1].kind == T::Pound
                || i > 1 && toks[i - 1].kind == T::Not && toks[i - 2].kind == T::Pound => depth += 1,
            T::CloseBracket if depth != 0 => depth -= 1,
            _ => {},
        }
        if !matches!(t.kind, T::Ident | T::RawIdent) || depth == 0 && !toks.get(i + 1).is_some_and(|t| t.kind == T::Not) { continue; }
        if let Ok(name) = std::str::from_utf8(&src[t.lo as usize..t.hi as usize]) {
            if opaque_name(name) { out.push((name.to_owned(), lines.line_col(t.lo).0)); }
        }
    }
    out
}

fn index_cfg_active(stream: Option<&crate::pm_tokens::TokenStream>, cfg: &CfgSet) -> bool {
    let Some(stream) = stream else { return true; };
    let Ok(input) = crate::builtins::Expansion::from_stream(stream, 2021) else { return true; };
    let toks = &input.toks;
    let mut attrs = Vec::new();
    let mut at = 0;
    while at < toks.len() {
        if toks[at].kind != T::Pound { return true; }
        let inner = toks.get(at + 1).is_some_and(|t| t.kind == T::Not);
        let open = at + 1 + usize::from(inner);
        let mut depth = 1;
        let mut end = open + 1;
        while end < toks.len() {
            match toks[end].kind { T::OpenBracket => depth += 1, T::CloseBracket => depth -= 1, _ => {} }
            if depth == 0 { break; }
            end += 1;
        }
        if end == toks.len() { return true; }
        attrs.push(Attr { inner, toks: TokRange { lo: (open + 1) as u32, hi: end as u32 } });
        at = end + 1;
    }
    crate::cfg::active(Src { src: input.text.as_bytes(), plain: toks, ext: &[], parts: None }, &attrs, cfg)
}

fn index_names(index: &crate::rs_index::NameIndex, parameters: &BTreeSet<String>, file: &mut FileIndex, cfg: &CfgSet) {
    if !index.cfgs.iter().all(|tokens| index_cfg_active(Some(tokens), cfg)) { return; }
    for item in index.items.iter().filter(|i| index_cfg_active(i.cfg.as_ref(), cfg)) { file.names.insert(item.name.clone()); if item.vis != crate::rs_index::Vis::Private { file.glob_names.insert(item.name.clone()); } }
    for mac in index.macros.iter().filter(|i| index_cfg_active(i.cfg.as_ref(), cfg)) { file.names.insert(mac.name.clone()); }
    let trait_key = |tr: &String| if cfg.session.options.rs_lazy { tr.split('<').next().unwrap_or("").trim().to_owned() } else { tr.clone() };
    for imp in index.impls.iter().filter(|i| index_cfg_active(i.cfg.as_ref(), cfg)) {
        let head = imp.self_path.split('<').next().unwrap_or("").trim();
        if parameters.contains(head) {
            if let Some(tr) = &imp.trait_path { file.blankets.insert(trait_key(tr)); }
            else { file.force = true; }
        } else if let Some(tr) = head.strip_prefix("dyn ") {
            file.blankets.insert(tr.to_owned());
        } else if head.chars().all(|c| c.is_alphanumeric() || c == '_' || c == ':') && !head.is_empty() {
            // rustc candidate_assembly::assemble_candidates_from_impls calls
            // for_each_relevant_impl(trait, self_ty, ...). A trait spelling alone
            // cannot activate every concrete implementor's module.
            file.impls.push((imp.trait_path.clone(), head.to_owned()));
        } else if let Some(tr) = imp.trait_path.as_ref().filter(|_| cfg.session.options.rs_lazy) {
            // A structural self type (slice, array, reference, tuple, fn
            // pointer) can arise through inference; such an impl can only be
            // selected through its trait, which then must be demanded.
            file.blankets.insert(trait_key(tr));
        } else {
            // Inherent impls of structural types/projections stay with the file.
            file.force = true;
        }
    }
    for module in index.modules.iter().filter(|i| index_cfg_active(i.cfg.as_ref(), cfg)) {
        if let Some(inner) = &module.inline { index_names(inner, parameters, file, cfg); }
    }
    // Anonymous constants have no runtime initialization. Their nested impls,
    // when any, are handled by the explicit unindexed-item check below.
    if !cfg.session.options.rs_lazy {
        file.force |= index.items.iter().any(|i| i.name == "_" && index_cfg_active(i.cfg.as_ref(), cfg));
    }
}

fn impl_parameters(src: &[u8], toks: &[Tok]) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for (i, t) in toks.iter().enumerate() {
        if t.kind != T::KwImpl || !toks.get(i + 1).is_some_and(|t| t.kind == T::Lt) { continue; }
        let mut depth = 0i32;
        let mut parameter = true;
        for t in &toks[i + 1..] {
            match t.kind {
                T::Lt => depth += 1,
                T::Gt => depth -= 1,
                T::Shr => depth -= 2,
                T::Comma if depth == 1 => parameter = true,
                T::Ident | T::RawIdent if depth == 1 && parameter => {
                    if let Ok(name) = std::str::from_utf8(&src[t.lo as usize..t.hi as usize]) { out.insert(name.trim_start_matches("r#").to_owned()); }
                    parameter = false;
                }
                T::Lifetime | T::KwConst if depth == 1 => parameter = false,
                _ => {},
            }
            if depth <= 0 { break; }
        }
    }
    out
}

pub fn recipe_identity(crates: &[PreCrate]) -> u128 {
    let mut hash = crate::sip::Sip128::new();
    hash.str("source-demand-v24-impl-declarations");
    hash.u128(crate::macro_reg::outline_identity());
    for c in crates {
        hash.str(&c.name); hash.str(&crate::dirs::anchored(&c.root)); hash.u32(c.edition as u32);
        hash.u128(c.cfg.session.options.fingerprint()); hash.u8(c.proc_macro as u8);
        let mut cfg = c.cfg.set.clone(); cfg.sort_unstable();
        for value in cfg { hash.str(&value); }
        for (alias, name) in &c.deps { hash.str(alias); hash.str(name); }
        for d in &c.image_deps { hash.u32(*d as u32); }
        for (alias, name) in &c.image_dep_names { hash.str(alias); hash.str(name); }
    }
    hash.finish128()
}

fn unindexed_items(src: &[u8], toks: &[Tok], names: &Names, ci: usize, module: &str) -> bool {
    let fixed = demand::fixed_function_macros(src, toks);
    let mut depth = 0u32;
    let mut local_types = Vec::<(u32, String)>::new();
    let mut i = 0;
    while i < toks.len() {
        let token = &toks[i];
        // A transcriber is not an item scope until its macro is invoked.
        if src.get(token.lo as usize..token.hi as usize) == Some(b"macro_rules") && i + 3 < toks.len() {
            i = demand::close(toks, i + 3) + 1;
            continue;
        }
        if depth == 0 && token.kind == T::KwMod && toks.get(i + 2).is_some_and(|t| t.kind == T::OpenBrace) {
            let end = demand::close(toks, i + 2);

            let name = &toks[i + 1];
            let module = format!("{module}::{}", String::from_utf8_lossy(&src[name.lo as usize..name.hi as usize]));
            if unindexed_items(src, &toks[i + 3..end], names, ci, &module) { return true; }
            i = end + 1;
            continue;
        }
        if depth != 0 && (matches!(token.kind, T::KwStruct | T::KwEnum) || src.get(token.lo as usize..token.hi as usize) == Some(b"union")) {
            if let Some(name) = toks.get(i + 1) {
                local_types.push((depth, String::from_utf8_lossy(&src[name.lo as usize..name.hi as usize]).into_owned()));
            }
        }
        if token.kind == T::KwImpl && depth != 0 && i > 0
            && matches!(toks[i - 1].kind, T::OpenBrace | T::Semi | T::CloseBrace | T::CloseBracket) {
            let Some(open) = (i + 1..toks.len()).find(|&at| toks[at].kind == T::OpenBrace) else { return true; };
            let end = demand::close(toks, open);
            let local = crate::pm_tokens::from_toks_no_docs(src, &toks[i..=end], &|_, _| crate::pm_tokens::Span::DUMMY).ok()
                .map(|tokens| crate::rs_index::of_tokens(&tokens))
                .is_some_and(|index| index.impls.len() == 1 && local_types.iter().any(|(_, name)|
                    index.impls[0].self_path.split('<').next().is_some_and(|head| head.trim() == name)));
            // An impl of a type declared in this body cannot be observed until
            // its enclosing function is reached. External/blanket impls retain
            // the fallback because they affect other files' candidate sets.
            if !local { return true; }
            i = end + 1;
            continue;
        }
        if depth == 0 && matches!(token.kind, T::Ident | T::RawIdent | T::KwCrate | T::KwSelfValue | T::KwSuper) {
            let mut path = vec![String::from_utf8_lossy(&src[token.lo as usize..token.hi as usize]).into_owned()];
            let mut end = i + 1;
            while end + 1 < toks.len() && toks[end].kind == T::PathSep {
                let t = &toks[end + 1]; path.push(String::from_utf8_lossy(&src[t.lo as usize..t.hi as usize]).into_owned()); end += 2;
            }
            if toks.get(end).is_some_and(|t| t.kind == T::Not) {
                if toks.get(end + 1).is_some_and(|t| matches!(t.kind, T::OpenBrace | T::OpenParen | T::OpenBracket)) {
                    if !fixed.contains_key(path.last().unwrap()) && !names.empty_macro(ci, module, &path)
                        && !(path.len() == 1 && names.local_impl_macro(ci, module, src, toks, i, end + 1)) { return true; }
                    i = demand::close(toks, end + 1) + 1;
                    continue;
                }
                return true;
            }
        }
        match token.kind {
            T::OpenBrace | T::OpenParen | T::OpenBracket => depth += 1,
            T::CloseBrace | T::CloseParen | T::CloseBracket => { depth = depth.saturating_sub(1); local_types.retain(|(scope, _)| *scope <= depth); },
            _ => {},
        }
        i += 1;
    }
    false
}

fn opaque_name(name: &str) -> bool {
    crate::macro_reg::has_macro(name) || crate::macro_reg::has_attr(name)
        || matches!(name, "include" | "concat_idents" | "paste" | "global_asm" | "link_section" | "global_allocator" | "used" | "no_mangle" | "export_name" | "link" | "lang")
}

fn global_items(src: &[u8], tokens: &[Tok]) -> bool {
    let mut at = 0;
    while at < tokens.len() {
        let t = tokens[at];
        // Ordinary statics have const initializers, not startup constructors.
        // They and foreign declarations follow name demand. Linkage/lang-item
        // attributes below are the roots observable without a Rust reference.
        if t.kind == T::KwMod && tokens.get(at + 2).is_some_and(|t| t.kind == T::OpenBrace) {
            let end = demand::close(tokens, at + 2);
            if global_items(src, &tokens[at + 3..end]) { return true; }
            at = end + 1;
            continue;
        }
        if t.kind == T::Pound {
            let open = at + 1 + usize::from(tokens.get(at + 1).is_some_and(|t| t.kind == T::Not));
            if tokens.get(open).is_some_and(|t| t.kind == T::OpenBracket) {
                let end = demand::close(tokens, open);
                if tokens[open + 1..end].iter().any(|t| matches!(src.get(t.lo as usize..t.hi as usize),
                    Some(b"lang" | b"no_mangle" | b"export_name" | b"link" | b"link_section" | b"used" | b"global_allocator" | b"alloc_error_handler" | b"panic_handler"))) { return true; }
                at = end + 1;
                continue;
            }
        }
        if matches!(t.kind, T::OpenBrace | T::OpenParen | T::OpenBracket) {
            at = demand::close(tokens, at) + 1;
            continue;
        }
        at += 1;
    }
    false
}

// These compiler-owned outputs are either trait impls or marker/glue impls.
// A hosted derive with the same name is still opaque. No user macro body is
// inferred from its spelling.
fn builtin_derive_list(src: &[u8], tokens: &[Tok]) -> Option<Vec<&'static str>> {
    let mut traits = Vec::new();
    for (i, token) in tokens.iter().enumerate() {
        match token.kind {
            T::OpenParen | T::CloseParen | T::Comma | T::PathSep | T::KwCrate | T::KwSelfValue | T::KwSuper => {}
            T::Ident => {
                if tokens.get(i + 1).is_some_and(|next| next.kind == T::PathSep) {
                    continue;
                }
                let name = std::str::from_utf8(&src[token.lo as usize..token.hi as usize]).ok()?;
                if crate::macro_reg::has_derive(name) {
                    if crate::macro_reg::outline_native(name, crate::macro_reg::Kind::Derive) { continue; }
                    return None;
                }
                traits.push(crate::parser::derive::trait_path(name)?);
            }
            _ => return None,
        }
    }
    Some(traits)
}

fn index_builtin_derives(file: &mut FileIndex, index: &crate::rs_index::NameIndex, module: &str, src: &[u8], tokens: &[Tok], cfg: &CfgSet) {
    let view = Src { src, plain: tokens, ext: &[], parts: None };
    for item in &index.items {
        if !matches!(item.kind, crate::rs_index::ItemKind::Struct | crate::rs_index::ItemKind::Enum | crate::rs_index::ItemKind::Union) { continue; }
        let Some(at) = tokens.iter().position(|t| t.lo == item.span.lo) else { continue; };
        let Some(keyword) = at.checked_sub(1) else { continue; };
        for attr in crate::cfg::attrs_before(view, keyword, cfg) {
            let lo = attr.toks.lo as usize;
            let hi = attr.toks.hi as usize;
            let Some(p) = crate::parser::derive::derive_attr_args(lo, hi, |i| tokens[i].kind, |i, w| crate::cfg::tok_str(view, i) == w) else { continue };
            if let Some(traits) = builtin_derive_list(src, &tokens[p..hi]) {
                for tr in traits {
                    file.impls.push((Some(format!("core::{tr}")), format!("{module}::{}", item.name)));
                    crate::why::event("rs-derive-index", &file.path, 0, &item.name, None);
                }
            }
        }
    }
    for child in &index.modules {
        if let Some(inner) = &child.inline {
            index_builtin_derives(file, inner, &format!("{module}::{}", child.name), src, tokens, cfg);
        }
    }
}

fn rust_eager_reason(src: &[u8], tokens: &[Tok], names: &Names, ci: usize, module: &str, outputs: &mut Vec<(String, String, Vec<Tok>)>, path: &str, profile: bool) -> Option<(&'static str, bool)> {
    let mut file = None;
    let mut i = 0;
    while i < tokens.len() {
        let t = &tokens[i];
        let spelling = std::str::from_utf8(&src[t.lo as usize..t.hi as usize]).unwrap_or("");
        if matches!(t.kind, T::KwStatic | T::KwExtern) || spelling == "auto" {
            file = Some(("static, extern or auto-trait declaration", false));
        }
        if spelling == "macro_rules" {
            file = Some(("textual macro definition", false));
            if i + 3 < tokens.len() {
                i = demand::close(tokens, i + 3) + 1;
                continue;
            }
        }
        if t.kind == T::KwMod && tokens.get(i + 2).is_some_and(|t| t.kind == T::OpenBrace) {
            let end = demand::close(tokens, i + 2);
            let name = &tokens[i + 1];
            let module = format!("{module}::{}", String::from_utf8_lossy(&src[name.lo as usize..name.hi as usize]));
            if let Some(reason) = rust_eager_reason(src, &tokens[i + 3..end], names, ci, &module, outputs, path, profile) {
                if reason.1 { return Some(reason); }
                file = Some(reason);
            }
            i = end + 1;
            continue;
        }
        if t.kind == T::Pound {
            let open = i + 1 + usize::from(tokens.get(i + 1).is_some_and(|t| t.kind == T::Not));
            if !tokens.get(open).is_some_and(|t| t.kind == T::OpenBracket) { i += 1; continue; }
            let end = demand::close(tokens, open);
            let Some(name) = tokens.get(open + 1).filter(|_| open + 1 < end) else { i = end + 1; continue; };
            let name = std::str::from_utf8(&src[name.lo as usize..name.hi as usize]).unwrap_or("");
            let derive_args = crate::parser::derive::derive_attr_args(open + 1, end, |i| tokens[i].kind, |i, w| &src[tokens[i].lo as usize..tokens[i].hi as usize] == w);
            match name {
                "lang" | "no_mangle" | "export_name" | "link" | "link_name" | "link_section" | "used" | "global_allocator" | "alloc_error_handler" | "panic_handler" => file = Some(("language or linkage attribute", false)),
                _ if derive_args.is_some_and(|p| builtin_derive_list(src, &tokens[p..end]).is_some()) => {
                    file = Some(("indexed compiler derive output", false));
                }
                "default" if !crate::macro_reg::has_attr(name) => {}
                "cfg" | "cfg_attr" | "doc" | "path" | "allow" | "warn" | "deny" | "forbid" | "expect"
                | "inline" | "cold" | "repr" | "deprecated" | "must_use" | "track_caller" | "non_exhaustive"
                | "target_feature" | "automatically_derived" | "macro_export" | "macro_use"
                | "no_std" | "no_core" | "no_implicit_prelude" | "feature" | "crate_name" | "crate_type"
                | "recursion_limit" | "type_length_limit" | "register_tool" | "windows_subsystem"
                | "test" | "bench" | "ignore" | "should_panic" => {}
                _ => {
                    if profile {
                        let attribute = tokens[open + 1..end].iter().map(|t| String::from_utf8_lossy(&src[t.lo as usize..t.hi as usize])).collect::<Vec<_>>().join(" ");
                        eprintln!("rs-fallback-trigger: {path:?} attribute {attribute:?}");
                    }
                    return Some(("derive or unindexed attribute expansion", true));
                }
            }
        }
        if matches!(t.kind, T::Ident | T::RawIdent) && spelling != "macro_rules"
            && tokens.get(i + 1).is_some_and(|t| t.kind == T::Not) {
            if tokens.get(i + 2).is_some_and(|t| matches!(t.kind, T::OpenBrace | T::OpenParen | T::OpenBracket))
                && (i == 0 || tokens[i - 1].kind != T::PathSep) {
                if names.empty_macro(ci, module, &[spelling]) {
                    i = demand::close(tokens, i + 2) + 1;
                    continue;
                }
                if let Some((text, expanded)) = names.local_impl_output(ci, module, src, tokens, i, i + 2) {
                    if let Some(reason) = rust_eager_reason(text.as_bytes(), &expanded, names, ci, module, outputs, path, profile) {
                        if reason.1 { return Some(reason); }
                    }
                    outputs.push((module.into(), text, expanded));
                    file = Some(("indexed local macro impl output", false));
                    i = demand::close(tokens, i + 2) + 1;
                    continue;
                }
            }
            match spelling {
                "stringify" | "concat" | "env" | "option_env" | "file" | "line" | "column" | "module_path" | "cfg" | "include_str" | "include_bytes" => {}
                _ => {
                    if profile { eprintln!("rs-fallback-trigger: {path:?} macro {spelling:?}"); }
                    return Some(("unindexed macro output (including include/generated files)", true));
                }
            }
        }
        i += 1;
    }
    file
}

fn forced_deferral(path: &str) -> bool {
    static LIST: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    LIST.get_or_init(|| std::env::var("RELAX_LAZY_DEFER").map(|v| v.split(',').map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()).collect()).unwrap_or_default())
        .iter().any(|suffix| path.ends_with(suffix.as_str()))
}

#[cfg(test)]
pub(crate) mod failure_tests {
    /// Files whose outline expansion panics on its worker (path suffixes; a test's own files).
    pub(crate) static OUTLINE_PANICS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

    /// An outline worker that panics takes the job's inputs it would have expanded with it: the
    /// plan, and the load waiting for its crate (Pool::take_ahead), fail at once with the reason
    /// instead of waiting for surfaces nobody makes (relax-front's own deferred load test hung
    /// 545 s, every thread idle, after its expansion ended that way under the JIT).
    #[test]
    fn a_panicked_outline_worker_fails_the_load_at_once() {
        let dir = std::env::temp_dir().join(format!("relax-outline-panic-{}-{}", std::process::id(), crate::clock::wall_ns()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("lib.rs"), "pub mod later;\npub fn f() -> u32 { later::g() + 1 }\n").unwrap();
        std::fs::write(dir.join("later.rs"), "pub fn g() -> u32 { 2 }\n").unwrap();
        let root = dir.join("lib.rs").to_string_lossy().into_owned();
        OUTLINE_PANICS.lock().unwrap().push(dir.join("later.rs").to_string_lossy().into_owned());
        let (tx, rx) = std::sync::mpsc::channel();
        let load_root = root.clone();
        std::thread::spawn(move || {
            let r = std::panic::catch_unwind(move || {
                let mut session = crate::Session::default();
                session.options.rs_lazy = true;
                let session = std::sync::Arc::new(session);
                let cfg = crate::cfg::CfgSet::host(&session, &[]);
                let mut p = crate::program::Program::new(&session);
                p.preload(vec![crate::preload::PreCrate {
                    is_bin: false, harness: false,
                    name: "outline_panic".into(), root: load_root.clone(), edition: 2021, cfg: cfg.clone(), deps: Vec::new(),
                    proc_macro: false, image_deps: Vec::new(), image_dep_names: Vec::new(),
                }]);
                let _ = p.load_crate("outline_panic", &load_root, 2021, cfg, Vec::new());
            });
            let _ = tx.send(r.err().map(|e| e.downcast_ref::<String>().cloned().or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string())).unwrap_or_default()));
        });
        // (the bound only turns a hang into a failure; a working load fails in milliseconds)
        let got = rx.recv_timeout(std::time::Duration::from_secs(120)).expect("the load still waits for an outline worker that panicked");
        let why = got.expect("the load completed although its outline expansion panicked");
        assert!(why.contains("panicked"), "{why}");
        OUTLINE_PANICS.lock().unwrap().retain(|p| !p.starts_with(&*dir.to_string_lossy()));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
