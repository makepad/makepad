//! What the policies of a page's documents refuse, and who hears of it: the
//! `securitypolicyviolation` event and the reports of `report-uri` and `report-to`.
//!
//! A check asks the policies of one document and puts each refusal in a queue; the events and
//! reports leave when the turn is over (CSP3 §5.5, "queue a task").

use super::{Compile, Csp, Inline, Policy, Request};
use crate::events_extra::{EventInit, FireTarget};
use crate::fetch_worker::BeaconJob;
use crate::html_controls::{get_string, set_string};
use crate::js_host::{accessor, arg, host_parts, with_host, HostClass, WebHost};
use crate::modules_js::js_str_lit;
use crate::session::{Events, PageSession};
use makepad_js::vm::Vm;
use makepad_js::object::SlotValue;
use makepad_js::{Atom, JsValue, ObjId, PropFlags};
use makepad_web_css::FastSet;
use makepad_web_dom::NodeId;
use makepad_web_net::{RequestMode, Url};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// UTF-16 code units of a refused script or style that a report quotes.
const SAMPLE_UNITS: usize = 40;

/// One refusal (§2.4).
struct Violation {
    doc: NodeId,
    /// The element that held what was refused.
    element: Option<NodeId>,
    policy: Arc<Policy>,
    directive: &'static str,
    /// `blockedURI`.
    resource: String,
    sample: String,
    /// Location of the script that ran.
    position: Option<(String, u32, u32)>,
}

/// The refusals of this page's documents that nobody has heard of yet, and the policies they took
/// from markup.
#[derive(Default)]
pub(crate) struct Reporting {
    queue: RefCell<Vec<Violation>>,
    /// The `<meta>` elements of frames whose policies are in force; the page keeps its own.
    metas: HashSet<NodeId>,
    /// The `<style>` elements and `<base>` addresses already judged, with what was judged: every
    /// pass over the document comes to them again.
    judged: RefCell<HashMap<NodeId, (String, bool)>>,
    /// The nonces script gave to elements, each with the attribute it stands in for: an attribute
    /// set later counts again.
    nonces: HashMap<NodeId, (Option<String>, String)>,
    /// The private slots of [`EVENT_ATTRIBUTES`].
    event_slots: Vec<Atom>,
    /// What the checked sinks made of the text of script elements that did not run yet.
    pub(crate) script_texts: HashMap<NodeId, String>,
    /// `<meta>` elements whose attributes script set, until they are in a document.
    written_metas: Vec<NodeId>,
}

impl Reporting {
    pub(crate) fn prune(&mut self, freed: &FastSet<NodeId>) {
        self.metas.retain(|n| !freed.contains(n));
        self.judged.get_mut().retain(|n, _| !freed.contains(n));
        self.nonces.retain(|n, _| !freed.contains(n));
        self.script_texts.retain(|n, _| !freed.contains(n));
        self.written_metas.retain(|n| !freed.contains(n));
    }

    /// Script set attribute `key` of `<meta>` element `n`, which may become a policy.
    pub(crate) fn meta_written(&mut self, n: NodeId, key: &str) {
        if matches!(key, "http-equiv" | "content") && !self.written_metas.contains(&n) { self.written_metas.push(n); }
    }
}

/// The attributes of a `SecurityPolicyViolationEvent`, which live in private slots of the event.
pub(crate) const EVENT_ATTRIBUTES: [&str; 12] = ["documentURI", "referrer", "blockedURI", "violatedDirective", "effectiveDirective", "originalPolicy",
    "sourceFile", "sample", "disposition", "statusCode", "lineNumber", "columnNumber"];

/// Gives `event` the value of one of [`EVENT_ATTRIBUTES`].
pub(crate) fn set_event_attribute(vm: &mut Vm, h: &WebHost, event: ObjId, name: &str, value: JsValue) {
    let slot = EVENT_ATTRIBUTES.iter().position(|&n| n == name).expect("an attribute of a violation event");
    vm.define_value(event, h.frames.reporting.event_slots[slot], value, PropFlags::HIDDEN);
}

