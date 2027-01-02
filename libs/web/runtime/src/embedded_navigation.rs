//! A frame response stays owned by the fetch service until the browser consumes it.
//! The parent can name a completed request. It cannot supply bytes or a final URL for
//! the child that will receive a storage grant.
use crate::fetch_worker::{DecodedPayload, FetchJob, ResourceKind};
use crate::session::{Intent, Pending};
use crate::site_wire::{FetchedDocument, NavigationTransfer, SiteLoad};
use makepad_web_net::{FetchMetadata, Origin, Url};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct FrameRequestId {
    pub navigation: u64,
    pub iframe: u64,
    pub load: u64,
}

/// Only the host's accepted response, including the container policies it
/// applied, can relax the restrictions on a new document.
#[derive(Default)]
pub struct FrameSandbox(Option<String>);

impl FrameSandbox {
    pub fn from_load(load: &SiteLoad) -> Self {
        let SiteLoad::Transfer(t) = load else { return Self::default() };
        let Ok(doc) = &t.response else { return Self::default() };
        Self(crate::csp::Csp::from_headers(&doc.headers, &doc.final_url).sandbox)
    }

    pub fn opaque(&self) -> bool {
        self.0.as_ref().is_some_and(|tokens| !crate::doc_policy::has_token(tokens, "allow-same-origin"))
    }
}

#[derive(Default)]
pub struct FrameResponses {
    policy: FrameSandbox,
    pub(crate) opfs: std::sync::OnceLock<crate::opfs_store::OpfsSession>,
    pub(crate) pickers: Mutex<std::collections::VecDeque<Weak<crate::form_build::PickerRequest>>>,
    frames: Mutex<HashMap<FrameRequestId, (Origin, SiteLoad)>>,
    sandboxed: Mutex<std::collections::HashSet<FrameRequestId>>,
    root: Mutex<Option<(u64, Result<FetchedDocument, String>)>>,
    pub(crate) storage: Option<crate::StorageClient>,
    /// The browser consumes the responses in another process: only complete ones reach it.
    remote: bool,
}

#[derive(Default, Clone)]
pub struct FramePlacements(Arc<Mutex<HashMap<u64, Weak<FrameResponses>>>>);

impl FramePlacements {
    pub fn register(&self, wire: u64, storage: Option<crate::StorageClient>) -> Arc<FrameResponses> {
        self.register_document(wire, storage, FrameSandbox::default())
    }

    pub fn register_document(&self, wire: u64, storage: Option<crate::StorageClient>, policy: FrameSandbox) -> Arc<FrameResponses> {
        let responses = Arc::new(FrameResponses { storage, policy, ..Default::default() });
        self.0.lock().unwrap().insert(wire, Arc::downgrade(&responses));
        responses
    }

    /// The inbox of a page whose browser is another process.
    pub(crate) fn register_remote(&self, wire: u64, storage: Option<crate::StorageClient>) -> Arc<FrameResponses> {
        let responses = Arc::new(FrameResponses { storage, remote: true, ..Default::default() });
        self.0.lock().unwrap().insert(wire, Arc::downgrade(&responses));
        responses
    }

    pub fn remove(&self, wire: u64) { self.0.lock().unwrap().remove(&wire); }

    pub(crate) fn for_wire(&self, wire: u64) -> Option<Arc<FrameResponses>> {
        self.0.lock().unwrap().get(&wire)?.upgrade()
    }
}

impl FrameResponses {
    pub(crate) fn record_from_transport(&self, response: Result<FetchedDocument, String>) {
        *self.root.lock().unwrap() = Some((0, response));
    }

    pub(crate) fn take_for_transport(&self, key: FrameRequestId) -> Option<(Origin, SiteLoad)> {
        self.frames.lock().unwrap().remove(&key)
    }

    pub(crate) fn put_from_transport(&self, key: FrameRequestId, parent: Origin, load: SiteLoad) {
        self.frames.lock().unwrap().insert(key, (parent, load));
    }

    /// Whether the document at `url` belongs to another placement of this process, which can
    /// take its body while it arrives.
    pub(crate) fn hands_over(&self, url: &Url) -> bool {
        !self.remote && self.storage.as_ref().is_some_and(|s| !s.allows(&url.origin()))
    }

    /// The answer of navigation `nav` whose body still arrives.
    pub(crate) fn record_live(&self, nav: u64, document: FetchedDocument) {
        *self.root.lock().unwrap() = Some((nav, Ok(document)));
    }

    pub(crate) fn record_navigation(&self, nav: u64, requested: &Url, result: &Result<DecodedPayload, String>) {
        let response = match result {
            Ok(DecodedPayload::Bytes { bytes, headers, content_type, final_url, status, .. }) => {
                if self.storage.as_ref().is_some_and(|s| s.allows(&final_url.origin())) { return; }
                let mime = content_type.as_deref().unwrap_or("").split(';').next().unwrap_or("").trim().to_ascii_lowercase();
                Ok(FetchedDocument { bytes: bytes.clone(), headers: headers.clone(), final_url: final_url.clone(),
                    content_type: content_type.clone(), mime, status: *status, timing: None, rest: None })
            }
            Err(err) if !self.storage.as_ref().is_some_and(|s| s.allows(&requested.origin())) => Err(err.clone()),
            _ => return,
        };
        *self.root.lock().unwrap() = Some((nav, response));
    }

