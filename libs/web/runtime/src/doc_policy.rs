#![forbid(unsafe_code)]
//! What a document's response or creator settles about it besides its origin: the
//! `document.domain` shared by the documents of one origin object, whether its agent cluster is
//! keyed by origin, and the response's content security and permissions policies.
//!
//! An `about:blank` or `srcdoc` document shares `document.domain` with its creator, but
//! inherits permissions through the frame's container like any other document.

use crate::csp::{Destination, Request};
use crate::js_host::WebHost;
use makepad_compact_str::CompactStr;
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_web_dom::NodeId;
use makepad_web_net::origin::{StorageNamespace, StoragePartition};
use makepad_web_net::security_headers::PermissionsPolicy;
use makepad_web_net::{Origin, Url};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

/// Browser-issued identity of one live document. Reloading a document or
/// replacing its process changes the principal without moving its storage.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct DocumentPrincipal {
    pub context_id: u64,
    pub frame_id: u64,
    pub doc_incarnation: u64,
    pub process_incarnation: u64,
    pub origin: Origin,
    pub namespace: StorageNamespace,
}

impl DocumentPrincipal {
    pub fn storage_partition(&self, top: &Origin) -> Option<StoragePartition> {
        self.namespace.storage_partition(top, &self.origin)
    }
}

/// The response policies collected together by `DocMeta`. Only the content
/// security policy is shared with the creator of an object URL.
#[derive(Default)]
pub(crate) struct ResponsePolicies {
    csp: crate::csp::Csp,
    permissions: PermissionsPolicy,
}

pub(crate) use ResponsePolicies as Csp;

impl ResponsePolicies {
    pub(crate) fn from_headers(headers: &[(CompactStr, CompactStr)], url: &Url) -> Self {
        Self { csp: crate::csp::Csp::from_headers(headers, url), permissions: PermissionsPolicy::from_headers(headers) }
    }
}

/// The permissions a frame element gives the document in it, from its `allow` and
/// `allowfullscreen` (Permissions Policy §9.6).
pub(crate) struct ContainerPolicy {
    pub allow: String,
    pub fullscreen: bool,
    /// The origin of the element's `src`; `None` for one that only its document has.
    pub src: Option<Origin>,
}

impl ContainerPolicy {
    /// Whether a document of `origin`, embedded by one of `embedder`, gets `feature`; `None`
    /// when the element does not say.
    pub(crate) fn allows(&self, feature: &str, origin: &Origin, embedder: &Origin) -> Option<bool> {
        let directive = self.allow.split(';').find_map(|d| {
            let mut tokens = d.split_ascii_whitespace();
            (tokens.next()? == feature).then_some(tokens)
        });
        let Some(targets) = directive else { return (self.fullscreen && feature == "fullscreen").then_some(true) };
        let is_src = || self.src.as_ref().map_or(matches!(origin, Origin::Opaque(_)), |src| src.same_origin(origin));
        let mut targets = targets.peekable();
        if targets.peek().is_none() { return Some(is_src()); }
        Some(targets.any(|t| match t {
            "*" => true,
            t if t.eq_ignore_ascii_case("'self'") => embedder.same_origin(origin),
            t if t.eq_ignore_ascii_case("'src'") => is_src(),
            t => !t.contains('*') && Url::parse(t).is_ok_and(|url| {
                url.scheme() != "blob" && url.username().is_empty() && url.password().is_empty()
                    && !matches!(origin, Origin::Opaque(_)) && url.origin().same_origin(origin)
            }),
        }))
    }
}

/// The sandbox applies the intersection of the response and container
/// allowances. Borrow both so a changed attribute cannot leave stale flags.
#[derive(Clone, Copy, Default)]
pub struct SandboxFlags<'a> {
    response: Option<&'a str>,
    container: Option<&'a str>,
}

impl<'a> SandboxFlags<'a> {
    pub fn is_sandboxed(self) -> bool { self.response.is_some() || self.container.is_some() }

