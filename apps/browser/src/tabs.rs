//! The tab model. Each tab owns one page of the browser host (opened when
//! the view first knows its size) and the navigation state the host reports.

use makepad_browser_view::ViewId;
use makepad_web_renderer::wt::rtc::ActiveCaptureState;
use makepad_widgets::*;
use std::time::Instant;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TabId(pub u64);

/// The tab's newest navigation: its number, and when it began. The loading bar shows how far a
/// load is from this alone, so a tab looked away from and back at shows the same load further on.
#[derive(Clone, Copy, Debug)]
pub struct Navigation {
    /// Goes up as each navigation begins, also while an earlier one is still loading.
    pub generation: u64,
    pub began: Instant,
}

impl Default for Navigation {
    fn default() -> Self { Self { generation: 0, began: Instant::now() } }
}

impl Navigation {
    pub fn begin(&mut self) { *self = Self { generation: self.generation + 1, began: Instant::now() }; }
}

pub struct Tab {
    pub id: TabId,
    pub opener: Option<TabId>,
    pub profile_address: Option<&'static str>,
    pub last_cef_visit: Option<(u64, String)>,
    /// Its page in the browser host; None until the view first draws (or
    /// when there is no browser host).
    pub view: Option<ViewId>,
    /// The URL to load once the page exists.
    pub initial_url: String,
    pub title: String,
    pub url: String,
    /// A navigation is on its way or its page has not loaded yet.
    pub loading: bool,
    pub navigation: Navigation,
    /// The page's site has been busy too long to answer: Stop can end it.
    pub unresponsive: bool,
    pub can_go_back: bool,
    pub can_go_forward: bool,
    pub favicon: Option<Texture>,
    pub init_error: Option<String>,
    /// The page's live camera / microphone capture (native engine).
    pub capture: ActiveCaptureState,
    /// The tab shows a speaker: its page makes sound now, or the tab is muted (native engine).
    pub speaker: bool,
    pub muted: bool,
}

impl Tab {
    fn new(id: TabId, url: &str, opener: Option<TabId>, profile_address: Option<&'static str>) -> Self {
        Self {
            id,
            opener,
            profile_address,
            last_cef_visit: None,
            view: None,
            initial_url: url.to_string(),
            title: String::new(),
            url: url.to_string(),
            loading: true,
            navigation: Navigation::default(),
            unresponsive: false,
            can_go_back: false,
            can_go_forward: false,
            favicon: None,
            init_error: None,
            capture: ActiveCaptureState::default(),
            speaker: false,
            muted: false,
        }
    }

    pub fn set_url(&mut self, url: &str, pages: &crate::chrome::ProfilePages) {
        if self.url != url {
            url.clone_into(&mut self.url);
            self.profile_address = pages.alias(url);
        }
    }

    /// Title for the strip: the page title, else the built-in page's name, else the host.
    /// A `data:` address is its whole document, so it never stands in for a title.
    pub fn display_title(&self) -> String {
        if !self.title.trim().is_empty() {
            return self.title.clone();
        }
        if crate::theme::is_new_tab_url(&self.url) || self.url.is_empty() {
            return "New Tab".to_string();
        }
        if crate::theme::is_native_welcome_url(&self.url) {
            return crate::theme::WELCOME_TITLE.to_string();
        }
        host_of(&self.url).unwrap_or_else(|| crate::chrome::security::status(&self.url))
    }
}

/// What the tab strip needs to draw one tab.
#[derive(Clone, Debug)]
pub struct TabSummary {
    pub id: TabId,
    pub title: String,
    pub loading: bool,
    pub active: bool,
    pub favicon: Option<Texture>,
    /// A red dot while the page uses the camera or microphone.
    pub capture: ActiveCaptureState,
    /// A speaker (crossed when `muted`) that mutes the tab when pressed.
    pub speaker: bool,
    pub muted: bool,
}

