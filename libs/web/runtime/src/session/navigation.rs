//! Page-initiated navigation, including requests that the browser opens in another tab.
use super::{about_blank, console, document_part, page_event, Events, Intent, PageSession, Restore};
use crate::fetch_worker::NavFetchJob;
use crate::history::HistoryEntry;
use crate::frames_nav::window_features::WindowFeatures;
use crate::js_host::{arg, host_parts, with_host, WebHost};
use crate::RuntimeEvent;
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue};
use makepad_web_dom::NodeId;
use makepad_web_net::{Origin, ReferrerPolicy, Url};
use makepad_web_types::{PageEvent, Point, TextMeasurer};

/// The document that requested a navigation, retained even if the destination
/// is a fresh tab or the opener has since navigated.
#[derive(Clone, Debug, PartialEq)]
pub struct NavigationInitiator {
    pub(crate) origin: Origin,
    pub(crate) document_url: String,
    pub(crate) referrer_policy: ReferrerPolicy,
    pub(crate) user_activated: bool,
    pub opener_group_id: Option<u64>,
    pub opener_tab_id: Option<u64>,
    /// The window the action is for, numbered as the requesting document numbers its proxies:
    /// 0 its opener, another one of its popups. `None` for a window without a proxy (`noopener`)
    /// and, with [`PopupAction::Close`], the requesting window itself.
    pub popup_proxy_id: Option<u64>,
    pub noopener: bool,
    pub target: String,
    pub popup_action: PopupAction,
    pub(crate) opener_strict: bool,
    pub(crate) opener_allow_popups: bool,
    /// A form's POST, carried to the window it targets.
    pub(crate) body: Option<PostBody>,
}

/// The entries of a form that posts into another window, encoded as its enctype says.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PostBody {
    pub(crate) content_type: String,
    pub(crate) bytes: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum PopupAction {
    Open,
    Close,
    Focus,
    Message { target_origin: String, data: Vec<u8> },
    Sever,
    /// `w.location = url`, `w.location.href = url`: a new entry in that window.
    Navigate,
    /// `w.location.replace(url)`: the new document replaces that window's entry.
    Replace,
}

pub(crate) struct PopupProxy {
    pub object: makepad_js::ObjId,
    pub closed: bool,
    url: Url,
    name: String,
}

fn request(h: &crate::js_host::WebHost, proxy: Option<u64>, target: String, action: PopupAction) -> NavigationInitiator {
    use makepad_web_net::CrossOriginOpenerPolicy as Coop;
    NavigationInitiator {
        origin: h.page.origin.clone(), document_url: h.page.url.to_string(),
        referrer_policy: h.page.referrer_policy, user_activated: false,
        opener_group_id: None, opener_tab_id: None, popup_proxy_id: proxy,
        target, popup_action: action, noopener: false,
        opener_strict: h.page.coop == Coop::SameOrigin,
        opener_allow_popups: h.page.coop == Coop::SameOriginAllowPopups,
        body: None,
    }
}

fn send(cx: &mut JsContext, t: JsValue, action: PopupAction) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let Some((&id, proxy)) = h.frames.popup_proxies.iter_mut().find(|(_, p)| Some(p.object) == t.as_obj()) else {
        return Err(vm.type_error("Illegal invocation"));
    };
    if proxy.closed { return Ok(JsValue::UNDEFINED); }
    if action == PopupAction::Close { proxy.closed = true; }
    let initiator = request(h, Some(id), String::new(), action);
    h.events_out.push(RuntimeEvent::OpenUrl { url: String::new(), new_tab: false, initiator });
    Ok(JsValue::UNDEFINED)
}

/// `window.close()` of the page's own window. Only the browser knows whether a page opened
/// the tab, which a script may then close; it ignores the request for any other tab.
pub(crate) fn close_own_window(h: &mut WebHost) {
    let initiator = request(h, None, String::new(), PopupAction::Close);
    h.events_out.push(RuntimeEvent::OpenUrl { url: String::new(), new_tab: false, initiator });
}

