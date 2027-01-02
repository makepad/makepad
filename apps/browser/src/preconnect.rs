//! Connections opened ahead of the navigation the user is about to make: to the link the pointer
//! rests on, the one pressed, and what the address bar is about to load. Asking never waits: a
//! few long-lived threads dial under a per-origin cooldown and a sliding budget, and an ask that
//! falls out of the short queue is dropped. A connection carries no request, so nothing of a
//! path or query leaves before the navigation itself.
#![forbid(unsafe_code)]

use super::NativeBackend;
use crate::history_store::{private_text, OmniboxSuggestion, SuggestionKind};
use makepad_web_net::origin::SchemefulSite;
use makepad_web_net::{AddressSpace, AddressSpaces, CancelToken, H2Profile, HstsStore, NetworkContext, Origin, Url};
use makepad_widgets::Cx;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

/// How long the pointer rests on a link, or on a row of the address bar, before it is dialed.
pub(crate) const POINTED: Duration = Duration::from_millis(65);
/// How long typing in the address bar pauses before what it names is dialed.
pub(crate) const TYPED: Duration = Duration::from_millis(150);
/// Asks waiting at once; the oldest makes room, for the user's attention has moved on.
const QUEUE: usize = 16;
const MAX_INFLIGHT_PRECONNECTS: usize = 4;
/// An origin dialed is not dialed again for this long, whatever asks for it.
const COOLDOWN: Duration = Duration::from_secs(30);
/// At most this many dials start in any window of this length.
const WINDOW: (usize, Duration) = (8, Duration::from_secs(10));
/// What a dial may take, its TLS handshake included.
const TIMEOUT: Duration = Duration::from_secs(4);
/// Typed text names a search, rather than a page, from this length on.
const SEARCH_AT: usize = 3;

/// What an ask stands for: a later ask of the same slot takes the place of one still waiting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Slot { Pointer, Press, Omnibox }

pub(crate) struct Ask {
    pub(crate) url: Url,
    pub(crate) network: Arc<NetworkContext>,
    pub(crate) profile: H2Profile,
    /// The address space of what asks: a link may lead no further into the local network than
    /// its page could, and what the user typed anywhere.
    pub(crate) admit: AddressSpace,
    pub(crate) slot: Slot,
    pub(crate) due: Instant,
}

impl Ask {
    fn key(&self) -> (usize, Origin) { (Arc::as_ptr(&self.network) as usize, self.url.origin()) }
}

#[derive(Default)]
struct State {
    /// Newest first.
    queue: VecDeque<Ask>,
    inflight: usize,
    started: VecDeque<Instant>,
    /// Until when each origin of each network context rests.
    resting: HashMap<(usize, Origin), Instant>,
    shutdown: bool,
}

enum Next { Dial(Ask), Wait(Option<Duration>) }

impl State {
    fn ask(&mut self, ask: Ask) {
        self.queue.retain(|waiting| waiting.slot != ask.slot);
        self.queue.push_front(ask);
        self.queue.truncate(QUEUE);
    }

    /// The ask to dial at `now`, or how long until one may be. An ask whose origin rests, or
    /// that a warm connection answers already, goes without a dial.
    fn next(&mut self, now: Instant) -> Next {
        while self.started.front().is_some_and(|&at| now.duration_since(at) >= WINDOW.1) { self.started.pop_front(); }
        self.resting.retain(|_, until| *until > now);
        if self.inflight >= MAX_INFLIGHT_PRECONNECTS { return Next::Wait(None); }
        if self.started.len() >= WINDOW.0 {
            return Next::Wait(self.started.front().map(|&at| (at + WINDOW.1).saturating_duration_since(now)));
        }
        while let Some(i) = self.queue.iter().position(|ask| ask.due <= now) {
            let ask = self.queue.remove(i).unwrap();
            let key = ask.key();
            if self.resting.contains_key(&key) || ask.network.has_warm_connection(&key.1, ask.profile, ask.admit) { continue; }
            self.resting.insert(key, now + COOLDOWN);
            self.started.push_back(now);
            self.inflight += 1;
            return Next::Dial(ask);
        }
        Next::Wait(self.queue.iter().map(|ask| ask.due.saturating_duration_since(now)).min())
    }
}

