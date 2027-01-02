#![forbid(unsafe_code)]
//! `<link rel=preload>` (HTML §4.6.7.20): the page's document loads a resource ahead of the
//! request that shows it, which takes the answer in the fetch pool. A preloaded image loads
//! with the page's pictures instead (`media_js`).
use super::PendingFetchJob;
use crate::csp::{Csp, Destination, RedirectCheck, Request};
use crate::fetch_worker::{EarlyHint, FetchId, FetchJob, FetchPriority, NavId, PreloadSource, ResourceKind};
use crate::js_host::{HostAction, WebHost};
use crate::link_header::{self, Link};
use crate::session::{Events, PageSession};
use crate::session_ext::CorsSetting;
use makepad_compact_str::CompactStr;
use makepad_web_css::{parse_media_query_list, tokenize};
use makepad_web_dom::tree_builder::{PreloadHint, PreloadKind};
use makepad_web_dom::{ElementData, NodeId};
use makepad_web_net::fetch::CacheMode;
use makepad_web_net::{ConnectionHint, CrossOriginEmbedderPolicy, FetchMetadata, MimeType, Origin, RedirectMode, ReferrerPolicy,
    RequestDestination, Url};
use std::collections::HashMap;
use std::sync::Arc;

/// The preloads of the page's document.
#[derive(Default)]
pub(crate) struct Preloads {
    /// What each `<link>` asked for last, so that another look at it asks for nothing.
    asked: HashMap<NodeId, (RequestDestination, String)>,
    /// The links to tell how their load ends.
    loading: HashMap<FetchId, NodeId>,
    scanner: Option<ScannerPolicy>,
    warmed: HashMap<Origin, ConnectionHint>,
}

impl Preloads {
    pub(crate) fn prune(&mut self, freed: &impl Fn(&NodeId) -> bool) {
        self.asked.retain(|link, _| !freed(link));
        self.loading.retain(|_, link| !freed(link));
    }
}

/// Whether `t` names a font format; MIME Sniffing counts every `font/*` as a font.
fn is_known_font(t: &MimeType) -> bool {
    t.is_font() && t.essence().strip_prefix("font/")
        .is_none_or(|format| matches!(format, "collection" | "otf" | "sfnt" | "ttf" | "woff" | "woff2"))
}

/// What `link` is for, unless its `as` names nothing this engine preloads, or its `type` nothing
/// it can show there.
pub(crate) fn destination(link: &ElementData) -> Option<RequestDestination> {
    preload_destination(link.attr("as")?, link.attr("type"))
}

fn preload_destination(as_: &str, ty: Option<&str>) -> Option<RequestDestination> {
    let as_ = as_.trim();
    let is = |name: &str| as_.eq_ignore_ascii_case(name);
    let (destination, shows): (_, fn(&MimeType) -> bool) = if is("style") {
        (RequestDestination::Style, |t| t.essence() == "text/css")
    } else if is("script") {
        (RequestDestination::Script, MimeType::is_javascript)
    } else if is("font") {
        (RequestDestination::Font, is_known_font)
    } else if is("image") {
        (RequestDestination::Image, |t| crate::picture_src::supports_image_mime(&t.essence()))
    } else if is("track") {
        (RequestDestination::Track, |t| t.essence() == "text/vtt")
    } else if is("fetch") {
        (RequestDestination::Empty, |_| true)
    } else {
        return None;
    };
    let shown = ty.is_none_or(|t| t.is_empty() || MimeType::parse(t).is_some_and(|t| shows(&t)));
    shown.then_some(destination)
}

/// The origins a document's `<link rel=preconnect|dns-prefetch>` elements and `Link` header may
/// warm. Past these a hint would hold a connection the document's own loads may want more; what
/// it names still loads when the document asks for it.
const MAX_WARMED_ORIGINS: usize = 6;

fn warm(h: &mut WebHost, url: Url, kind: ConnectionHint, policy: &Csp) {
    let Some(nav) = h.xhrs.navigation else { return };
    if !h.config.loads_subresources() || !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty() || !url.password().is_empty() || makepad_web_net::is_blocked_port(&url)
        || h.page.url.scheme() == "https" && url.scheme() != "https"
        || !policy.check_request(&Request::new(&url, Destination::Connect), |_| {}) { return; }
    let origin = url.origin();
    match h.preloads.warmed.get(&origin) {
        Some(&old) if old == ConnectionHint::Preconnect || old == kind => return,
        None if h.preloads.warmed.len() >= MAX_WARMED_ORIGINS => return,
        _ => {}
    }
    h.preloads.warmed.insert(origin, kind);
    h.worker.warm_connection(nav, h.page.origin.clone(), url, kind, None);
}