fn post(cx: &mut JsContext, t: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let second = arg(args, 1);
    let origin = if second.is_undefined() { "/".to_owned() } else { cx.to_string(second)?.to_string() };
    let target_origin = match origin.as_str() {
        "*" => origin,
        "/" => with_host(cx, |_, h| Ok(h.page.origin.to_string()))?,
        _ => match Url::parse(&origin) {
            Ok(url) => url.origin().to_string(),
            Err(_) => return with_host(cx, |vm, h| Err(h.dom_exception(vm, "SyntaxError", "Invalid targetOrigin"))),
        }
    };
    let payload = crate::structured_wire::serialize_with_transfer(cx, arg(args, 0), arg(args, 2), None)?;
    let data = payload.popup_bytes().map_err(|_| cx.vm.type_error("Invalid popup message"))?;
    send(cx, t, PopupAction::Message { target_origin, data })
}

/// The number of the proxy `t`.
fn proxy_id(vm: &mut Vm, h: &WebHost, t: JsValue) -> JsResult<u64> {
    h.frames.popup_proxies.iter().find(|(_, p)| Some(p.object) == t.as_obj()).map(|(&id, _)| id)
        .ok_or_else(|| vm.type_error("Illegal invocation"))
}

/// `w.location = url`, `w.location.href = url` and `w.location.replace(url)`: any origin may
/// send a window it holds elsewhere. The URL resolves against the entry document, which is
/// also the initiator; a `javascript:` URL never runs in another window.
fn navigate(cx: &mut JsContext, id: u64, value: JsValue, action: PopupAction) -> JsResult<JsValue> {
    let text = cx.to_string(value)?.to_string();
    let (vm, h) = host_parts(cx)?;
    let doc = crate::frame_proxy::context_doc(h, crate::frame_proxy::entry_context(vm, h)).unwrap_or(h.page.doc);
    let url = Url::parse_with_base(&text, &h.document_base(doc)).map_err(|_| h.dom_exception(vm, "SyntaxError", "Invalid URL"))?;
    if url.scheme() == "file" && !h.opens_local_files(doc) {
        return Err(h.dom_exception(vm, "SecurityError", "A web document cannot open a local file"));
    }
    let Some(proxy) = h.frames.popup_proxies.get_mut(&id).filter(|p| !p.closed && url.scheme() != "javascript") else {
        return Ok(JsValue::UNDEFINED);
    };
    proxy.url = url.clone();
    let name = proxy.name.clone();
    let mut initiator = request(h, Some(id), name, action);
    initiator.origin = h.document_origin(doc);
    initiator.document_url = h.document_url(doc).to_string();
    initiator.referrer_policy = h.document_referrer_policy(doc);
    initiator.user_activated = h.has_user_activation();
    h.events_out.push(RuntimeEvent::OpenUrl { url: url.to_string(), new_tab: false, initiator });
    Ok(JsValue::UNDEFINED)
}

const LOCATION: &str = "PopupLocation";

/// `w.location` of a window in another tab. Any origin may send it elsewhere; only its own
/// origin reads where it is (where this document last knew it to go).
fn location(vm: &mut Vm, id: u64) -> JsValue {
    use crate::js_host::{accessor, method};
    let class = vm.find_host_class(LOCATION).unwrap_or_else(|| vm.register_host_class(LOCATION));
    let obj = vm.alloc_host_object(None, class, id, Vec::new());
    let mark = vm.temp_roots.len();
    vm.temp_roots.push(JsValue::from_obj(obj));
    accessor(vm, obj, "href", Some(|cx, t, _| location_part(cx, t, "href")),
        Some(|cx, t, a| { let id = location_id(cx, t)?; navigate(cx, id, arg(a, 0), PopupAction::Navigate) }));
    macro_rules! parts { ($($key:literal),*) => { $(accessor(vm, obj, $key, Some(|cx, t, _| location_part(cx, t, $key)), None);)* }; }
    parts!("origin", "protocol", "host", "hostname", "port", "pathname", "search", "hash");
    method(vm, obj, "replace", 1, |cx, t, a| { let id = location_id(cx, t)?; navigate(cx, id, arg(a, 0), PopupAction::Replace) });
    method(vm, obj, "assign", 1, |cx, t, a| {
        location_part(cx, t, "href")?;
        let id = location_id(cx, t)?;
        navigate(cx, id, arg(a, 0), PopupAction::Navigate)
    });
    method(vm, obj, "toString", 0, |cx, t, _| location_part(cx, t, "href"));
    vm.temp_roots.truncate(mark);
    JsValue::from_obj(obj)
}