/// `nonce` of every element, `integrity` of those that load with one, and the attributes of
/// violation events.
pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    let slots: Vec<_> = EVENT_ATTRIBUTES.iter().map(|&name| vm.atoms.new_private(name.into())).collect();
    h.frames.reporting.event_slots = slots;
    let event = h.bootstrap_root_proto("SecurityPolicyViolationEvent");
    macro_rules! attributes { ($($slot:literal)*) => { $(
        accessor(vm, event, EVENT_ATTRIBUTES[$slot], Some(|cx, t, _| with_host(cx, |vm, h| {
            h.receiver_id(vm, t, HostClass::Event)?;
            match vm.get_own(t.as_obj().unwrap(), h.frames.reporting.event_slots[$slot]) {
                Some((SlotValue::Data(value), _)) => Ok(value),
                _ => Err(vm.type_error("Illegal invocation")),
            }
        })), None);
    )* }; }
    attributes!(0 1 2 3 4 5 6 7 8 9 10 11);
    for name in ["HTMLElement", "SVGElement", "MathMLElement"] {
        accessor(vm, h.bootstrap_root_proto(name), "nonce", Some(|cx, t, _| with_host(cx, |vm, h| {
            let n = h.node(vm, t, HostClass::Node)?;
            Ok(vm.new_string(h.nonce_slot(n)))
        })), Some(|cx, t, a| {
            let nonce = cx.to_string(arg(a, 0))?.to_string();
            let (vm, h) = host_parts(cx)?;
            let n = h.node(vm, t, HostClass::Node)?;
            let attribute = h.page.dom.get_attr(n, "nonce").map(str::to_owned);
            h.attrs.element_nonces.remove(&n);
            h.frames.reporting.nonces.insert(n, (attribute, nonce));
            Ok(JsValue::UNDEFINED)
        }));
    }
    for name in ["HTMLScriptElement", "HTMLLinkElement"] {
        accessor(vm, h.bootstrap_root_proto(name), "integrity", Some(|cx, t, _| get_string(cx, t, "integrity")),
            Some(|cx, t, a| set_string(cx, t, "integrity", arg(a, 0))));
    }
}

/// A URL as reports give it (§5.4): of one that is not HTTP the scheme, and never a fragment or
/// credentials.
fn report_url(url: &Url) -> String {
    let scheme = match url.scheme() {
        "http" | "https" => return url.without_credentials_and_fragment(),
        // A WebSocket uses the same default port as its HTTP counterpart.
        "ws" => "http",
        "wss" => "https",
        scheme => return scheme.to_owned(),
    };
    let mut report = url.without_credentials_and_fragment();
    report.replace_range(..url.scheme().len(), scheme);
    report
}

#[test]
fn violation_urls_keep_http_paths_queries_and_nondefault_ports() {
    for (url, expected) in [
        ("ws://example.test:80/a?x#f", "http://example.test/a?x"),
        ("wss://example.test:443/a?#", "https://example.test/a?"),
        ("wss://example.test:80/a#b", "https://example.test:80/a"),
        ("https://u@example.test:81/?@#f", "https://example.test:81/?@"),
        ("data:,content#f", "data"),
    ] {
        assert_eq!(report_url(&Url::parse(url).unwrap()), expected);
    }
}

/// The source location of the running script.
fn script_position(vm: &Vm) -> Option<(String, u32, u32)> {
    let location = vm.script_location()?;
    let (file, line) = location.rsplit_once(':')?;
    let mut url = Url::parse(file).ok()?;
    if matches!(url.scheme(), "http" | "https") { url.set_search(""); }
    Some((report_url(&url), line.parse().ok()?, vm.call_column().unwrap_or(1)))
}

fn sample_of(text: &str) -> String {
    // Include a trailing low surrogate when the cut falls inside a pair.
    let mut units = 0;
    for (i, c) in text.char_indices() {
        if units >= SAMPLE_UNITS { return text[..i].to_owned(); }
        units += c.len_utf16();
    }
    text.to_owned()
}

/// What a refused load asks for instead: it fails as a request does, in a turn of its own, since
/// the handler that hears of it may ask again.
pub(crate) fn refused_url() -> Url {
    Url::parse("about:refused").expect("an address")
}

impl WebHost {
    /// The policies of `doc`, when it has any.
    pub(crate) fn csp(&self, doc: NodeId) -> Option<&Arc<Csp>> {
        self.documents.policies.get(&doc).map(|p| &p.csp).filter(|csp| !csp.policies().is_empty())
    }

    /// Puts the `<meta>` policies in force that the head of `doc` got since this was last asked.
    pub(crate) fn settle_meta_policies(&mut self, doc: NodeId) {
        let dom = &self.page.dom;
        let known = if doc == self.page.doc { &mut self.page.csp_metas } else { &mut self.frames.reporting.metas };
        let Some(head) = dom.document_element(doc).and_then(|html| dom.children(html).find(|&n| dom.element_data(n).is_some_and(|e| e.is_html("head")))) else { return };
        let added: Vec<(NodeId, String)> = dom.children(head).filter_map(|n| {
            let e = dom.element_data(n).filter(|e| e.is_html("meta"))?;
            e.attr("http-equiv").filter(|v| v.trim().eq_ignore_ascii_case("content-security-policy"))?;
            (!known.contains(&n)).then_some((n, e.attr("content")?.to_owned()))
        }).collect();
        let Some(policy) = self.documents.policies.get_mut(&doc) else { return };
        for (node, text) in added {
            policy.add_meta(&text);
            known.insert(node);
        }
    }