struct Shared {
    state: Mutex<State>,
    ready: Condvar,
    /// Ends the dials under way as the browser closes.
    cancel: CancelToken,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> { self.state.lock().unwrap_or_else(|e| e.into_inner()) }

    fn work(&self) {
        let mut state = self.lock();
        loop {
            if state.shutdown { return; }
            match state.next(Instant::now()) {
                Next::Dial(ask) => {
                    drop(state);
                    // A top-level navigation resumes TLS in the partition of its own site.
                    let site = SchemefulSite::from_origin(&ask.url.origin()).map(Arc::new);
                    let _ = ask.network.preconnect(&ask.url, ask.profile, ask.admit, site, TIMEOUT, &self.cancel);
                    state = self.lock();
                    state.inflight -= 1;
                    self.ready.notify_one();
                }
                Next::Wait(Some(wait)) => state = self.ready.wait_timeout(state, wait).unwrap_or_else(|e| e.into_inner()).0,
                Next::Wait(None) => state = self.ready.wait(state).unwrap_or_else(|e| e.into_inner()),
            }
        }
    }
}

/// How many dials wait on the network at once, on a machine of `cores`.
fn dial_threads(cores: usize) -> usize {
    if cores <= 6 { cores.div_ceil(2).min(2) } else { (cores / 2).min(4) }
}

/// The dialing threads, started with the first ask.
pub(crate) struct Preconnector {
    shared: Arc<Shared>,
    started: OnceLock<()>,
    /// The wire profile the browser's sites fetch with: a connection of another is none of theirs.
    pub(crate) profile: OnceLock<H2Profile>,
}

impl Default for Preconnector {
    fn default() -> Self {
        let shared = Arc::new(Shared { state: Mutex::default(), ready: Condvar::new(), cancel: CancelToken::new() });
        Self { shared, started: OnceLock::new(), profile: OnceLock::new() }
    }
}

impl Preconnector {
    /// Queues `ask` and returns; a waiting ask of its slot gives way to it.
    pub(crate) fn ask(&self, ask: Ask) {
        self.started.get_or_init(|| {
            let threads = dial_threads(std::thread::available_parallelism().map_or(4, |n| n.get()));
            for i in 0..threads {
                let shared = self.shared.clone();
                if let Err(e) = std::thread::Builder::new().name(format!("preconnect-{i}")).spawn(move || shared.work()) {
                    makepad_widgets::log!("browser: no preconnect thread: {e}");
                }
            }
        });
        self.shared.lock().ask(ask);
        self.shared.ready.notify_one();
    }

    /// The ask of `slot` still waiting no longer stands: the pointer left the link.
    pub(crate) fn withdraw(&self, slot: Slot) {
        self.shared.lock().queue.retain(|ask| ask.slot != slot);
    }
}

impl Drop for Preconnector {
    fn drop(&mut self) {
        self.shared.lock().shutdown = true;
        self.shared.cancel.cancel();
        self.shared.ready.notify_all();
    }
}

/// `text` as an address worth dialing: http(s), with no credentials, no blocked port and nothing
/// the browser keeps out of its history, upgraded to https where HSTS asks for it.
fn dialable(text: &str, hsts: Option<&HstsStore>) -> Option<Url> {
    let url = Url::parse(text).ok().filter(|url| matches!(url.scheme(), "http" | "https"))?;
    if private_text(text) || !url.username().is_empty() || !url.password().is_empty() || makepad_web_net::is_blocked_port(&url) {
        return None;
    }
    let now = crate::history_store::now_ms() as i64 / 1000;
    Some(hsts.and_then(|hsts| hsts.upgrade_cached(&url, now)).or_else(|| HstsStore::preload_upgrade(&url)).unwrap_or(url))
}