/// The proxy whose window the location `t` is.
fn location_id(cx: &mut JsContext, t: JsValue) -> JsResult<u64> {
    let vm = &mut *cx.vm;
    t.as_obj().and_then(|o| vm.host_data(o)).filter(|&(class, _)| vm.host_classes[class.0 as usize].name == LOCATION)
        .map(|(_, id)| id).ok_or_else(|| vm.type_error("Illegal invocation"))
}

/// A part of the address behind the location `t`, for a caller of the same origin.
fn location_part(cx: &mut JsContext, t: JsValue, part: &str) -> JsResult<JsValue> {
    let id = location_id(cx, t)?;
    with_host(cx, |vm, h| {
        let Some(p) = h.frames.popup_proxies.get(&id).filter(|p| p.url.origin().same_origin(&h.page.origin)) else {
            return Err(h.dom_exception(vm, "SecurityError", "Cross-origin location"));
        };
        let text = crate::web_apis::component(&p.url, part);
        Ok(vm.new_string(&text))
    })
}

fn proxy(vm: &mut Vm, h: &mut WebHost, id: u64, url: Url, name: String) -> JsValue {
    use crate::js_host::{method, accessor, field};
    if let Some(p) = h.frames.popup_proxies.get_mut(&id) {
        p.url = url;
        return JsValue::from_obj(p.object);
    }
    let obj = vm.alloc_ordinary(None);
    h.frames.popup_proxies.insert(id, PopupProxy { object: obj, closed: false, url, name });
    for key in ["window", "self", "top", "parent"] { field(vm, obj, key, JsValue::from_obj(obj)); }
    method(vm, obj, "postMessage", 1, post);
    method(vm, obj, "close", 0, |cx, t, _| send(cx, t, PopupAction::Close));
    method(vm, obj, "focus", 0, |cx, t, _| send(cx, t, PopupAction::Focus));
    accessor(vm, obj, "closed", Some(|cx, t, _| with_host(cx, |_, h| {
        Ok(JsValue::from_bool(!h.frames.popup_proxies.values().any(|p| t.as_obj() == Some(p.object) && !p.closed)))
    })), None);
    accessor(vm, obj, "document", Some(|cx, _, _| with_host(cx, |vm, h|
        Err(h.dom_exception(vm, "SecurityError", "Remote document access")))), None);
    accessor(vm, obj, "location", Some(|cx, t, _| with_host(cx, |vm, h| { let id = proxy_id(vm, h, t)?; Ok(location(vm, id)) })),
        Some(|cx, t, a| { let id = with_host(cx, |vm, h| proxy_id(vm, h, t))?; navigate(cx, id, arg(a, 0), PopupAction::Navigate) }));
    accessor(vm, obj, "opener", Some(|cx, t, _| with_host(cx, |vm, h| {
        let caller = crate::frame_proxy::caller_context(vm, h);
        let opens = h.frames.popup_proxies.iter().any(|(&id, p)| id != 0 && !p.closed && Some(p.object) == t.as_obj());
        Ok(if opens { crate::frame_proxy::window_ref_for(vm, h, caller, caller).map_or(JsValue::NULL, JsValue::from_obj) }
            else { JsValue::NULL })
    })), None);
    JsValue::from_obj(obj)
}