    /// The browser consumes the fetch worker's response. Only navigation intent and timing
    /// come back from the site that requested the handoff.
    pub fn navigation(&self, load: SiteLoad) -> Option<SiteLoad> {
        let SiteLoad::Transfer(t) = load else {
            return matches!(load, SiteLoad::Traverse(_)).then_some(load);
        };
        let mut t = Arc::unwrap_or_clone(t);
        let (_, mut response) = self.root.lock().unwrap().take()?;
        match (&mut response, &t.response) {
            (Ok(actual), Ok(sent)) if actual.final_url == sent.final_url => actual.timing = sent.timing,
            (Err(_), Err(_)) => {}
            _ => return None,
        }
        t.response = response;
        Some(SiteLoad::Transfer(Arc::new(t)))
    }

    pub(crate) fn request(&self, job: &FetchJob) -> Option<(FrameRequestId, Origin)> {
        let ResourceKind::FrameDoc { iframe_id, load_id } = job.kind else { return None };
        Some((FrameRequestId { navigation: job.nav_id.0, iframe: iframe_id, load: load_id }, self.storage.as_ref().and_then(|s| s.origin()).or_else(|| job.origin.clone())?))
    }

    pub(crate) fn isolate(&self, key: FrameRequestId) {
        self.sandboxed.lock().unwrap().insert(key);
    }

    pub(crate) fn fetched(&self, key: FrameRequestId, parent: Origin, meta: FetchMetadata, payload: &mut DecodedPayload) {
        let DecodedPayload::Bytes { bytes, headers, final_url, content_type, status, .. } = payload else { return };
        let origin = final_url.origin();
        let isolated = self.sandboxed.lock().unwrap().remove(&key) ||
            headers.iter().any(|(name, _)| name.eq_ignore_ascii_case("content-security-policy"))
                && crate::csp::Csp::from_headers(headers, final_url).sandbox.as_ref()
                    .is_some_and(|tokens| !crate::doc_policy::has_token(tokens, "allow-same-origin"));
        if !matches!(final_url.scheme(), "https" | "http" | "data" | "blob") || (!isolated && parent == origin) { return; }
        let mime = crate::frames_nav::sniff_mime(content_type.as_deref(), final_url);
        let pending = Pending { url: final_url.clone(), intent: Intent::Push, restore: None,
            referrer: meta.referrer, referrer_policy: meta.referrer_policy };
        let document = FetchedDocument { bytes: std::mem::take(bytes), headers: headers.clone(), final_url: final_url.clone(),
            content_type: content_type.clone(), mime, status: *status, timing: None, rest: None };
        let load = SiteLoad::Transfer(Arc::new(NavigationTransfer { pending, response: Ok(document), started: None }));
        self.frames.lock().unwrap().insert(key, (parent, load));
    }

    pub(crate) fn contains(&self, key: FrameRequestId) -> bool { self.frames.lock().unwrap().contains_key(&key) }
    pub(crate) fn discard(&self, key: FrameRequestId) { self.frames.lock().unwrap().remove(&key); }
    pub(crate) fn cancel_before(&self, nav: u64) {
        self.sandboxed.lock().unwrap().retain(|k| k.navigation >= nav);
        self.frames.lock().unwrap().retain(|k, _| k.navigation >= nav);
        let mut root = self.root.lock().unwrap();
        if root.as_ref().is_some_and(|(id, _)| *id < nav) { root.take(); }
    }

    /// Consumes the actual fetch response once, checking the initiating origin against the
    /// browser's committed parent document.
    pub fn take(&self, key: FrameRequestId, parent: &Url) -> Option<SiteLoad> {
        let (origin, load) = self.frames.lock().unwrap().remove(&key)?;
        // Opaque origin nonces are local to the renderer. The inbox itself
        // belongs to exactly one wire and carries its host-enforced policy.
        if self.policy.opaque() {
            return matches!(origin, Origin::Opaque(_)).then_some(load);
        }
        (origin == parent.origin()).then_some(load)
    }
}

impl crate::site_wire::EmbeddedFrameRequest {
    pub fn opaque(&self) -> bool {
        self.sandbox.as_ref().is_some_and(|tokens| !crate::doc_policy::has_token(tokens, "allow-same-origin"))
    }

    /// The frame element's sandbox is an additional policy. A response
    /// cannot remove its restrictions with a more permissive CSP.
    pub fn consume(&self, inbox: &FrameResponses, parent: &Url) -> Option<SiteLoad> {
        let mut load = if let Some(html) = &self.inline_document {
            // Inline bytes are supplied by the embedding document. They must
            // never inherit a network origin, even for an invalid wire request.
            if !self.opaque() && !inbox.policy.opaque() { return None; }
            let url = Url::parse(if html.is_empty() { "about:blank" } else { "about:srcdoc" }).ok()?;
            let pending = Pending { url: url.clone(), intent: Intent::Push, restore: None,
                referrer: Some(parent.clone()), referrer_policy: Default::default() };
            let document = FetchedDocument { bytes: html.as_bytes().to_vec(), headers: Vec::new(), final_url: url,
                content_type: Some("text/html;charset=UTF-8".into()), mime: "text/html".into(), status: 200, timing: None, rest: None };
            SiteLoad::Transfer(Arc::new(NavigationTransfer { pending, response: Ok(document), started: None }))
        } else {
            inbox.take(self.request, parent)?
        };
        for tokens in inbox.policy.0.iter().chain(&self.sandbox) {
            let SiteLoad::Transfer(transfer) = &mut load else { return None };
            let doc = Arc::make_mut(transfer).response.as_mut().ok()?;
            let mut policy = String::from("sandbox");
            for token in tokens.split_ascii_whitespace().filter(|s| s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')) {
                policy.push(' ');
                policy.push_str(token);
            }
            doc.headers.push(("content-security-policy".into(), policy.into()));
        }
        Some(load)
    }
}