/// Who asks for what a `Link` header names (RFC 8288): the document at `base` or, for a 103
/// answer, the navigation to it, under `policy`.
struct LinkAsker<'a> {
    base: &'a Url,
    origin: Origin,
    referrer: Option<Url>,
    referrer_policy: ReferrerPolicy,
    embedder_policy: CrossOriginEmbedderPolicy,
    policy: &'a Arc<Csp>,
}

impl LinkAsker<'_> {
    /// Where `link` leads, when that is a place on the web proper the asker may name.
    fn target(&self, link: &Link<'_>) -> Option<Url> {
        let mut url = Url::parse_with_base(link.target, self.base).ok()?;
        if url.scheme() == "http" && self.policy.enforces("upgrade-insecure-requests") { url.set_protocol("https:"); }
        (matches!(url.scheme(), "http" | "https") && url.username().is_empty() && url.password().is_empty()).then_some(url)
    }

    /// The request `link` makes when it is a `rel=preload` of a style sheet, script, font or
    /// image that the policy allows: the one a scanner makes for the element that shows it.
    fn preload(&self, link: &Link<'_>, url: Url, nav_id: NavId, fetch_id: FetchId)
        -> Option<(FetchJob, FetchMetadata, Option<Box<RedirectCheck>>, FetchPriority)> {
        if !link.has_rel("preload") { return None; }
        let destination = preload_destination(link.param("as")?, link.param("type"))?;
        if !matches!(destination, RequestDestination::Style | RequestDestination::Script | RequestDestination::Font | RequestDestination::Image) {
            return None;
        }
        let mut check = Request::new(&url, policy_destination(destination));
        check.nonce = link.param("nonce").unwrap_or_default();
        check.integrity = link.param("integrity").unwrap_or_default();
        if !self.policy.check_request(&check, |_| {}) { return None; }
        let redirects = (!self.policy.policies().is_empty()).then(|| RedirectCheck::new(self.policy, &check));
        let (mode, credentials) = CorsSetting::from_attr(link.param("crossorigin")).mode_and_credentials();
        let job = FetchJob {
            nav_id, fetch_id, kind: ResourceKind::JsFetch { fetch_id, stream_body: false, cache: CacheMode::Default },
            url, origin: Some(self.origin.clone()), allow_file: false, method: "GET".into(),
            headers: Vec::new(), body: Vec::new(), mode, credentials, redirect: RedirectMode::Follow,
        };
        let meta = FetchMetadata {
            destination, referrer: self.referrer.clone(),
            referrer_policy: link.param("referrerpolicy").and_then(ReferrerPolicy::parse_token).unwrap_or(self.referrer_policy),
            user_activated: false, embedder_policy: self.embedder_policy,
            ..Default::default()
        };
        let priority = if destination == RequestDestination::Image { FetchPriority::Normal } else { FetchPriority::RenderBlocking };
        Some((job, meta, redirects, priority))
    }
}

/// Script-created links and documents without a network scanner use the
/// same per-document hint table as parser-discovered links.
pub(crate) fn connection_hint(h: &mut WebHost, node: NodeId, kind: ConnectionHint) {
    let Some(e) = h.page.dom.element_data(node) else { return };
    if e.attr("media").is_some_and(|m| !m.trim().is_empty() && !parse_media_query_list(&tokenize(m)).matches(&h.media_ctx())) { return; }
    let Some(mut url) = e.attr("href").filter(|s| !s.trim().is_empty())
        .and_then(|href| Url::parse_with_base(href, &h.page.base).ok()) else { return };
    h.upgrade_insecure(h.page.doc, &mut url);
    let Some(policy) = h.documents.policies.get(&h.page.doc).map(|p| p.csp.clone()) else { return };
    warm(h, url, kind, &policy);
}

fn policy_destination(destination: RequestDestination) -> Destination {
    match destination {
        RequestDestination::Style => Destination::Style,
        RequestDestination::Script => Destination::Script,
        RequestDestination::Font => Destination::Font,
        RequestDestination::Image => Destination::Image,
        RequestDestination::Track => Destination::Media,
        _ => Destination::Connect,
    }
}

/// Policies ahead of the parser apply only to speculation. In particular a
/// later meta must never block the script the parser is currently awaiting.
struct ScannerPolicy {
    base: Url,
    first_base: bool,
    caught_up: bool,
    pending_referrer: bool,
    csp: Arc<Csp>,
    referrer: ReferrerPolicy,
}