pub(crate) fn window_open(cx: &mut JsContext, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let mut string_arg = |index, default: &str| -> JsResult<String> {
        let value = arg(args, index);
        if value.is_undefined() { Ok(default.to_string()) } else { Ok(cx.to_string(value)?.to_string()) }
    };
    let url = string_arg(0, "")?;
    let target = string_arg(1, "_blank")?;
    let features = WindowFeatures::parse(&string_arg(2, "")?);
    let (vm, h) = host_parts(cx)?;
    let url = if url.is_empty() { about_blank() } else {
        Url::parse_with_base(&url, &h.page.base).map_err(|_| h.dom_exception(vm, "SyntaxError", "Invalid window URL"))?
    };
    open_window(vm, h, url, target, features, None)
}

/// Asks the browser for the window `target` names at `url`: a new tab for `_blank` or a name
/// no tab has, this one for `_self`, `_parent` and `_top`. A form's POST carries its `body`.
fn open_window(vm: &mut Vm, h: &mut WebHost, url: Url, target: String, features: WindowFeatures,
    body: Option<PostBody>) -> JsResult<JsValue> {
    if url.scheme() == "file" && !h.page.is_file {
        return Err(h.dom_exception(vm, "SecurityError", "A web document cannot open a local file"));
    }
    let caller = crate::frame_proxy::caller_context(vm, h);
    let doc = crate::frame_proxy::context_doc(h, caller).unwrap_or(h.page.doc);
    let new_tab = !matches!(target.to_ascii_lowercase().as_str(), "_self" | "_parent" | "_top");
    if new_tab && !h.sandbox_allows(doc, "allow-popups") { return Ok(JsValue::NULL); }
    let name = if target.eq_ignore_ascii_case("_blank") || features.noopener { String::new() } else { target.clone() };
    // Only a browser placement has a route for replies. A standalone
    // session can request an external tab but cannot expose a live proxy.
    let id = (new_tab && !features.noopener && h.config.frame_responses.is_some()).then(|| {
        h.frames.popup_proxies.iter().find_map(|(&id, p)| (id != 0 && !name.is_empty() && p.name == name && !p.closed)
            .then_some(id)).unwrap_or_else(|| h.worker.handle())
    });
    let mut initiator = request(h, id, name.clone(), PopupAction::Open);
    initiator.origin = h.document_origin(doc);
    initiator.document_url = h.document_url(doc).to_string();
    initiator.noopener = features.noopener;
    if features.noreferrer { initiator.referrer_policy = ReferrerPolicy::NoReferrer; }
    initiator.user_activated = h.consume_user_activation();
    initiator.body = body;
    h.events_out.push(RuntimeEvent::OpenUrl { url: url.to_string(), new_tab, initiator });
    if let Some(id) = id { return Ok(proxy(vm, h, id, url, name)); }
    if new_tab { return Ok(JsValue::NULL); }
    Ok(crate::frame_proxy::window_ref_for(vm, h, None, caller).map_or(JsValue::NULL, JsValue::from_obj))
}

impl PageSession {
    pub(crate) fn install_opener(&mut self) {
        use makepad_web_net::CrossOriginOpenerPolicy as Coop;
        let Some(from) = &self.opener else { return };
        let coop = if from.opener_strict { Coop::SameOrigin }
            else if from.opener_allow_popups { Coop::SameOriginAllowPopups } else { Coop::UnsafeNone };
        if !crate::BrowsingContextGroup::compatible((&from.origin, coop), (&self.host.page.origin, self.host.page.coop)) {
            self.opener = None;
            let initiator = request(&self.host, Some(0), String::new(), PopupAction::Sever);
            self.host.events_out.push(RuntimeEvent::OpenUrl { url: String::new(), new_tab: false, initiator });
            return;
        }
        self.host.frames.root_window_name = from.target.clone();
        let Some(js) = &mut self.js else { return };
        let Ok(url) = Url::parse(&from.document_url) else { return };
        let _ = js.with_context(Some(&mut self.host), |cx| with_host(cx, |vm, h| Ok(proxy(vm, h, 0, url, String::new()))));
    }