impl NativeBackend {
    fn preconnect(&self, text: &str, admit: AddressSpace, slot: Slot, after: Duration) {
        let Some(url) = dialable(text, self.network.as_ref().map(|n| &n.hsts)) else { return };
        let profile = *self.preconnect.profile.get_or_init(|| self.services().config.client_profile().wire_profile.h2_profile());
        let network = NetworkContext::of(&self.cookies);
        self.preconnect.ask(Ask { url, network, profile, admit, slot, due: Instant::now() + after });
    }

    /// The address space of the shown page's documents, which its links ask from.
    fn page_space(&self) -> AddressSpace {
        let page = self.active.and_then(|id| self.tab_urls.get(&id)).and_then(|url| Url::parse(url).ok());
        page.map_or(AddressSpace::Public, |url| AddressSpaces::default().of(&url.origin()))
    }

    /// The link under the pointer of the shown tab changed: dial it once the pointer rests.
    pub(crate) fn pointed(&self) {
        match self.active_hovered_url() {
            Some(url) => self.preconnect(url, self.page_space(), Slot::Pointer, POINTED),
            None => self.preconnect.withdraw(Slot::Pointer),
        }
    }

    /// A press on the shown page: over a link, it is about to be followed.
    pub(crate) fn pressed(&self) {
        if let Some(url) = self.active_hovered_url() { self.preconnect(url, self.page_space(), Slot::Press, Duration::ZERO); }
    }

    /// The address bar is about to load `url`, `after` this long unchanged.
    pub(crate) fn omnibox_points_at(&self, url: &str, after: Duration) {
        self.preconnect(url, AddressSpace::Local, Slot::Omnibox, after);
    }

    /// The user cleared their history: the profile's network forgets where its pages went.
    pub(crate) fn forget_network_history(&self) {
        NetworkContext::of(&self.cookies).forget_all();
    }
}

/// What the address bar loads for `text` as typed, given its suggestions `rows`: the top bookmark
/// or history match, the address the text names, or, from [`SEARCH_AT`] characters of a search,
/// the search engine's origin alone.
pub(crate) fn typed_target(text: &str, rows: &[OmniboxSuggestion]) -> Option<String> {
    if let Some(row) = rows.iter().find(|row| row.kind != SuggestionKind::Search) { return Some(row.url.clone()); }
    match rows.iter().find(|row| row.kind == SuggestionKind::Search) {
        Some(search) => (text.trim().chars().count() >= SEARCH_AT).then(|| Url::parse(&search.url).ok().map(|url| url.origin().to_string())).flatten(),
        None => Some(crate::tabs::resolve_omnibox(text)),
    }
}

impl crate::App {
    pub(crate) fn omnibox_preconnect(&self, cx: &mut Cx, url: &str, after: Duration) {
        self.with_webview(cx, |_, view| if let Some(native) = &view.native { native.omnibox_points_at(url, after) });
    }