    pub fn allows(self, token: &str) -> bool { self.lists().all(|list| has_token(list, token)) }

    fn lists(self) -> impl Iterator<Item = &'a str> {
        self.container.into_iter().chain(self.response)
    }
}

/// Document-scoped policy. Clones share their CSP until one document adds a
/// meta policy. The origin-domain object remains shared with its creator.
#[derive(Clone, Default)]
pub struct EffectivePolicy {
    /// What `document.domain` was set to, for every document of this origin object.
    domain: Rc<RefCell<Option<String>>>,
    /// Whether the document is a secure context.
    pub secure: bool,
    /// Whether the document's agent cluster is keyed by origin, which `document.domain` does not
    /// relax. What its response asked for, until [`WebHost::settle_agent_cluster`].
    pub origin_keyed: bool,
    pub(crate) csp: Arc<crate::csp::Csp>,
    permissions: Option<Rc<PermissionsPolicy>>,
}

pub use EffectivePolicy as DocPolicy;

impl EffectivePolicy {
    pub fn from_headers(url: &Url, secure: bool, headers: &[(CompactStr, CompactStr)]) -> Self {
        Self::new(secure, origin_agent_cluster(headers), ResponsePolicies::from_headers(headers, url))
    }

    /// The record of a document whose response may ask for an origin-keyed
    /// agent cluster, which only secure contexts get.
    pub(crate) fn new(secure: bool, requested: Option<bool>, headers: ResponsePolicies) -> Self {
        Self { domain: Rc::default(), secure, origin_keyed: secure && requested == Some(true),
            csp: Arc::new(headers.csp), permissions: (!headers.permissions.is_empty()).then(|| Rc::new(headers.permissions)) }
    }

    /// Puts the policy of a `<meta>` element in force for this document alone.
    pub fn add_meta(&mut self, policy: &str) { Arc::make_mut(&mut self.csp).add_meta(policy); }

    pub fn enforces(&self, directive: &str) -> bool { self.csp.enforces(directive) }

    pub fn permissions(&self) -> Option<&PermissionsPolicy> { self.permissions.as_deref() }

    pub fn sandbox_flags<'a>(&'a self, container: Option<&'a str>) -> SandboxFlags<'a> {
        SandboxFlags { response: self.csp.sandbox.as_deref(), container }
    }

    pub(crate) fn domain(&self) -> Option<String> { self.domain.borrow().clone() }
    pub(crate) fn set_domain(&self, domain: String) { *self.domain.borrow_mut() = Some(domain); }
}

/// The agent cluster of a document, or of the workers it made.
#[derive(Clone)]
pub struct AgentCluster { origin: Origin, origin_keyed: bool }

impl AgentCluster {
    /// Every document of an origin is keyed alike, so one origin is one cluster; site-keyed
    /// ones hold a whole site.
    pub(crate) fn is(&self, other: &Self) -> bool {
        self.origin.same_origin(&other.origin)
            || !self.origin_keyed && !other.origin_keyed && self.origin.same_site(&other.origin)
    }
}

/// What a document without a response of its own was made of, to make it again when the session
/// history comes back to it, or for the document that takes its place.
#[derive(Clone, Default)]
pub(crate) struct DocSeed {
    pub origin: Option<Origin>,
    pub base: Option<Url>,
    pub policy: DocPolicy,
    /// The markup of a `srcdoc`.
    pub html: Option<Rc<str>>,
    pub last_modified: Option<f64>,
}

pub(crate) fn has_token(list: &str, token: &str) -> bool {
    list.split_ascii_whitespace().any(|t| t.eq_ignore_ascii_case(token))
}

/// `Origin-Agent-Cluster`, a structured boolean.
pub(crate) fn origin_agent_cluster(headers: &[(CompactStr, CompactStr)]) -> Option<bool> {
    let (_, value) = headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("origin-agent-cluster"))?;
    match value.split(';').next()?.trim() { "?1" => Some(true), "?0" => Some(false), _ => None }
}

