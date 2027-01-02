//! `fetchLater()`: requests a document leaves to be sent at a time it names or, at the latest, as
//! the document goes away.
//!
//! The host keeps every request a document still holds back, for the quota and for the end of the
//! document. Those that name a time are with the fetch pool as well, which sends them then
//! whatever the page is doing.
use super::{method, option, referrer_url, request_parts, RequestParts};
use crate::abort_js::{attach_abort_hook, AbortHook};
use crate::fetch_worker::{DeferredRequest, FetchId, FetchJob, LastingRequest, NavId, ResourceKind};
use crate::frames::FrameTask;
use crate::js_host::{accessor, arg, host_parts, with_host, HostClass, WebHost};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsException, JsValue, PropFlags};
use makepad_web_dom::NodeId;
use makepad_web_net::{is_potentially_trustworthy, FetchMetadata, Origin, RequestDestination};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

/// What a top-level document and the frames of its origin hold back at most, with the frames of
/// other origins in it, and what of that only [`MINIMAL_QUOTA`] shares may use.
const TOP_LEVEL_QUOTA: usize = 640 << 10;
const MINIMAL_RESERVE: usize = 128 << 10;
/// What may be held back for one origin, and the share of a frame with the `deferred-fetch` feature.
const NORMAL_QUOTA: usize = 64 << 10;
/// The share of the first frames of other origins without it.
const MINIMAL_QUOTA: usize = 8 << 10;

struct DeferredFetch {
    owner: FrameTask,
    doc: NodeId,
    /// The origin the request goes to, and what it takes of the quota.
    target: Origin,
    size: usize,
    signal: Option<u64>,
    /// What `activated` says. It changes between tasks, never while one runs.
    activated: bool,
    /// Whether script may still ask.
    held: bool,
    request: Arc<DeferredRequest>,
}

/// The requests of the page's documents by the id of their `FetchLaterResult`.
#[derive(Default)]
pub(crate) struct DeferredFetches(BTreeMap<u64, DeferredFetch>);

impl DeferredFetches {
    /// Notes what was sent since the last task, and forgets what is of no more use.
    pub(crate) fn settle(&mut self) {
        self.0.retain(|_, f| {
            f.activated |= f.request.sent();
            f.held || f.request.pending()
        });
    }

    pub(crate) fn finalize(&mut self, id: u64) {
        if let Some(f) = self.0.get_mut(&id) { f.held = false; }
    }
}

pub(super) fn install(vm: &mut Vm, h: &WebHost) {
    if h.config.worker_scope.is_some() || !is_potentially_trustworthy(&h.page.url) {
        for name in ["fetchLater", "FetchLaterResult"] {
            let key = vm.atoms.intern(name);
            vm.delete_own(vm.global, key);
        }
        return;
    }
    method(vm, vm.global, "fetchLater", 1, fetch_later);
    accessor(vm, h.bootstrap_root_proto("FetchLaterResult"), "activated", Some(|cx, t, _| with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, t, HostClass::FetchLaterResult)?;
        Ok(JsValue::from_bool(h.deferred_fetches.0.get(&id).is_some_and(|f| f.activated)))
    })), None);
}