#[derive(Default)]
pub struct TabModel {
    pub tabs: Vec<Tab>,
    pub active: usize,
    next_id: u64,
    pub profile_pages: crate::chrome::ProfilePages,
}

impl TabModel {
    pub fn len(&self) -> usize {
        self.tabs.len()
    }

    pub fn index_of(&self, id: TabId) -> Option<usize> {
        self.tabs.iter().position(|t| t.id == id)
    }

    pub fn active(&self) -> Option<&Tab> {
        self.tabs.get(self.active)
    }

    pub fn active_mut(&mut self) -> Option<&mut Tab> {
        self.tabs.get_mut(self.active)
    }

    pub fn active_id(&self) -> Option<TabId> {
        self.active().map(|t| t.id)
    }

    /// Insert a tab right after the active one (Chrome's placement), or at
    /// the end when there is none.
    pub fn insert(&mut self, url: &str, activate: bool, opener: Option<TabId>) -> TabId {
        self.next_id += 1;
        let id = TabId(self.next_id);
        let at = if self.tabs.is_empty() {
            0
        } else {
            (self.active + 1).min(self.tabs.len())
        };
        self.tabs.insert(at, Tab::new(id, url, opener, self.profile_pages.alias(url)));
        if activate || self.tabs.len() == 1 {
            self.active = at;
        } else if at <= self.active {
            self.active += 1;
        }
        id
    }

    /// Remove a tab. Returns the removed tab (its owner closes its page)
    /// and whether it was the active one.
    pub fn remove(&mut self, id: TabId) -> Option<(Tab, bool)> {
        let index = self.index_of(id)?;
        let was_active = index == self.active;
        let tab = self.tabs.remove(index);
        if self.tabs.is_empty() {
            self.active = 0;
        } else if index < self.active {
            self.active -= 1;
        } else if was_active {
            // Return to a live opener, falling back to the adjacent tab.
            self.active = tab.opener.and_then(|id| self.index_of(id)).unwrap_or(index.min(self.tabs.len() - 1));
        }
        Some((tab, was_active))
    }

    pub fn activate(&mut self, id: TabId) -> bool {
        if let Some(index) = self.index_of(id) {
            self.active = index;
            true
        } else {
            false
        }
    }

    pub fn activate_offset(&mut self, delta: isize) {
        if self.tabs.is_empty() {
            return;
        }
        let len = self.tabs.len() as isize;
        let next = ((self.active as isize + delta) % len + len) % len;
        self.active = next as usize;
    }

    pub fn activate_index(&mut self, index: usize) {
        if index < self.tabs.len() {
            self.active = index;
        }
    }

    pub fn summaries(&self) -> Vec<TabSummary> {
        self.tabs
            .iter()
            .enumerate()
            .map(|(i, t)| TabSummary {
                id: t.id,
                title: t.display_title(),
                loading: t.loading,
                active: i == self.active,
                favicon: t.favicon.clone(),
                capture: t.capture,
                speaker: t.speaker,
                muted: t.muted,
            })
            .collect()
    }
}

pub fn host_of(url: &str) -> Option<String> {
    let rest = url.split_once("://")?.1;
    let host = rest.split(['/', '?', '#']).next()?;
    if host.is_empty() {
        return None;
    }
    Some(host.trim_start_matches("www.").to_string())
}