    pub(crate) fn popup_action(&mut self, id: u64, origin: String, action: PopupAction, events: &mut Events) {
        let Some(p) = self.host.frames.popup_proxies.get_mut(&id) else { return };
        if p.closed { return; }
        match action {
            PopupAction::Close | PopupAction::Sever => {
                p.closed = true;
                if id == 0 { self.opener = None; }
            }
            PopupAction::Message { target_origin, data } if target_origin == "*" || target_origin == self.host.page.origin.to_string() => {
                let Ok(payload) = crate::WirePayload::from_popup(&data) else { return };
                self.host.frames.popup_source = Some(p.object);
                self.deliver_post_message(None, payload, &origin, None, true, events);
                self.host.frames.popup_source = None;
            }
            _ => {}
        }
    }

    /// Follows a script's navigation request with the opener's fetch context: a form's POST
    /// with its body, and `location.replace` in place of the current entry.
    pub fn open_from(&mut self, url: &str, mut initiator: NavigationInitiator,
        measurer: &mut dyn TextMeasurer) -> Vec<RuntimeEvent> {
        let mut events = Vec::new();
        if let Ok(url) = Url::parse(url) {
            let body = initiator.body.take();
            if !initiator.noopener && initiator.popup_proxy_id.is_some() {
                self.opener = Some(initiator.clone());
            }
            let referrer = Url::parse(&initiator.document_url).ok();
            let mut job = NavFetchJob {
                allow_file: referrer.as_ref().is_some_and(|u| u.scheme() == "file"),
                origin: Some(initiator.origin), referrer, referrer_policy: initiator.referrer_policy,
                user_activated: initiator.user_activated, ..NavFetchJob::browser(url)
            };
            if let Some(PostBody { content_type, bytes }) = body {
                job.method = "POST".into();
                job.headers = vec![("Content-Type".into(), content_type.into())];
                job.body = bytes;
            }
            if initiator.popup_action != PopupAction::Replace {
                self.navigate_with(job, &mut events);
            } else if job.url.scheme() == "file" && !job.allow_file {
                console(&mut events, format!("a page may not open {}", job.url));
            } else {
                let restore = job.url.fragment().map(|f| Restore::Fragment(f.into()));
                self.fetch_document_with(job, Intent::ReplaceDocument, restore, &mut events);
            }
            self.settle(measurer, &mut events);
        }
        events
    }

