//! The bundle as both paths serve it: the store and the builder behind one question, "what does
//! a browser get now?".

use crate::{builder::{BuildState, BuildTrigger, BundleBuilder}, bundle::{BundleSpec, BundleStatus, BundleStore, LoadedBundle, NotReadyReason}, pack::PackProfile};
use makepad_strict_json::{self as json, Value};
use std::{sync::{Arc, Mutex}, time::Instant};

pub struct BundleHost {
    title: String,
    /// The same client for shared memory, beside the one that runs in every browser.
    threaded: Option<Arc<BundleHost>>,
    store: Mutex<BundleStore>,
    builder: BundleBuilder,
}

/// What a browser gets now.
pub struct HostStatus {
    /// A whole bundle to open. While an update of it is built, this is the one from before.
    pub bundle: Option<Arc<LoadedBundle>>,
    /// The bundle with worker threads. Only one from the host's own sources, beside a `bundle`
    /// that is too: the two speak alike.
    pub threaded: Option<Arc<LoadedBundle>>,
    /// The bundle is older than the host's sources.
    pub stale: bool,
    pub build: BuildState,
    /// Why there is nothing to open, when no build is under way either.
    pub refused: Option<NotReadyReason>,
    pub retry_after_secs: u32,
}

impl BundleHost {
    /// `title` is what the page calls the app. The bundle runs on one thread, which every page
    /// can open: a browser allows shared memory only on HTTPS or this computer itself.
    pub fn new(title: &str, store: BundleStore, builder: BundleBuilder) -> Arc<Self> {
        Arc::new(Self { title: title.into(), threaded: None, store: Mutex::new(store), builder })
    }

    /// As [`BundleHost::new`], with the client that has worker threads for the pages that can run it.
    pub fn with_threads(title: &str, store: BundleStore, builder: BundleBuilder, threads: (BundleStore, BundleBuilder)) -> Arc<Self> {
        let threaded = Some(Self::new(title, threads.0, threads.1));
        Arc::new(Self { title: title.into(), threaded, store: Mutex::new(store), builder })
    }

    pub fn title(&self) -> &str { &self.title }
    pub fn threaded(&self) -> Option<&Arc<BundleHost>> { self.threaded.as_ref() }
    pub fn builder(&self) -> &BundleBuilder { &self.builder }
    pub fn spec(&self) -> &'static BundleSpec { self.builder.spec() }

    /// The bundle there is, whatever sources it was built from. It starts nothing.
    pub fn current(&self) -> Option<Arc<LoadedBundle>> { self.peek().bundle }

    /// The status as it is, for one who only looks: it starts nothing.
    pub fn peek(&self) -> HostStatus {
        let (bundle, refused) = match self.store.lock().unwrap().status() {
            BundleStatus::Ready(bundle) | BundleStatus::Stale { bundle, .. } => (Some(bundle), None),
            BundleStatus::NotReady(reason) => (None, Some(reason)),
        };
        let build = self.builder.snapshot();
        HostStatus { bundle, threaded: None, stale: false, refused, retry_after_secs: build.retry_after_secs(Instant::now()), build }
    }

    /// Starts a build when there is no bundle, or it is older than the sources. It never waits
    /// for one, but it reads files: not for a UI thread. `threads`: the browser can run worker
    /// threads, so their bundle is looked at too, once the first one is up to date.
    pub fn status(&self, threads: bool) -> HostStatus {
        let mut status = self.own_status();
        if let Some(threaded) = self.threaded.as_ref().filter(|_| threads && status.bundle.is_some() && !status.stale) {
            let of = threaded.own_status();
            status.threaded = of.bundle.filter(|_| !of.stale);
        }
        status
    }

    fn own_status(&self) -> HostStatus {
        let expected = self.builder.expected_fingerprint();
        let status = self.store.lock().unwrap().status_checked(expected.as_deref());
        let (bundle, stale, missing) = match status {
            BundleStatus::Ready(bundle) => (Some(bundle), false, None),
            BundleStatus::Stale { bundle, .. } => (Some(bundle), true, None),
            BundleStatus::NotReady(reason) => (None, false, Some(reason)),
        };
        let build = if bundle.is_some() && !stale {
            self.builder.snapshot()
        } else {
            if bundle.is_none() { self.builder.forget_ready(); }
            let trigger = if stale { BuildTrigger::StaleRebuild } else { BuildTrigger::Visitor };
            self.builder.ensure_building_for_fingerprint(trigger, PackProfile::OnDemand, expected)
        };
        let refused = missing.and_then(|missing| match &build {
            BuildState::Building(_) => None,
            BuildState::Failed { reason, .. } => Some(*reason),
            _ => Some(missing),
        });
        HostStatus { bundle, threaded: None, stale, refused, retry_after_secs: build.retry_after_secs(Instant::now()), build }
    }
}

impl HostStatus {
    /// The status a page reads. It holds no path, compiler output or name of the host's.
    pub fn to_value(&self, host: &BundleHost) -> Value {
        let progress = match &self.build { BuildState::Building(progress) => progress.to_value(), _ => Value::Null };
        let manifest = self.bundle.as_ref().map(|bundle| &bundle.manifest);
        json::obj(vec![
            ("app", json::s(host.title())), ("ready", Value::Bool(manifest.is_some())),
            ("build_id", manifest.map_or(Value::Null, |m| json::s(m.build_id.as_str()))),
            ("bundle", manifest.map_or(Value::Null, |m| m.to_value())),
            ("threaded", self.threaded.as_ref().map_or(Value::Null, |bundle| bundle.manifest.to_value())),
            ("updating", Value::Bool(manifest.is_some() && matches!(self.build, BuildState::Building(_)))),
            ("stale", Value::Bool(self.stale)), ("progress", progress),
            ("not_ready_reason", self.refused.map_or(Value::Null, |why| json::s(why.wire_str()))),
            ("message", self.refused.map_or(Value::Null, |why| json::s(why.message()))),
            ("retry_after_secs", Value::Int(self.retry_after_secs.into())),
        ])
    }
}