/// Turn omnibox input into a URL: keep explicit schemes, prefix `https://`
/// for things that look like hosts, otherwise search.
pub fn resolve_omnibox(input: &str) -> String {
    let input = input.trim();
    if input.is_empty() {
        return String::new();
    }
    let lower = input.to_ascii_lowercase();
    if lower.contains("://")
        || lower.starts_with("about:")
        || lower.starts_with("data:")
        || lower.starts_with("chrome:")
        || lower.starts_with("file:")
        || lower.starts_with("javascript:")
        || lower.starts_with("view-source:")
    {
        return input.to_string();
    }
    let has_space = input.contains(char::is_whitespace);
    let first = input.split(['/', '?', '#']).next().unwrap_or("");
    let (host, port) = match first.rsplit_once(':') {
        Some((h, p)) if !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()) => (h, Some(p)),
        _ => (first, None),
    };
    let looks_like_host = !has_space
        && !host.is_empty()
        && (host == "localhost"
            || host.parse::<std::net::IpAddr>().is_ok()
            || (host.contains('.')
                && !host.starts_with('.')
                && !host.ends_with('.')
                && host
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
                && host
                    .rsplit('.')
                    .next()
                    .map(|tld| tld.len() >= 2 && tld.chars().all(|c| c.is_ascii_alphabetic()))
                    .unwrap_or(false)));
    let _ = port;
    if looks_like_host {
        format!("https://{input}")
    } else {
        format!(
            "https://www.google.com/search?q={}",
            crate::theme::percent_encode(input)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn omnibox_resolution() {
        assert_eq!(resolve_omnibox("makepad.nl"), "https://makepad.nl");
        assert_eq!(resolve_omnibox("http://x.org/a b"), "http://x.org/a b");
        assert_eq!(resolve_omnibox("localhost:8080/x"), "https://localhost:8080/x");
        assert_eq!(
            resolve_omnibox("rust async traits"),
            "https://www.google.com/search?q=rust%20async%20traits"
        );
        assert_eq!(
            resolve_omnibox("hello"),
            "https://www.google.com/search?q=hello"
        );
        assert_eq!(resolve_omnibox("about:blank"), "about:blank");
    }

    #[test]
    fn model_insert_remove() {
        let mut m = TabModel::default();
        let a = m.insert("a", true, None);
        let b = m.insert("b", true, None);
        assert_eq!(m.active_id(), Some(b));
        let c = m.insert("c", false, None);
        assert_eq!(m.active_id(), Some(b));
        assert_eq!(m.index_of(c), Some(2));
        m.remove(b);
        assert_eq!(m.active_id(), Some(c));
        m.remove(c);
        assert_eq!(m.active_id(), Some(a));
        m.activate_offset(1);
        assert_eq!(m.active_id(), Some(a));
    }

    #[test]
    fn tab_model_closing_child_returns_to_opener() {
        let mut model = TabModel::default();
        let opener = model.insert("a", true, None);
        let child = model.insert("b", true, Some(opener));
        let other = model.insert("c", true, None);
        model.remove(child);
        assert_eq!(model.active_id(), Some(other), "closing a background child preserves focus");
        let child = model.insert("b", true, Some(opener));
        model.remove(child);
        assert_eq!(model.active_id(), Some(opener), "the opener can be several tabs away");
        let child = model.insert("b", true, Some(opener));
        model.remove(opener);
        model.remove(child);
        assert_eq!(model.active_id(), Some(other), "a closed opener falls back to the neighbour");
    }

    #[test]
    fn untitled_built_in_and_data_pages_never_show_their_address() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(makepad_widgets::script_mod);
        let palette = cx.with_vm(crate::theme::Palette::for_vm);
        let mut model = TabModel::default();
        let mut title = |url: &str| {
            let id = model.insert(url, true, None);
            model.tabs[model.index_of(id).unwrap()].display_title()
        };
        assert_eq!(title(&crate::theme::native_welcome_url(&palette)), crate::theme::WELCOME_TITLE);
        assert_eq!(title(&palette.new_tab_url()), "New Tab");
        assert_eq!(title("data:text/html,<p>no title"), "data:…");
        assert_eq!(title("https://www.makepad.nl/x"), "makepad.nl");
        let page = model.active_mut().unwrap();
        page.title = "Tasks".into();
        assert_eq!(page.display_title(), "Tasks", "the page's own title wins");
    }

    #[test]
    fn hosts() {
        assert_eq!(host_of("https://www.makepad.nl/x"), Some("makepad.nl".into()));
        assert_eq!(host_of("nope"), None);
    }
}