fn fetch_later(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if a.is_empty() { return Err(cx.vm.type_error("fetchLater requires an input")); }
    let after = option(cx, arg(a, 1), "activateAfter")?;
    let after = if after.is_undefined() { None } else { Some(cx.to_number(after)?) };
    if after.is_some_and(|ms| !ms.is_finite()) { return Err(cx.vm.type_error("activateAfter is not a finite number")); }
    let RequestParts { mut url, method, headers, credentials, mode, signal, body, stream, has_dangling_markup, redirect, referrer, referrer_policy, realm_doc, cache, .. } =
        request_parts(cx, a[0], arg(a, 1), false)?;
    if has_dangling_markup { return Err(cx.vm.type_error("Blocked dangling markup request URL")); }
    let (vm, h) = host_parts(cx)?;
    let signal = h.try_id(vm, signal, HostClass::AbortSignal);
    if let Some(reason) = signal.and_then(|id| h.host_aborts[&id].reason) { return Err(JsException::Thrown(reason)); }
    if after.is_some_and(|ms| ms < 0.) { return Err(vm.range_error("activateAfter must not be negative")); }
    let doc = realm_doc.unwrap_or(h.page.doc);
    if !h.is_active_doc(doc) { return Err(vm.type_error("The document is not fully active")); }
    h.settle_meta_policies(doc);
    h.upgrade_insecure(doc, &mut url);
    if !matches!(url.scheme(), "http" | "https") || !is_potentially_trustworthy(&url) {
        return Err(vm.type_error("fetchLater requires a potentially trustworthy HTTP(S) URL"));
    }
    if stream.is_some() { return Err(vm.type_error("fetchLater does not support ReadableStream bodies")); }
    if h.config.max_inflight_fetches == 0 { return Err(vm.type_error("Fetch is disabled")); }

    let (origin, target) = (h.document_origin(doc), url.origin());
    let (referrer, referrer_policy) = referrer_url(h, doc, &origin, &referrer, &referrer_policy);
    let (headers, body) = (crate::headers_js::combined_for_wire(headers), body.unwrap_or_default());
    let without_fragment = |url: &makepad_web_net::Url| url.without_fragment().len();
    let size = without_fragment(&url) + referrer.as_ref().map_or(0, without_fragment)
        + headers.iter().map(|(name, value)| name.len() + value.len()).sum::<usize>() + body.len();
    let quota = available_quota(h, doc, &target);
    if size > quota {
        let error = h.dom_exception(vm, "QuotaExceededError", "The document holds back too much for later");
        if let (JsException::Thrown(e), Some(slots)) = (&error, h.quota_slots) {
            for (slot, limit) in slots.into_iter().zip([quota, size]) {
                vm.define_value(e.as_obj().unwrap(), slot, JsValue::number(limit as f64), PropFlags::HIDDEN);
            }
        }
        return Err(error);
    }
    let check = crate::csp::Request::new(&url, crate::csp::Destination::Connect);
    let allowed = h.csp_allows_request(doc, &check, Some(vm));
    let request = DeferredRequest::new(LastingRequest {
        redirects: h.csp(doc).map(|csp| crate::csp::RedirectCheck::new(csp, &check)),
        job: FetchJob {
            nav_id: NavId(0), fetch_id: FetchId(0), kind: ResourceKind::JsFetch { fetch_id: FetchId(0), stream_body: false, cache: super::cache_mode(&cache) },
            url, origin: Some(origin), allow_file: false, method, headers, body, mode, credentials, redirect,
        },
        meta: FetchMetadata {
            destination: RequestDestination::Empty, referrer, referrer_policy, user_activated: false,
            top_level: h.fetch_top_level(doc),
            embedder_policy: h.document_coep(doc),
            ..Default::default()
        },
    });
    if !allowed { request.give_up(); }
    let id = h.fresh_id();
    let owner = FrameTask::of(h, h.frames.frame_of_doc(doc));
    h.deferred_fetches.0.insert(id, DeferredFetch { owner, doc, target, size, signal, activated: false, held: true, request: request.clone() });
    if let Some(signal) = signal {
        let give_up = vm.new_native_fn("", 0, |cx, _, _| with_host(cx, |_, h| { h.give_up_aborted_fetches(); Ok(JsValue::UNDEFINED) }), false);
        attach_abort_hook(h, signal, AbortHook::Algorithm(give_up));
    }
    if let Some(ms) = after {
        // Past what a clock can tell, the end of the document comes first.
        if let Ok(delay) = Duration::try_from_secs_f64(ms / 1000.) { h.worker.send_deferred(&request, delay); }
    }
    Ok(h.alloc(vm, HostClass::FetchLaterResult, id, vec![]))
}

impl WebHost {
    fn give_up_aborted_fetches(&mut self) {
        for f in self.deferred_fetches.0.values() {
            if f.signal.and_then(|id| self.host_aborts.get(&id)).is_some_and(|signal| signal.aborted) { f.request.give_up(); }
        }
    }

    /// Sends what documents that are gone still held back; with `all`, what every document does.
    pub(crate) fn send_deferred_fetches(&self, all: bool) {
        for f in self.deferred_fetches.0.values() {
            if all || !self.frame_task_live(f.owner) { self.worker.send_deferred(&f.request, Duration::ZERO); }
        }
    }
}

