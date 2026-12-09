//! Page-initiated navigation, including requests that the browser opens in another tab.
use super::{about_blank, console, document_part, page_event, Events, Intent, PageSession, Restore};
use crate::fetch_worker::NavFetchJob;
use crate::history::HistoryEntry;
use crate::js_host::{arg, with_host};
use crate::RuntimeEvent;
use makepad_js::error::JsResult;
use makepad_js::{JsContext, JsValue};
use makepad_web_net::{Origin, ReferrerPolicy, Url};
use makepad_web_types::{PageEvent, Point, TextMeasurer};

/// The document that requested a navigation, retained even if the destination
/// is a fresh tab or the opener has since navigated.
#[derive(Clone, Debug, PartialEq)]
pub struct NavigationInitiator {
    origin: Origin,
    document_url: String,
    referrer_policy: ReferrerPolicy,
    user_activated: bool,
}

fn noreferrer(mut features: &str) -> bool {
    let separator = |c: char| c.is_ascii_whitespace() || c == ',' || c == '=';
    let mut enabled = false;
    loop {
        features = features.trim_start_matches(separator);
        if features.is_empty() { return enabled; }
        let (key, rest) = features.split_at(features.find(separator).unwrap_or(features.len()));
        features = rest.trim_start_matches(|c: char| c.is_ascii_whitespace());
        let value = if let Some(after) = features.strip_prefix('=') {
            let after = after.trim_start_matches(|c: char| c.is_ascii_whitespace() || c == '=');
            let (value, rest) = after.split_at(after.find(separator).unwrap_or(after.len()));
            features = rest;
            value
        } else { "" };
        if key.eq_ignore_ascii_case("noreferrer") {
            enabled = value.is_empty() || value.eq_ignore_ascii_case("yes") || value.eq_ignore_ascii_case("true")
                || value.parse::<i32>().is_ok_and(|n| n != 0);
        }
    }
}

pub(crate) fn window_open(cx: &mut JsContext, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let mut string_arg = |index, default: &str| -> JsResult<String> {
        let value = arg(args, index);
        if value.is_undefined() { Ok(default.to_string()) } else { Ok(cx.to_string(value)?.to_string()) }
    };
    let url = string_arg(0, "")?;
    let target = string_arg(1, "_blank")?.to_ascii_lowercase();
    let no_referrer = noreferrer(&string_arg(2, "")?);
    with_host(cx, |vm, h| {
        let url = if url.is_empty() { about_blank() } else {
            Url::parse_with_base(&url, &h.page.base).map_err(|_| h.dom_exception(vm, "SyntaxError", "Invalid window URL"))?
        };
        if url.scheme() == "file" && !h.page.is_file {
            return Err(h.dom_exception(vm, "SecurityError", "A web document cannot open a local file"));
        }
        let new_tab = !matches!(target.as_str(), "" | "_self" | "_parent" | "_top");
        let user_activated = h.consume_user_activation();
        h.events_out.push(RuntimeEvent::OpenUrl {
            url: url.to_string(), new_tab, initiator: NavigationInitiator {
                origin: h.page.origin.clone(), document_url: h.page.url.to_string(),
                referrer_policy: if no_referrer { ReferrerPolicy::NoReferrer } else { h.page.referrer_policy },
                user_activated,
            },
        });
        Ok(if new_tab { JsValue::NULL } else { JsValue::from_obj(vm.global) })
    })
}

impl PageSession {
    /// Follows a script's navigation request with the opener's fetch context.
    pub fn open_from(&mut self, url: &str, initiator: NavigationInitiator,
        measurer: &mut dyn TextMeasurer) -> Vec<RuntimeEvent> {
        let mut events = Vec::new();
        if let Ok(url) = Url::parse(url) {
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