impl WebHost {
    pub(crate) fn doc_policy(&self, doc: NodeId) -> DocPolicy {
        self.documents.policies.get(&doc).cloned().unwrap_or_default()
    }

    /// Whether script of `doc` may go to local files: that of a local file, where the host shows
    /// them at all, and of a blank document in one. A web document in a local page may not.
    pub(crate) fn opens_local_files(&self, doc: NodeId) -> bool {
        self.config.allow_file_urls && self.page.is_file && matches!(self.document_url(doc).scheme(), "file" | "about")
            && matches!(self.document_origin(doc), Origin::Opaque(_)) && !self.in_opaque_sandbox(doc)
    }

    /// [`Self::opens_local_files`] for the document here that has the opaque `origin`, which it
    /// shares only with blank documents it made.
    pub(crate) fn origin_opens_local_files(&self, origin: &Origin) -> bool {
        std::iter::once(self.page.doc).chain(self.frames.by_iframe.values().filter(|f| f.active).map(|f| f.doc))
            .any(|doc| self.opens_local_files(doc) && self.document_origin(doc) == *origin)
    }

    /// Local documents have no response declaration, even when their creator's
    /// origin and CSP were copied to the initial document.
    pub(crate) fn declared_permissions(&self, doc: NodeId) -> Option<&PermissionsPolicy> {
        if self.document_url_ref(doc)?.scheme() == "about" { return None; }
        self.documents.policies.get(&doc)?.permissions()
    }

    /// A declaration must let the parent use a feature itself as well as
    /// delegate it. The container's default still applies with a `*` header.
    pub(crate) fn inherits_feature(&self, mut doc: NodeId, feature: &str, everywhere: bool) -> bool {
        if !self.feature_allowed(doc, feature, everywhere) { return false; }
        while let Some(frame) = self.frames.frame_of_doc(doc) {
            if self.frames.popups.contains_key(&frame) { break; }
            let parent = self.owner_document(frame);
            if let Some(policy) = self.declared_permissions(parent) {
                let origin = self.document_origin(parent);
                if policy.allows(feature, &origin, &origin) == Some(false)
                    || policy.allows(feature, &origin, &self.document_origin(doc)) == Some(false) { return false; }
            }
            doc = parent;
        }
        true
    }

    /// The record of a document at `url` in `iframe` without a response of its own, which
    /// `source` made or navigated there.
    pub(crate) fn inherited_policy(&self, iframe: NodeId, source: NodeId, url: &Url) -> DocPolicy {
        let policy = self.doc_policy(source);
        if url.scheme() == "about" { return policy; }
        let csp = match url.scheme() {
            // The navigator can be a different document from the object URL's creator.
            "blob" => self.blob_url(url).map(|entry| entry.creator_csp.clone()).unwrap_or(policy.csp),
            "data" | "javascript" => policy.csp,
            _ => Arc::default(),
        };
        DocPolicy { secure: self.secure_in(iframe, url), csp, ..DocPolicy::default() }
    }

    /// Whether a document at `url` is a secure context in `iframe`: as secure as its embedder
    /// when the address holds the document itself.
    pub(crate) fn secure_in(&self, iframe: NodeId, url: &Url) -> bool {
        let embedder = self.doc_policy(self.owner_document(iframe)).secure;
        match url.scheme() {
            "data" | "blob" => embedder,
            _ => (embedder || self.frames.popups.contains_key(&iframe)) && makepad_web_net::is_potentially_trustworthy(url),
        }
    }

    pub(crate) fn document_seed(&self, doc: NodeId) -> DocSeed {
        let html = self.frames.frame_of_doc(doc).and_then(|f| self.frames.by_iframe.get(&f)?.srcdoc.clone());
        DocSeed { origin: Some(self.document_origin(doc)), base: self.documents.about_bases.get(&doc).cloned(),
            policy: self.doc_policy(doc), html, last_modified: None }
    }