/// The frame element around `doc` and the document it is in; `None` for a top-level document.
fn container(h: &WebHost, doc: NodeId) -> Option<(NodeId, NodeId)> {
    let iframe = h.frames.frame_of_doc(doc).filter(|iframe| !h.frames.popups.contains_key(iframe))?;
    Some((iframe, h.owner_document(iframe)))
}

/// The document whose quota `doc` draws on: the outermost around it that only documents of its
/// origin separate from it.
fn control_document(h: &WebHost, mut doc: NodeId) -> NodeId {
    while let Some((_, parent)) = container(h, doc) {
        if !h.document_origin(parent).same_origin(&h.document_origin(doc)) { break; }
        doc = parent;
    }
    doc
}

/// What the control document `doc` and the documents that draw on it may hold back, with what it
/// leaves to the frames of other origins.
fn quota(h: &WebHost, doc: NodeId) -> usize {
    let allowed = h.feature_allowed(doc, "deferred-fetch", false);
    let minimal = h.feature_allowed(doc, "deferred-fetch-minimal", true);
    let Some((iframe, parent)) = container(h, doc) else {
        return if !allowed { 0 } else if minimal { TOP_LEVEL_QUOTA - MINIMAL_RESERVE } else { TOP_LEVEL_QUOTA };
    };
    match shares(h, control_document(h, parent)).into_iter().find(|&(frame, _)| frame == iframe) {
        Some((_, NORMAL_QUOTA)) if allowed => NORMAL_QUOTA,
        Some((_, MINIMAL_QUOTA)) if minimal => MINIMAL_QUOTA,
        _ => 0,
    }
}

/// What the control document `control` leaves to each frame whose `src` is of another origin. A
/// frame that took itself to another origin gets nothing.
fn shares(h: &WebHost, control: NodeId) -> Vec<(NodeId, usize)> {
    let mut left = quota(h, control);
    let mut minimal_left = if container(h, control).is_none() { MINIMAL_RESERVE } else { 0 };
    let mut frames: Vec<NodeId> = h.frames.by_iframe.keys().copied().filter(|&iframe| {
        !h.frames.popups.contains_key(&iframe) && h.frame_task_live(FrameTask::of(h, Some(iframe)))
            && control_document(h, h.owner_document(iframe)) == control
    }).collect();
    frames.sort_unstable();
    frames.into_iter().filter_map(|iframe| {
        let parent = h.owner_document(iframe);
        let (policy, embedder) = (&h.frames.by_iframe[&iframe].container_policy, h.document_origin(parent));
        let src = policy.src.clone().unwrap_or_else(Origin::opaque);
        if src.same_origin(&embedder) { return None; }
        let inherits = |feature, everywhere| h.feature_allowed(parent, feature, everywhere)
            && policy.allows(feature, &src, &embedder).unwrap_or(everywhere);
        let share = if inherits("deferred-fetch", false) && left >= NORMAL_QUOTA {
            left -= NORMAL_QUOTA;
            NORMAL_QUOTA
        } else if inherits("deferred-fetch-minimal", true) && minimal_left >= MINIMAL_QUOTA {
            minimal_left -= MINIMAL_QUOTA;
            MINIMAL_QUOTA
        } else { return None };
        Some((iframe, share))
    }).collect()
}

/// What `doc` may hold back now for the origin `target`.
fn available_quota(h: &WebHost, doc: NodeId, target: &Origin) -> usize {
    let control = control_document(h, doc);
    let given: usize = shares(h, control).iter().filter(|&&(_, share)| share == NORMAL_QUOTA).map(|(_, share)| share).sum();
    let (mut left, mut for_target) = (quota(h, control).saturating_sub(given), NORMAL_QUOTA);
    for f in h.deferred_fetches.0.values().filter(|f| f.request.pending() && control_document(h, f.doc) == control) {
        left = left.saturating_sub(f.size);
        if f.target.same_origin(target) { for_target = for_target.saturating_sub(f.size); }
    }
    left.min(for_target)
}