    /// Puts the policies of `<meta>` elements that script made in force, for the checks that come
    /// before the document is looked at again.
    pub(crate) fn settle_written_metas(&mut self) {
        if self.frames.reporting.written_metas.is_empty() { return; }
        let (made, loose) = std::mem::take(&mut self.frames.reporting.written_metas).into_iter().partition::<Vec<_>, _>(|&n| self.is_in_active_doc(n));
        self.frames.reporting.written_metas = loose;
        for n in made { self.settle_meta_policies(self.owner_document(n)); }
    }

    fn note_violation(&self, vm: Option<&Vm>, doc: NodeId, element: Option<NodeId>, policy: &Arc<Policy>,
        directive: &'static str, resource: &str, sample: &str) {
        self.frames.reporting.queue.borrow_mut().push(Violation { doc, element, policy: policy.clone(), directive,
            resource: resource.to_owned(), sample: sample_of(sample), position: vm.and_then(script_position) });
    }

    /// Whether the policies of `doc` let it send `request`, or use what came back for it.
    pub(crate) fn csp_allows_request(&self, doc: NodeId, request: &Request, vm: Option<&Vm>) -> bool {
        let Some(csp) = self.csp(doc) else { return true };
        csp.check_request(request, |policy| self.note_request_violation(vm, doc, request, policy))
    }

    pub(crate) fn note_request_violation(&self, vm: Option<&Vm>, doc: NodeId, request: &Request, policy: &Arc<Policy>) {
        let mixed = policy.blocks_mixed(request.redirected_to.unwrap_or(request.url));
        let directive = if mixed { "block-all-mixed-content" } else { request.destination.directive() };
        self.note_violation(vm, doc, None, policy, directive, &report_url(request.url), "");
    }

    /// Whether `url` is one the directive `name` (`base-uri` or `form-action`) of every policy of `doc` lists.
    pub(crate) fn csp_allows_url(&self, doc: NodeId, name: &'static str, url: &Url) -> bool {
        let Some(csp) = self.csp(doc) else { return true };
        csp.check(|p| p.allows_url(name, url), |policy| self.note_violation(None, doc, None, policy, name, &report_url(url), ""))
    }

    /// What `judge` says of `what` in element `n`, asked once for each text the element has.
    fn judged_once(&self, n: NodeId, what: &str, judge: impl FnOnce() -> bool) -> bool {
        if let Some((_, verdict)) = self.frames.reporting.judged.borrow().get(&n).filter(|(text, _)| text == what) { return *verdict; }
        let verdict = judge();
        self.frames.reporting.judged.borrow_mut().insert(n, (what.to_owned(), verdict));
        verdict
    }

    /// Whether the policies of `doc` allow the `<style>` element `n` with the text it has.
    pub(crate) fn csp_allows_style(&self, doc: NodeId, n: NodeId) -> bool {
        if self.csp(doc).is_none() { return true; }
        let css = self.page.dom.text_content(n);
        self.judged_once(n, &css, || self.check_inline(None, doc, Some(n), Inline::Style, &css))
    }

    /// Notes that the text of `<style>` element `n`, judged before, changed with the rules of its
    /// sheet: the verdict stands.
    pub(crate) fn csp_style_edited(&self, n: NodeId) {
        if let Some((text, _)) = self.frames.reporting.judged.borrow_mut().get_mut(&n) { *text = self.page.dom.text_content(n); }
    }

    /// Whether the policies of `doc` let its `<base>` element `n` set `url` as the base.
    pub(crate) fn csp_allows_base(&self, doc: NodeId, n: NodeId, url: &Url) -> bool {
        self.csp(doc).is_none() || self.judged_once(n, &url.to_string(), || self.csp_allows_url(doc, "base-uri", url))
    }

    /// Whether the policies of `doc` allow `source` inline, which `element` holds.
    pub(crate) fn csp_allows_inline(&mut self, vm: Option<&Vm>, doc: NodeId, element: Option<NodeId>, kind: Inline, source: &str) -> bool {
        self.settle_meta_policies(doc);
        self.check_inline(vm, doc, element, kind, source)
    }

