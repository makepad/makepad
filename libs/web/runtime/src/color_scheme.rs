#![forbid(unsafe_code)]
//! Which color scheme a document prefers (Media Queries 5 §11.5): the user's choice, the used
//! color scheme of the element that embeds it (CSS Color Adjustment 1 §2.4), or the only one its
//! page supports (HTML §4.2.5.1, `<meta name="color-scheme">`).

use crate::js_host::WebHost;
use makepad_web_css::{tokenize, Token};
use makepad_web_dom::{Dom, Namespace, NodeId};

/// What the preference of the page comes from; [`WebHost::dark_mode`] is the outcome.
#[derive(Default)]
pub(crate) struct ColorPreference {
    pub user_dark: bool,
    /// Whether the only scheme the page supports is dark.
    page_dark: Option<bool>,
    /// The outcome the media query lists of the page know of.
    pub told: bool,
}

/// Whether `light` and `dark` are in `content`, the content of a `<meta name="color-scheme">`.
/// `None` for text that is no `color-scheme` value.
pub(crate) fn supported(content: &str) -> Option<(bool, bool)> {
    let words: Option<Vec<String>> = tokenize(content).into_iter().filter(|t| !matches!(t, Token::Whitespace)).map(|t| match t {
        Token::Ident(word) => Some(word.to_ascii_lowercase()),
        _ => None,
    }).collect();
    let words = words?;
    let has = |word: &str| words.iter().any(|w| w == word);
    let valid = match words.as_slice() {
        [] => false,
        [word] => word != "only",
        _ => !has("normal"),
    };
    valid.then(|| (has("light"), has("dark")))
}

/// Whether the only scheme of `supported` is dark.
fn only_dark(supported: Option<(bool, bool)>) -> Option<bool> {
    supported.filter(|(light, dark)| light != dark).map(|(_, dark)| dark)
}

/// The preference the first `<meta name="color-scheme">` with a valid value sets for `doc`.
/// O(nodes), reading the tag atoms alone.
pub(crate) fn page_preference(dom: &Dom, doc: NodeId) -> Option<bool> {
    only_dark(dom.descendants(doc).filter(|&n| dom.resolve_atom(dom.tag_atom(n)) == "meta").find_map(|n| {
        let e = dom.element_data(n)?;
        let named = e.ns == Namespace::Html && e.attr("name").is_some_and(|a| a.trim().eq_ignore_ascii_case("color-scheme"));
        if named { e.attr("content").and_then(supported) } else { None }
    }))
}

impl WebHost {
    /// The user's preference changed: whether the page's did.
    pub(crate) fn set_user_dark(&mut self, dark: bool) -> bool {
        self.color_preference.user_dark = dark;
        self.settle_preference()
    }

    /// Takes what the page's `<meta>` elements say it supports.
    pub(crate) fn set_page_schemes(&mut self, supported: Option<(bool, bool)>) {
        self.color_preference.page_dark = only_dark(supported);
        self.settle_preference();
    }

    fn settle_preference(&mut self) -> bool {
        let dark = self.color_preference.page_dark.unwrap_or(self.color_preference.user_dark);
        let changed = dark != self.dark_mode;
        self.dark_mode = dark;
        self.dirty.style |= changed;
        self.publish_display();
        changed
    }

    /// Tells the session's fetch pool what the page shows now, which the client hints of its
    /// requests repeat. A worker shows nothing: its loads report its page's display.
    pub(crate) fn publish_display(&self) {
        if self.config.worker_scope.is_none() {
            self.worker.set_display(self.dpi, self.dark_mode, self.color_preference.user_dark);
        }
    }

    /// The preference the document of `iframe`, or the page for `None`, was last styled with.
    pub(crate) fn prefers_dark_in(&self, iframe: Option<NodeId>) -> bool {
        iframe.and_then(|id| self.frames.by_iframe.get(&id)).map_or(self.dark_mode, |f| f.render.dark)
    }

    /// The preference of the document of `iframe` as the document around it is styled now, where
    /// its own page supports `page_dark` alone. O(depth of the element).
    pub(crate) fn frame_preference(&self, iframe: NodeId, page_dark: Option<bool>) -> bool {
        if let Some(dark) = page_dark { return dark; }
        if self.frames.popups.contains_key(&iframe) { return self.color_preference.user_dark; }
        let around = self.prefers_dark_in(self.parent_frame_of(iframe));
        self.holder_styles(iframe).and_then(|s| s.elements.get(&iframe)).map(|s| s.inherited.color_scheme)
            .filter(|scheme| scheme.light || scheme.dark).map_or(around, |scheme| scheme.is_dark(around))
    }

    /// Styles the document around `iframe`, whose color scheme on the element the frame's follows.
    pub(crate) fn ensure_styled_around(&mut self, iframe: NodeId) {
        if let Some(parent) = self.parent_frame_of(iframe) { return self.ensure_frame_styled(parent); }
        if self.page.generation != Some(self.page.dom.generation()) { self.reconcile_dom(); }
        if self.dirty.style || self.dirty.engine || self.dirty.restyle_queued() { self.update_animated_styles(); }
    }

    /// Restyles the frames in frames that were just styled where that moved their preference,
    /// the outer ones first: each pass settles one more level.
    pub(crate) fn sync_nested_preferences(&mut self, now: f64) {
        for _ in 0..self.frames.by_iframe.len() {
            let moved: Vec<NodeId> = self.frames.by_iframe.iter().filter(|(_, f)| f.active && f.remote.is_none())
                .map(|(&iframe, _)| iframe).filter(|&iframe| self.preference_moved(iframe) && self.is_in_active_doc(iframe)).collect();
            if moved.is_empty() { return; }
            for iframe in moved {
                let size = self.frame_viewport_size(iframe);
                self.sync_frame_styles(iframe, size, now);
            }
        }
    }

    /// Whether the preference of `iframe`'s document is no longer the one it was styled with.
    pub(crate) fn preference_moved(&self, iframe: NodeId) -> bool {
        self.frames.by_iframe.get(&iframe).is_some_and(|f| f.render.styled_size.is_some()
            && f.render.dark != self.frame_preference(iframe, f.render.page_dark))
    }
}