    /// A form sent into another window: the browser opens the tab, or finds the one the target
    /// names, and loads the request there, a POST with its body. Without script the page goes.
    pub(crate) fn submit_to_window(&mut self, form: NodeId, target: Option<&str>, mut job: NavFetchJob, events: &mut Events) {
        if self.js.is_none() { return self.navigate_with(job, events); }
        let (target, features) = crate::frames_nav::element_window(&self.host, form, target);
        let body = (job.method == "POST").then(|| PostBody {
            content_type: job.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("content-type")).map(|(_, v)| v.to_string()).unwrap_or_default(),
            bytes: std::mem::take(&mut job.body),
        });
        let previous = self.switch_realm(self.node_frame(form));
        let opened = match &mut self.js {
            Some(js) => js.with_context(Some(&mut self.host), |cx| with_host(cx, |vm, h|
                open_window(vm, h, job.url, target, WindowFeatures::parse(features), body).map(drop))),
            None => Ok(()),
        };
        self.switch_realm(previous);
        if let Err(error) = opened { self.report_error(error); }
        events.append(&mut self.host.events_out);
        self.after_turn(events);
    }

    /// Goes to `url`. `by_user` is a navigation the host asked for; otherwise
    /// the page did (a link, script), with the page as initiator and referrer.
    pub(crate) fn navigate_location(&mut self, url: Url, replace: bool, user_activated: bool, events: &mut Events) {
        if replace && url.scheme() == "file" && !self.host.page.is_file { return console(events, format!("a page may not open {url}")); }
        let restore = url.fragment().map(|f| Restore::Fragment(f.into()));
        let mut job = self.host.page_nav(url);
        job.user_activated = user_activated;
        if replace { self.fetch_document_with(job, Intent::ReplaceDocument, restore, events); } else { self.navigate_with(job, events); }
    }

    pub(crate) fn navigate(&mut self, url: Url, by_user: bool, events: &mut Events) {
        let job = if by_user { NavFetchJob::browser(url) } else { self.host.page_nav(url) };
        self.navigate_with(job, events)
    }

    /// A navigation the page started (`origin` set) reaches local files only
    /// from a local file. A GET to another place in this document scrolls.
    pub(crate) fn navigate_with(&mut self, job: NavFetchJob, events: &mut Events) {
        let url = &job.url;
        if job.origin.is_some() && url.scheme() == "file" && !job.allow_file {
            return console(events, format!("a page may not open {url}"));
        }
        let target = url.to_string();
        if let Some(fragment) = url.fragment().filter(|_| job.method == "GET") {
            let same = self.pending.is_none()
                && self.history.current().is_some_and(|e| e.document == self.document)
                && document_part(&target) == document_part(&self.url);
            if same {
                let fragment = fragment.to_string();
                self.save_scroll();
                if target != self.url {
                    self.history.push(HistoryEntry {
                        state_json: None,
                        url: target.clone(),
                        html: self.history.current().and_then(|e| e.html.clone()),
                        scroll: Point::ZERO,
                        document: self.document,
                    });
                    self.history_changed(events);
                }
                let old_url = std::mem::replace(&mut self.url,target.clone());
                self.host.set_document_url(job.url);
                page_event(events, PageEvent::UrlChanged(target));
                self.restore = Some(Restore::Fragment(fragment));
                self.host.dirty.paint = true;
                self.fire_popstate(None, events);
                if old_url != self.url {self.hash_event(&old_url,&self.url.clone(),events);}
                return;
            }
        }
        let restore = url.fragment().map(|f| Restore::Fragment(f.to_string()));
        self.fetch_document_with(job, Intent::Push, restore, events);
    }

    /// `location.replace` (`ReplaceDocument`) is the page's; the rest (reload,
    /// history, the host) are the browser's own loads.
    pub(crate) fn fetch_document(&mut self, url: Url, intent: Intent, restore: Option<Restore>, events: &mut Events) {
        let job = if intent != Intent::ReplaceDocument { NavFetchJob::browser(url) } else {
            if url.scheme() == "file" && !self.host.page.is_file { return console(events, format!("a page may not open {url}")); }
            self.host.page_nav(url)
        };
        self.fetch_document_with(job, intent, restore, events)
    }
}

impl PageSession {
    pub(crate) fn start_placement(&mut self, load: crate::site_wire::SiteLoad,
        measurer: &mut dyn TextMeasurer) -> Events {
        use crate::site_wire::SiteLoad;
        use makepad_web_types::PageCommand;
        let mut events = Vec::new();
        match load {
            SiteLoad::Navigate { url, initiator: Some(from) } => return self.open_from(&url, from, measurer),
            SiteLoad::Navigate { url, .. } => return self.handle_command(PageCommand::Navigate { url }, measurer),
            SiteLoad::Html { base_url, html } => return self.handle_command(PageCommand::LoadHtml { base_url, html }, measurer),
            SiteLoad::Replace(url) => return self.replace(&url, measurer),
            SiteLoad::Traverse(index) => {
                if let Some(entry) = self.history.get(index) {
                    self.revisit(index, Intent::Traverse(index), entry.scroll, &mut events);
                }
            }
            SiteLoad::Transfer(transfer) => {
                self.leave(&mut events);
                // The load began in the session that asked, not with its arrival here.
                if let Some(started) = transfer.started { self.load_started = started; }
                self.commit_response(std::sync::Arc::unwrap_or_clone(transfer), &mut events);
            }
        }
        self.settle(measurer, &mut events);
        events
    }
}