    fn check_inline(&self, vm: Option<&Vm>, doc: NodeId, element: Option<NodeId>, kind: Inline, source: &str) -> bool {
        let Some(csp) = self.csp(doc) else { return true };
        let nonce = element.map_or("", |n| self.element_nonce(n));
        let inserted = element.and_then(|n| self.page.dom.element_data(n)).is_some_and(|e| !e.parser_inserted);
        csp.check_inline(kind, nonce, inserted, source, |policy| {
            let sample = if policy.samples(kind.directive()) { source } else { "" };
            self.note_violation(vm, doc, element, policy, kind.directive(), "inline", sample);
        })
    }

    /// Whether the policies of `doc` let script compile `source`.
    pub(crate) fn csp_allows_compile(&self, vm: &Vm, doc: NodeId, compile: Compile, source: &str) -> bool {
        let Some(csp) = self.csp(doc) else { return true };
        let resource = if compile == Compile::Wasm { "wasm-eval" } else { "eval" };
        csp.check_compile(compile, source, |policy| {
            let sample = if policy.samples("script-src") { source } else { "" };
            self.note_violation(Some(vm), doc, None, policy, "script-src", resource, sample);
        })
    }

    /// Whether the policies of `doc` let it make the Trusted Types policy `name`, of which it
    /// already has one when `exists` (Trusted Types §4.4.3).
    pub(crate) fn csp_allows_trusted_policy(&self, vm: &Vm, doc: NodeId, name: &str, exists: bool) -> bool {
        let Some(csp) = self.csp(doc) else { return true };
        // Trusted Types processes enforced policies before report-only policies.
        csp.check_in_order([false, true], |p| p.allows_trusted_policy(name, exists),
            |policy| self.note_violation(Some(vm), doc, None, policy, "trusted-types", "trusted-types-policy", name))
    }

    /// Reports a string that reached `sink` untrusted; true when no enforced policy minds
    /// (Trusted Types §4.4.2).
    pub(crate) fn csp_allows_untrusted(&self, vm: Option<&Vm>, doc: NodeId, sink: &str, source: &str) -> bool {
        let Some(csp) = self.csp(doc) else { return true };
        // The Function sink reports the parameter list and body without the
        // generated function name, including for async and generator functions.
        let source = if sink == "Function" { source.find('(').map_or(source, |i| &source[i..]) } else { source };
        let sample = format!("{sink}|{}", sample_of(source));
        csp.check_in_order([false, true], |p| !p.requires_trusted_types(), |policy| {
            self.note_violation(vm, doc, None, policy, "require-trusted-types-for", "trusted-types-sink", "");
            self.frames.reporting.queue.borrow_mut().last_mut().unwrap().sample.clone_from(&sample);
        })
    }

    /// The nonce of `n`: what script gave it, or its attribute, which is emptied when the element
    /// enters a document.
    fn nonce_slot(&self, n: NodeId) -> &str {
        let attribute = self.page.dom.get_attr(n, "nonce");
        if let Some(hidden) = self.attrs.element_nonces.get(&n).filter(|_| attribute == Some("")) { return hidden; }
        match self.frames.reporting.nonces.get(&n) {
            Some((instead, nonce)) if instead.as_deref() == attribute => nonce,
            _ => attribute.unwrap_or_default(),
        }
    }

    /// Whether the `nonce` attributes of the document of `n` are emptied: a header brought a policy.
    pub(crate) fn csp_hides_nonces(&self, n: NodeId) -> bool { self.csp(self.owner_document(n)).is_some_and(|csp| csp.from_header()) }

    /// The nonce `n` may use: its own, unless markup that swallowed a tag gave it attributes
    /// that were never meant for it (§6.7.3.1).
    pub(crate) fn element_nonce(&self, n: NodeId) -> &str {
        let Some(e) = self.page.dom.element_data(n) else { return "" };
        super::eligible_nonce(&e.tag, self.nonce_slot(n), e.attrs.iter().map(|a| (a.name.as_str(), a.value.as_str())))
    }