impl PageSession {
    /// A 103 (Early Hints) answer to hop `hop` of the navigation under way (RFC 8297). Over https,
    /// what its `Link` field names to preconnect to or preload starts while the server makes the
    /// document; its own `Content-Security-Policy` holds for these, and the document's for what
    /// the document takes of them.
    pub(crate) fn early_hints_arrived(&mut self, EarlyHint { nav_id, hop, headers }: EarlyHint) {
        if nav_id != self.nav_id || self.pending.is_none() || hop.scheme() != "https" || !self.config.loads_subresources() { return; }
        let policy = Arc::new(Csp::from_headers(&headers, &hop));
        let referrer_policy = headers.iter().filter(|(k, _)| k.eq_ignore_ascii_case("referrer-policy"))
            .filter_map(|(_, v)| ReferrerPolicy::parse_header(v)).last().unwrap_or_default();
        let asker = LinkAsker { base: &hop, origin: hop.origin(), referrer: Some(hop.clone()), referrer_policy,
            embedder_policy: CrossOriginEmbedderPolicy::UnsafeNone, policy: &policy };
        for link in link_header::links(&headers) {
            let Some(url) = asker.target(&link).filter(|url| url.scheme() == "https") else { continue };
            if link.has_rel("preconnect") {
                if policy.check_request(&Request::new(&url, Destination::Connect), |_| {}) { self.worker.early_connect(nav_id, &hop, url); }
            } else if let Some((job, meta, redirects, priority)) = asker.preload(&link, url, nav_id, FetchId(self.worker.handle())) {
                self.worker.early_preload(&hop, job, meta, redirects, priority);
            }
        }
    }

    /// What the `Link` field of the response of the shown document names to warm or preload: what
    /// its scanner does for `<link>` elements of the same, under the document's policies.
    pub(crate) fn document_links(&mut self, headers: &[(CompactStr, CompactStr)]) {
        let h = &mut self.host;
        let links = link_header::links(headers);
        let doc = h.page.doc;
        let Some(policy) = h.documents.policies.get(&doc).map(|p| p.csp.clone()).filter(|_| !links.is_empty()) else { return };
        let base = h.page.base.clone();
        let asker = LinkAsker { base: &base, origin: h.document_origin(doc), referrer: h.document_referrer_url(doc),
            referrer_policy: h.page.referrer_policy, embedder_policy: h.document_coep(doc), policy: &policy };
        for link in &links {
            let Some(url) = asker.target(link) else { continue };
            if link.has_rel("preconnect") || link.has_rel("dns-prefetch") {
                let kind = if link.has_rel("preconnect") { ConnectionHint::Preconnect } else { ConnectionHint::DnsPrefetch };
                warm(h, url, kind, &policy);
            } else if let Some((job, meta, redirects, priority)) = asker.preload(link, url, self.nav_id, FetchId(self.worker.handle())) {
                let _ = self.worker.submit_preload(job, meta, redirects, PreloadSource::Scanner { priority, element: false });
            }
        }
    }

    pub(crate) fn parser_caught_up(&mut self) {
        if let Some(policy) = &mut self.host.preloads.scanner { policy.caught_up = true; }
    }

