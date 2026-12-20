//! Page-initiated navigation, including requests that the browser opens in another tab.
use super::{about_blank, console, document_part, page_event, Events, Intent, PageSession, Restore};
use crate::fetch_worker::NavFetchJob;
use crate::history::HistoryEntry;
use crate::js_host::{arg, host_parts, with_host};
use crate::RuntimeEvent;
use makepad_js::error::JsResult;
use makepad_js::{JsContext, JsValue};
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
    pub popup_proxy_id: Option<u64>,
    pub noopener: bool,
    pub target: String,
    pub popup_action: PopupAction,
    pub(crate) opener_strict: bool,
    pub(crate) opener_allow_popups: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum PopupAction {
    Open,
    Close,
    Focus,
    Message { target_origin: String, data: Vec<u8> },
    Sever,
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

fn proxy(vm: &mut makepad_js::vm::Vm, h: &mut crate::js_host::WebHost, id: u64, url: Url, name: String) -> JsValue {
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
    accessor(vm, obj, "location", Some(|cx, t, _| with_host(cx, |vm, h| {
        let Some(p) = h.frames.popup_proxies.values().find(|p| t.as_obj() == Some(p.object)
            && p.url.origin().same_origin(&h.page.origin)) else {
            return Err(h.dom_exception(vm, "SecurityError", "Cross-origin location"));
        };
        let location = vm.alloc_ordinary(None);
        let value = vm.new_string(&p.url.to_string());
        field(vm, location, "href", value);
        Ok(JsValue::from_obj(location))
    })), None);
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
    let features = crate::frames_nav::window_features::WindowFeatures::parse(&string_arg(2, "")?);
    let (vm, h) = host_parts(cx)?;
    let url = if url.is_empty() { about_blank() } else {
        Url::parse_with_base(&url, &h.page.base).map_err(|_| h.dom_exception(vm, "SyntaxError", "Invalid window URL"))?
    };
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

    /// Follows a script's navigation request with the opener's fetch context.
    pub fn open_from(&mut self, url: &str, initiator: NavigationInitiator,
        measurer: &mut dyn TextMeasurer) -> Vec<RuntimeEvent> {
        let mut events = Vec::new();
        if let Ok(url) = Url::parse(url) {
            if !initiator.noopener && initiator.popup_proxy_id.is_some() {
                self.opener = Some(initiator.clone());
            }
            let referrer = Url::parse(&initiator.document_url).ok();
            let job = NavFetchJob {
                allow_file: referrer.as_ref().is_some_and(|u| u.scheme() == "file"),
                origin: Some(initiator.origin), referrer, referrer_policy: initiator.referrer_policy,
                user_activated: initiator.user_activated, ..NavFetchJob::browser(url)
            };
            self.navigate_with(job, &mut events);
            self.settle(measurer, &mut events);
        }
        events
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
                self.commit_response(std::sync::Arc::unwrap_or_clone(transfer), &mut events);
            }
        }
        self.settle(measurer, &mut events);
        events
    }
}