    /// Settles how the agent cluster of `doc`, whose policy and origin are known, is keyed
    /// (HTML "obtain a similar-origin window agent"): as the first document of its origin in
    /// this browsing context group was. One of an opaque origin shares neither agent nor
    /// `document.domain`.
    pub(crate) fn settle_agent_cluster(&mut self, doc: NodeId) {
        let origin = self.document_origin(doc);
        let opaque = matches!(origin, Origin::Opaque(_));
        let Some(requested) = self.documents.policies.get(&doc).map(|p| p.origin_keyed) else { return };
        let group = self.context_group(self.frames.frame_of_doc(doc));
        let origin_keyed = opaque || group.is_none() && self.page.cross_origin_isolated()
            || *self.documents.agent_keys.entry((group, origin)).or_insert(requested);
        let Some(policy) = self.documents.policies.get_mut(&doc) else { return };
        policy.origin_keyed = origin_keyed;
        if opaque { policy.domain = Rc::default(); }
    }

    /// The window without an opener whose browsing context group `context` is in, or `None` for the page's.
    pub(crate) fn context_group(&self, mut context: Option<NodeId>) -> Option<NodeId> {
        loop {
            context = crate::frame_proxy::top_context_of(self, context);
            let popup = self.frames.popups.get(&context?)?;
            if popup.features.noopener { return context; }
            context = popup.opener;
        }
    }

    pub(crate) fn agent_cluster(&self, doc: NodeId) -> AgentCluster {
        AgentCluster { origin: self.document_origin(doc), origin_keyed: self.doc_policy(doc).origin_keyed }
    }

    fn frame_sandbox(&self, iframe: NodeId) -> SandboxFlags<'_> {
        let container = self.page.dom.get_attr(iframe, "sandbox");
        let policy = self.frames.by_iframe.get(&iframe).and_then(|f| self.documents.policies.get(&f.doc));
        policy.map_or(SandboxFlags { container, response: None }, |p| p.sandbox_flags(container))
    }

    /// The sandboxing token lists on what `iframe` shows: its attribute's and its document's CSP's.
    pub(crate) fn sandbox_lists(&self, iframe: NodeId) -> impl Iterator<Item = &str> {
        self.frame_sandbox(iframe).lists()
    }

    /// The `sandbox` directive of `doc`'s own policies.
    pub(crate) fn csp_sandbox(&self, doc: NodeId) -> Option<&str> {
        self.documents.policies.get(&doc)?.csp.sandbox.as_deref()
    }

    /// Whether what `iframe` shows is sandboxed without the `token` that would allow something.
    pub(crate) fn sandboxes_without(&self, iframe: NodeId, token: &str) -> bool {
        !self.frame_sandbox(iframe).allows(token)
    }

    pub(crate) fn image_allowed(&mut self, doc: NodeId, url: &Url) -> bool {
        self.settle_meta_policies(doc);
        let mut url = url.clone();
        self.upgrade_insecure(doc, &mut url);
        self.csp_allows_request(doc, &Request::new(&url, Destination::Image), None)
    }

    /// Refuses a worklet module of `doc` from a URL its policies do not take scripts from.
    pub(crate) fn check_worklet_module(&mut self, vm: &mut Vm, doc: NodeId, url: &Url) -> JsResult<()> {
        if self.csp_allows_request(doc, &Request::new(url, Destination::Script), Some(vm)) { return Ok(()); }
        let message = format!("Content-Security-Policy refused the worklet module {url}");
        self.console(2, message.clone());
        Err(self.dom_exception(vm, "AbortError", &message))
    }
}

/// Whether two origins with these `document.domain` values are same origin-domain (HTML §7.1.1).
pub(crate) fn same_origin_domain(a: (&Origin, Option<String>), b: (&Origin, Option<String>)) -> bool {
    match (a, b) {
        ((a, None), (b, None)) => a.same_origin(b),
        ((Origin::Tuple { scheme: a, .. }, Some(x)), (Origin::Tuple { scheme: b, .. }, Some(y))) => a == b && x == y,
        _ => false,
    }
}