    pub(crate) fn scan_preloads(&mut self, hints: Vec<PreloadHint>) {
        use PreloadKind::*;
        let h = &mut self.host;
        let doc = h.page.doc;
        let scripts = h.config.enable_js && h.scripts_allowed(doc);
        let live = &h.documents.policies[&doc].csp;
        let mut policy = h.preloads.scanner.take().unwrap_or_else(|| ScannerPolicy {
            base: h.page.base.clone(), first_base: true, referrer: h.page.referrer_policy,
            csp: live.clone(), caught_up: false, pending_referrer: false,
        });
        if std::mem::take(&mut policy.caught_up) {
            // At NeedInput the real parser has seen the entire prefix,
            // including policy and base changes made by scripts.
            policy.pending_referrer = false;
            policy.csp = live.clone();
            policy.base = h.page.base.clone();
        } else if !Arc::ptr_eq(live, &policy.csp) {
            policy.csp.include_meta(live);
        }
        // An inline script may change either property just before a
        // parser blocker. Preserve any still-ahead markup overrides.
        if policy.first_base {
            policy.base = h.page.base.clone();
            policy.first_base = h.page.base == h.page.url;
        }
        if !policy.pending_referrer || h.page.referrer_policy == policy.referrer {
            policy.pending_referrer = false;
            policy.referrer = h.page.referrer_policy;
        }
        for hint in hints {
            let tag = &hint.tag;
            match hint.kind {
                Base => {
                    if !policy.first_base { continue; }
                    policy.first_base = false;
                    if let Ok(url) = Url::parse_with_base(hint.url(), &h.page.url) {
                        if !matches!(url.scheme(), "data" | "javascript")
                            && policy.csp.check(|p| p.allows_url("base-uri", &url), |_| {}) {
                            policy.base = url;
                        }
                    }
                    continue;
                }
                Policy => {
                    let content = tag.attr("content").unwrap_or_default();
                    if tag.attr("http-equiv").is_some_and(|v| v.trim().eq_ignore_ascii_case("content-security-policy")) {
                        Arc::make_mut(&mut policy.csp).add_meta(content);
                    } else if let Some(p) = ReferrerPolicy::parse_meta(content) {
                        policy.referrer = p;
                        policy.pending_referrer = true;
                    }
                    continue;
                }
                _ => {}
            }
            if tag.attr("media").is_some_and(|m| !m.trim().is_empty() && !parse_media_query_list(&tokenize(m)).matches(&h.media_ctx())) {
                continue;
            }
            if Url::contains_dangling_markup(hint.raw_url()) { continue; }
            let Ok(mut url) = Url::parse_with_base(hint.url(), &policy.base) else { continue };
            if !matches!(url.scheme(), "http" | "https") || !url.username().is_empty() || !url.password().is_empty() { continue; }
            if url.scheme() == "http" && policy.csp.enforces("upgrade-insecure-requests") { url.set_protocol("https:"); }
            if matches!(hint.kind, Preconnect | DnsPrefetch) {
                let kind = if hint.kind == Preconnect { ConnectionHint::Preconnect } else { ConnectionHint::DnsPrefetch };
                warm(h, url, kind, &policy.csp);
                continue;
            }
            let module = hint.kind == ModulePreload
                || hint.kind == Script && tag.attr("type").is_some_and(|v| v.trim().eq_ignore_ascii_case("module"));
            let mut cors = CorsSetting::from_attr(tag.attr("crossorigin"));
            if module && cors == CorsSetting::NoCors { cors = CorsSetting::Anonymous; }
            let destination = match hint.kind {
                Script if scripts && (module || tag.attr("nomodule").is_none() && crate::scripts::classic_attributes(|name| tag.attr(name))) =>
                    RequestDestination::Script,
                // Prime the transfer only. Resolution, MIME checks, integrity
                // and execution still belong to the importing module graph.
                ModulePreload if scripts && tag.attr("as").is_none_or(|a| a.is_empty() || a.eq_ignore_ascii_case("script"))
                    && preload_destination("script", tag.attr("type")).is_some() => RequestDestination::Script,
                StyleSheet if tag.attr("disabled").is_none() => RequestDestination::Style,
                Image => RequestDestination::Image,
                Preload if tag.attr("imagesrcset").is_none() => {
                    let Some(dest) = tag.attr("as").and_then(|a| preload_destination(a, tag.attr("type"))) else { continue };
                    dest
                }
                _ => continue,
            };
            let mut check = Request::new(&url, policy_destination(destination));
            check.written = hint.raw_url().split('#').next().unwrap_or_default();
            check.nonce = crate::csp::eligible_nonce(&tag.name, tag.attr("nonce").unwrap_or_default(),
                tag.attrs.iter().map(|(k, v)| (k.as_str(), v.as_str())));
            check.integrity = tag.attr("integrity").unwrap_or_default();
            check.parser_inserted = true;
            if !policy.csp.check_request(&check, |_| {}) { continue; }
            let redirects = (!policy.csp.policies().is_empty()).then(|| crate::csp::RedirectCheck::new(&policy.csp, &check));
            let (mode, credentials) = cors.mode_and_credentials();
            let id = FetchId(self.worker.handle());
            let job = FetchJob {
                nav_id: self.nav_id, fetch_id: id,
                kind: ResourceKind::JsFetch { fetch_id: FetchId(h.fresh_id()), stream_body: false, cache: CacheMode::Default },
                url, origin: Some(h.document_origin(doc)), allow_file: false, method: "GET".into(),
                headers: Vec::new(), body: Vec::new(), mode, credentials, redirect: RedirectMode::Follow,
            };
            let meta = FetchMetadata {
                destination, referrer: h.document_referrer_url(doc),
                referrer_policy: tag.attr("referrerpolicy").and_then(ReferrerPolicy::parse_token).unwrap_or(policy.referrer),
                top_level: h.fetch_top_level(doc),
                user_activated: false, embedder_policy: h.document_coep(doc),
                ..Default::default()
            };
            let blocking = matches!(destination, RequestDestination::Style | RequestDestination::Font)
                || destination == RequestDestination::Script && !module && tag.attr("async").is_none() && tag.attr("defer").is_none();
            let priority = if blocking { FetchPriority::RenderBlocking } else { FetchPriority::Normal };
            let source = PreloadSource::Scanner { priority, element: !matches!(hint.kind, Preload | ModulePreload) };
            let _ = self.worker.submit_preload(job, meta, redirects, source);
        }
        h.preloads.scanner = Some(policy);
    }
}