    /// The bodies of `violation`, as `report-uri` and as the Reporting API send them.
    fn violation_reports(&self, v: &Violation) -> (String, String) {
        let url = report_url(&self.document_url(v.doc));
        let referrer = self.violation_referrer(v.doc);
        let disposition = if v.policy.report_only { "report" } else { "enforce" };
        let status = self.violation_status(v.doc);
        let text = |fields: &[(&str, &str)]| fields.iter().map(|(k, s)| format!("\"{k}\":{}", js_str_lit(s))).collect::<Vec<_>>().join(",");
        let mut csp = text(&[("document-uri", &url), ("referrer", &referrer), ("violated-directive", v.directive),
            ("effective-directive", v.directive), ("original-policy", &v.policy.text), ("disposition", disposition),
            ("blocked-uri", &v.resource), ("script-sample", &v.sample)]);
        let mut body = text(&[("documentURL", &url), ("referrer", &referrer), ("blockedURL", &v.resource),
            ("effectiveDirective", v.directive), ("originalPolicy", &v.policy.text), ("sample", &v.sample), ("disposition", disposition)]);
        csp += &format!(",\"status-code\":{status}");
        body += &format!(",\"statusCode\":{status}");
        if let Some((file, line, column)) = &v.position {
            let file = js_str_lit(file);
            csp += &format!(",\"source-file\":{file},\"line-number\":{line},\"column-number\":{column}");
            body += &format!(",\"sourceFile\":{file},\"lineNumber\":{line},\"columnNumber\":{column}");
        }
        let agent = js_str_lit(self.config.effective_user_agent());
        (format!("{{\"csp-report\":{{{csp}}}}}"),
            format!("[{{\"age\":0,\"body\":{{{body}}},\"type\":\"csp-violation\",\"url\":{},\"user_agent\":{agent}}}]", js_str_lit(&url)))
    }

    fn violation_referrer(&self, doc: NodeId) -> String {
        let referrer = match self.frames.frame_of_doc(doc) {
            Some(iframe) => self.frames.by_iframe.get(&iframe).and_then(|f| f.referrer.as_deref()),
            None => self.page.referrer.as_deref(),
        };
        referrer.and_then(|r| Url::parse(r).ok()).map_or_else(String::new, |url| report_url(&url))
    }

    /// The status of the response `doc` came with: a document over HTTP has one.
    fn violation_status(&self, doc: NodeId) -> u16 {
        if matches!(self.document_url(doc).scheme(), "http" | "https") { 200 } else { 0 }
    }

    /// Sends the reports `violation`'s policy asks for (§5.5 steps 3 and 4).
    fn send_violation(&self, v: &Violation) {
        let to = v.policy.directive("report-to");
        let uris = v.policy.directive("report-uri").filter(|_| to.is_none()).unwrap_or_default();
        let endpoint = to.and_then(<[String]>::first).and_then(|name| self.documents.policies.get(&v.doc)?.csp.endpoint(name));
        if uris.is_empty() && endpoint.is_none() { return; }
        let (report, api_report) = self.violation_reports(v);
        let base = self.document_url(v.doc);
        let uris = uris.iter().filter_map(|uri| Url::parse_with_base(uri, &base).ok()).map(|url| (url, "application/csp-report", &report));
        for (url, mime, body) in uris.chain(endpoint.map(|url| (url.clone(), "application/reports+json", &api_report))) {
            if !matches!(url.scheme(), "http" | "https") { continue; }
            self.worker.submit_beacon(BeaconJob { url, origin: self.document_origin(v.doc), referrer: Some(base.clone()),
                referrer_policy: self.document_referrer_policy(v.doc), headers: vec![("Content-Type".into(), mime.into())],
                body: body.clone().into_bytes(), mode: RequestMode::NoCors });
        }
    }
}

impl PageSession {
    /// Tells the documents, and whom their policies name, what was refused since the last turn.
    pub(crate) fn report_violations(&mut self, events: &mut Events) {
        let page = self.document;
        for v in self.host.frames.reporting.queue.take() {
            self.host.send_violation(&v);
            if self.document != page || !self.host.is_active_doc(v.doc) { continue; }
            let dom = &self.host.page.dom;
            let target = if self.config.worker_scope.is_some() {
                FireTarget::Window
            } else {
                FireTarget::Node(v.element.filter(|&n| dom.node(n).is_some() && dom.composed_root(n) == v.doc).unwrap_or(v.doc))
            };
            let url = report_url(&self.host.document_url(v.doc));
            let referrer = self.host.violation_referrer(v.doc);
            let (file, line, column) = v.position.as_ref().map_or(("", 0, 0), |(file, line, column)| (file, *line, *column));
            let strings = [("documentURI", &*url), ("referrer", &*referrer), ("blockedURI", &*v.resource),
                ("violatedDirective", v.directive), ("effectiveDirective", v.directive), ("originalPolicy", &*v.policy.text),
                ("sourceFile", file), ("sample", &*v.sample), ("disposition", if v.policy.report_only { "report" } else { "enforce" })];
            let numbers = [("statusCode", f64::from(self.host.violation_status(v.doc))), ("lineNumber", f64::from(line)), ("columnNumber", f64::from(column))];
            let init = EventInit { strings: &strings, numbers: &numbers, composed: true, ..Default::default() };
            self.fire_at(target, "securitypolicyviolation", "SecurityPolicyViolationEvent", true, false, init, events);
        }
    }
}