    pub(crate) fn forget_network_history(&self, cx: &mut Cx) {
        self.with_webview(cx, |_, view| if let Some(native) = &view.native { native.forget_network_history() });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask(network: &Arc<NetworkContext>, url: &str, slot: Slot, due: Instant) -> Ask {
        Ask { url: Url::parse(url).unwrap(), network: network.clone(), profile: H2Profile::Chromium, admit: AddressSpace::Public, slot, due }
    }

    fn dialed(state: &mut State, now: Instant) -> Option<String> {
        match state.next(now) {
            Next::Dial(ask) => { state.inflight -= 1; Some(ask.url.origin().to_string()) }
            Next::Wait(_) => None,
        }
    }

    #[test]
    fn a_resting_pointer_dials_once_and_a_moving_one_only_where_it_stops() {
        let (network, t0) = (Arc::new(NetworkContext::default()), Instant::now());
        let mut state = State::default();
        state.ask(ask(&network, "https://a.test/x", Slot::Pointer, t0 + POINTED));
        state.ask(ask(&network, "https://b.test/y", Slot::Pointer, t0 + POINTED));
        assert!(matches!(state.next(t0), Next::Wait(Some(wait)) if wait == POINTED), "the pointer has not rested yet");
        assert_eq!(dialed(&mut state, t0 + POINTED).as_deref(), Some("https://b.test"));
        assert_eq!(dialed(&mut state, t0 + POINTED), None, "the link it moved past is never dialed");
        state.ask(ask(&network, "https://b.test/z", Slot::Press, t0 + POINTED));
        assert_eq!(dialed(&mut state, t0 + POINTED), None, "the origin rests");
        let other = Arc::new(NetworkContext::default());
        state.ask(ask(&other, "https://b.test/z", Slot::Press, t0 + POINTED));
        assert_eq!(dialed(&mut state, t0 + POINTED).as_deref(), Some("https://b.test"), "another profile's origin is its own");
        assert_eq!(dialed(&mut state, t0 + POINTED + COOLDOWN), None);
        state.ask(ask(&network, "https://b.test/", Slot::Omnibox, t0 + COOLDOWN + POINTED));
        assert_eq!(dialed(&mut state, t0 + COOLDOWN + POINTED).as_deref(), Some("https://b.test"), "rested long enough");
    }

    #[test]
    fn dials_keep_to_the_window_and_the_queue_to_the_newest() {
        let (network, t0) = (Arc::new(NetworkContext::default()), Instant::now());
        let mut state = State::default();
        for i in 0..QUEUE + 4 {
            // Queued as `ask` would, past its rule of one waiting ask per slot.
            state.queue.push_front(ask(&network, &format!("https://s{i}.test/"), Slot::Press, t0));
            state.queue.truncate(QUEUE);
        }
        let mut origins = Vec::new();
        while let Some(origin) = dialed(&mut state, t0) { origins.push(origin); }
        assert_eq!(origins.len(), WINDOW.0, "the window holds the rest back");
        assert_eq!(origins[0], format!("https://s{}.test", QUEUE + 3), "newest first");
        assert!(matches!(state.next(t0), Next::Wait(Some(wait)) if wait == WINDOW.1));
        assert_eq!(dialed(&mut state, t0 + WINDOW.1).as_deref(), Some(format!("https://s{}.test", QUEUE + 3 - WINDOW.0).as_str()));
        assert_eq!(state.queue.len(), QUEUE - WINDOW.0 - 1, "the four oldest made room");
        let mut busy = State { inflight: MAX_INFLIGHT_PRECONNECTS, ..State::default() };
        busy.ask(ask(&network, "https://late.test/", Slot::Press, t0));
        assert!(matches!(busy.next(t0), Next::Wait(None)), "a finished dial wakes it");
    }

    #[test]
    fn a_small_machine_dials_with_two_threads_at_most() {
        assert_eq!([1, 2, 4, 6, 8, 16].map(dial_threads), [1, 1, 2, 2, 4, 4]);
    }

    #[test]
    fn only_plain_web_addresses_are_dialed() {
        assert_eq!(dialable("https://a.test/p?q=1", None).map(|u| u.to_string()).as_deref(), Some("https://a.test/p?q=1"));
        for text in ["file:///etc/hosts", "https://user:pw@a.test/", "http://a.test:25/", "https://a.test/callback?code=1", "not a url"] {
            assert!(dialable(text, None).is_none(), "{text}");
        }
        let search = |text: &str| [OmniboxSuggestion { kind: SuggestionKind::Search, title: String::new(), score: 0,
            url: crate::tabs::resolve_omnibox(text) }];
        assert_eq!(typed_target("rust traits", &search("rust traits")).as_deref(), Some("https://www.google.com"), "the engine, none of the query");
        assert_eq!(typed_target("ru", &search("ru")), None, "too short to tell");
        assert_eq!(typed_target("example.test/a", &[]).as_deref(), Some("https://example.test/a"));
        let rows = search("doc");
        let history = OmniboxSuggestion { kind: SuggestionKind::History, title: String::new(), score: 1, url: "https://docs.test/".into() };
        assert_eq!(typed_target("doc", &[history, rows[0].clone()]).as_deref(), Some("https://docs.test/"));
    }
}