/// Starts what `link` of the page's document preloads, unless it did before.
pub(crate) fn register(h: &mut WebHost, link: NodeId) {
    let Some(e) = h.page.dom.element_data(link) else { return };
    let Some(destination) = destination(e) else { return };
    let Some(url) = e.attr("href").filter(|href| !href.trim().is_empty())
        .and_then(|href| Url::parse_with_base(href, &h.page.base).ok()) else { return };
    if e.attr("media").is_some_and(|m| !m.trim().is_empty() && !parse_media_query_list(&tokenize(m)).matches(&h.media_ctx())) { return; }
    let (mode, credentials) = CorsSetting::from_attr(e.attr("crossorigin")).mode_and_credentials();
    let referrer_policy = e.attr("referrerpolicy").and_then(ReferrerPolicy::parse_token);
    let integrity = e.attr("integrity").unwrap_or_default().trim().to_owned();
    let asked = (destination, url.to_string());
    if h.preloads.asked.get(&link) == Some(&asked) { return; }
    h.preloads.asked.insert(link, asked);
    let (id, doc) = (FetchId(h.fresh_id()), h.page.doc);
    h.preloads.loading.insert(id, link);
    h.actions.push(HostAction::JsFetch(PendingFetchJob {
        exchange: super::Exchange { cancel: Default::default(), keepalive: false, upload: None, last_id: None },
        id, url, method: "GET".into(), headers: Vec::new(), body: Vec::new(), stream_body: false, credentials, mode,
        origin: h.document_origin(doc), redirect: RedirectMode::Follow, referrer: h.document_referrer_url(doc),
        referrer_policy: referrer_policy.unwrap_or_else(|| h.document_referrer_policy(doc)),
        embedder_policy: h.document_coep(doc), cache: CacheMode::Default, integrity, preload: Some(destination),
    }));
}

impl PageSession {
    pub(super) fn submit_preload(&mut self, mut job: PendingFetchJob, destination: RequestDestination, events: &mut Events) {
        // The document is on its way out.
        if self.pending.is_some() { return; }
        let doc = self.host.page.doc;
        self.host.settle_meta_policies(doc);
        self.host.upgrade_insecure(doc, &mut job.url);
        let mut check = Request::new(&job.url, policy_destination(destination));
        check.integrity = &job.integrity;
        if let Some(&link) = self.host.preloads.loading.get(&job.id) {
            check.nonce = self.host.element_nonce(link);
            check.parser_inserted = self.host.page.dom.element_data(link).is_some_and(|e| e.parser_inserted);
        }
        if !self.host.csp_allows_request(doc, &check, None) {
            self.preload_ended(job.id, false, events);
            return;
        }
        let redirects = self.host.csp(doc).map(|csp| crate::csp::RedirectCheck::new(csp, &check));
        let fetch_id = FetchId(self.handle());
        let meta = FetchMetadata { destination, referrer: job.referrer, referrer_policy: job.referrer_policy, user_activated: false,
            embedder_policy: job.embedder_policy, ..Default::default() };
        let request = FetchJob {
            fetch_id, nav_id: self.nav_id, kind: ResourceKind::JsFetch { fetch_id: job.id, stream_body: false, cache: job.cache },
            url: job.url, origin: Some(job.origin), allow_file: false, method: job.method, headers: job.headers, body: job.body,
            mode: job.mode, credentials: job.credentials, redirect: job.redirect,
        };
        match self.worker.submit_preload(request, meta, redirects, PreloadSource::Link(job.integrity)) {
            Ok(()) => self.a11y.on_net_start(fetch_id, "GET"),
            Err(_) => { self.preload_ended(job.id, false, events); }
        }
    }

    /// Tells the link of the preload `id` how it ended; false when `id` is none.
    pub(super) fn preload_ended(&mut self, id: FetchId, loaded: bool, events: &mut Events) -> bool {
        let Some(link) = self.host.preloads.loading.remove(&id) else { return false };
        self.fire(Some(link), if loaded { "load" } else { "error" }, "Event", false, false, Default::default(), events);
        true
    }
}
