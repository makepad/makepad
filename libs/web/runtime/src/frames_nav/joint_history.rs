#![forbid(unsafe_code)]
//! The joint session history of child frames and `window.open` windows.
//!
//! An entry that a frame's navigation made is a [`FrameStep`]: what the frame showed before it
//! and after it. The page's own entries live in `PageSession::history`, by whose index its
//! frames' steps go. A window `window.open` made has nothing but steps, its own navigations
//! among them, so frames of a popup and the popup itself share one history.
//!
//! A document's entry is added when the document arrives, not when its navigation starts: a
//! navigation that is stopped, superseded or answered with "No Content" leaves none.

use super::{completely_loaded, navigate_iframe_job};
use crate::doc_policy::DocSeed;
use crate::js_host::{HostAction, WebHost};
use crate::session::{Events, PageSession};
use makepad_web_css::FastSet;
use makepad_web_dom::NodeId;
use makepad_web_net::{ReferrerPolicy, Url};
use std::collections::{BTreeMap, HashMap, HashSet};

/// What the next document of a frame is made of, where its URL alone does not tell.
#[derive(Default)]
pub(crate) struct NextDocument {
    /// Start of the network navigation, on the top-level document clock.
    pub started_ms: Option<f64>,
    pub seed: Option<DocSeed>,
    /// `history.state` of the entry it belongs to.
    pub state: Option<String>,
    /// [`crate::frames::FrameState::document`] of that entry.
    pub document: Option<u64>,
}

/// What a frame shows at one entry.
#[derive(Clone)]
pub(crate) struct FramePlace {
    /// Which of the frame's documents it is a place in ([`crate::frames::FrameState::document`]).
    document: u64,
    url: Url,
    state: Option<String>,
    /// What an `about:` document took from the one that made it.
    seed: Option<DocSeed>,
    referrer: (Option<Url>, ReferrerPolicy),
}

#[derive(Clone)]
struct FrameStep {
    frame: NodeId,
    from: FramePlace,
    to: FramePlace,
    /// The page entry it belongs to, which a push by the page may since have replaced.
    entry: Option<(String, u64)>,
}

/// The steps of one top-level window, by the index of the entry each leads to.
#[derive(Default)]
pub(crate) struct WindowHistory {
    steps: BTreeMap<usize, FrameStep>,
    previous: usize,
    cursor: usize,
}

impl WindowHistory {
    /// `history.length` of a window that has steps only.
    pub(crate) fn len(&self) -> usize { self.steps.last_key_value().map_or(1, |(&last, _)| last + 1) }

    /// The entry `delta` away from the shown one.
    fn target(&self, delta: isize) -> Option<usize> {
        self.cursor.checked_add_signed(delta).filter(|&i| i < self.len())
    }

    /// Records what `frame` shows now on both sides of the shown entry: its address, state and
    /// origin may have changed since the entry was added.
    fn update(&mut self, frame: NodeId, cursor: usize, place: &FramePlace) {
        if let Some((_, step)) = self.steps.range_mut(..=cursor).rev().find(|(_, s)| s.frame == frame) { step.to = place.clone(); }
        if let Some((_, step)) = self.steps.range_mut(cursor + 1..).find(|(_, s)| s.frame == frame) { step.from = place.clone(); }
    }

    /// What each frame has to show after going from entry `from` to `to`, and whether the steps
    /// `valid` accepts make up the whole way.
    fn crossed(&self, from: usize, to: usize, valid: impl Fn(usize, &FrameStep) -> bool) -> (Vec<(NodeId, FramePlace)>, bool) {
        let back = to < from;
        let indices: Vec<usize> = if back { (to + 1..=from).rev().collect() } else { (from + 1..=to).collect() };
        let (mut shown, mut all): (Vec<(NodeId, FramePlace)>, bool) = (Vec::new(), !indices.is_empty());
        for index in indices {
            let Some(step) = self.steps.get(&index).filter(|s| valid(index, s)) else { all = false; continue };
            let place = if back { &step.from } else { &step.to };
            match shown.iter_mut().find(|s| s.0 == step.frame) {
                Some(held) => held.1 = place.clone(),
                None => shown.push((step.frame, place.clone())),
            }
        }
        (shown, all)
    }
}

/// `pushState` of a page's frame, waiting to become an entry.
struct PendingPush { frame: NodeId, from: FramePlace, to: FramePlace }

#[derive(Default)]
pub(crate) struct JointHistory {
    page: WindowHistory,
    /// `history.state` of child documents.
    states: HashMap<NodeId, String>,
    pushes: Vec<PendingPush>,
    /// Frames whose next navigation replaces their entry.
    pub(crate) replacing: HashSet<NodeId>,
    /// Frames whose next navigation (`window.open`, or one the user asked for) adds an entry
    /// even before `pageshow`.
    pub(crate) pushing: HashSet<NodeId>,
    /// Frames whose document on its way adds an entry when it comes.
    adding: HashSet<NodeId>,
    /// Frames whose document on its way belongs to the entry shown already.
    traversing: HashSet<NodeId>,
    /// The last [`crate::frames::FrameState::document`] given out.
    documents: u64,
    /// `history.scrollRestoration = "manual"`, by history object.
    pub(crate) manual_scroll: HashSet<u64>,
}

impl JointHistory {
    pub(crate) fn moved_to(&mut self, cursor: usize) {
        self.page.previous = std::mem::replace(&mut self.page.cursor, cursor);
    }

    /// A new entry at `index` drops the frame changes of those it replaces.
    pub(crate) fn truncate(&mut self, index: usize) {
        self.page.steps.retain(|&i, _| i < index);
    }

    pub(crate) fn state(&self, doc: NodeId) -> Option<&str> { self.states.get(&doc).map(String::as_str) }

    pub(crate) fn set_state(&mut self, doc: NodeId, state: Option<String>) {
        match state {
            Some(state) => { self.states.insert(doc, state); }
            None => { self.states.remove(&doc); }
        }
    }

    pub(crate) fn new_document(&mut self) -> u64 {
        self.documents += 1;
        self.documents
    }

    /// The document of `frame` is being replaced: what was asked of the old one is void.
    pub(crate) fn document_replaced(&mut self, frame: NodeId) {
        self.pushes.retain(|p| p.frame != frame);
    }

    /// Whether a traversal is bringing `frame` another document, which the user asked nothing since.
    pub(crate) fn traversing(&self, frame: NodeId) -> bool {
        self.traversing.contains(&frame) && !self.pushing.contains(&frame)
    }

    /// The navigation of `frame` under way will not bring a document.
    pub(crate) fn abandon(&mut self, frame: NodeId) {
        self.adding.remove(&frame);
        self.traversing.remove(&frame);
    }

    pub(crate) fn prune(&mut self, freed: &FastSet<NodeId>) {
        self.page.steps.retain(|_, s| !freed.contains(&s.frame));
        self.states.retain(|doc, _| !freed.contains(doc));
        for frames in [&mut self.replacing, &mut self.pushing, &mut self.adding, &mut self.traversing] {
            frames.retain(|frame| !freed.contains(frame));
        }
    }
}

impl WebHost {
    fn frame_place(&self, frame: NodeId) -> Option<FramePlace> {
        let f = self.frames.by_iframe.get(&frame)?;
        Some(FramePlace { document: f.document, url: f.url.clone(), state: self.frames.joint.state(f.doc).map(str::to_owned),
            seed: (f.url.scheme() == "about").then(|| self.document_seed(f.doc)), referrer: f.referrer_source.clone() })
    }

    /// The history `frame`'s entries belong to: the page's, or its popup's.
    fn window_history_mut(&mut self, frame: NodeId) -> Option<&mut WindowHistory> {
        match crate::frame_proxy::top_context_of(self, Some(frame)) {
            None => Some(&mut self.frames.joint.page),
            Some(popup) => self.frames.popups.get_mut(&popup).map(|p| &mut p.history),
        }
    }

    /// `history.length` in `frame`, where `None` is the page.
    pub(crate) fn history_length(&self, frame: Option<NodeId>) -> usize {
        let popup = crate::frame_proxy::top_context_of(self, frame).and_then(|top| self.frames.popups.get(&top));
        popup.map_or(self.history_snapshot.length, |p| p.history.len())
    }

    /// Adds a step to the history of the popup `frame` is in; `false` in the page.
    fn push_popup_step(&mut self, frame: NodeId, from: &FramePlace, to: &FramePlace) -> bool {
        if crate::frame_proxy::top_context_of(self, Some(frame)).is_none() { return false; }
        let Some(history) = self.window_history_mut(frame) else { return true };
        let cursor = history.cursor;
        history.update(frame, cursor, from);
        history.steps.retain(|&i, _| i <= cursor);
        history.steps.insert(cursor + 1, FrameStep { frame, from: from.clone(), to: to.clone(), entry: None });
        history.cursor = cursor + 1;
        true
    }

    /// What `pushState`, `replaceState` or a fragment does to the entry of `frame`, whose address
    /// was `old`; the new one is in place already.
    pub(crate) fn change_frame_state(&mut self, frame: NodeId, old: Url, state: Option<String>, push: bool) {
        let Some(mut from) = self.frame_place(frame) else { return };
        let doc = self.frames.by_iframe[&frame].doc;
        self.frames.joint.set_state(doc, state);
        if !push { return; }
        let to = self.frame_place(frame).unwrap();
        from.url = old;
        // A traversal still waiting to go forward has lost the entry it was for.
        let top = crate::frame_proxy::top_context_of(self, Some(frame));
        self.actions.retain(|a| !matches!(a, HostAction::HistoryGo(window, delta) if *window == top && *delta > 0));
        if !self.push_popup_step(frame, &from, &to) {
            self.history_pushed();
            self.frames.joint.pushes.push(PendingPush { frame, from, to });
            self.actions.push(HostAction::FramePushState(frame));
        }
    }

    /// Settles what a navigation of `frame` to `url`, asked for by the document `initiator`,
    /// does to the history: an entry of its own comes with its document.
    pub(crate) fn record_frame_navigation(&mut self, frame: NodeId, url: &Url, initiator: NodeId) {
        let replace = self.frames.joint.replacing.remove(&frame);
        let pushing = self.frames.joint.pushing.remove(&frame);
        self.frames.joint.abandon(frame);
        let loaded = completely_loaded(self, frame);
        let Some(f) = self.frames.by_iframe.get_mut(&frame).filter(|f| f.active) else { return };
        f.next = NextDocument::default();
        let f = &self.frames.by_iframe[&frame];
        // The initial `about:blank` and a document still loading are replaced, as is a document
        // that navigates to itself, or that one of its origin does.
        let same = url == &f.url && self.document_origin(initiator).same_origin(&self.document_origin(f.doc));
        if (loaded || pushing) && !f.initial_document && !replace && url.scheme() != "javascript" && !same {
            self.frames.joint.adding.insert(frame);
        }
    }
}

impl PageSession {
    /// Adds an entry of the page's history that only `frame` changed.
    fn push_frame_step(&mut self, frame: NodeId, from: FramePlace, to: FramePlace, events: &mut Events) {
        if self.host.push_popup_step(frame, &from, &to) { return; }
        let Some(mut entry) = self.history.current().cloned() else { return };
        self.save_scroll();
        entry.scroll = self.host.paint_tree.viewport_scroll;
        let key = Some((entry.url.clone(), entry.document));
        let cursor = self.history.cursor();
        self.host.frames.joint.page.update(frame, cursor, &from);
        self.history.push(entry);
        let index = self.history.cursor();
        self.host.frames.joint.truncate(index);
        self.host.frames.joint.page.steps.insert(index, FrameStep { frame, from, to, entry: key });
        self.history_changed(events);
    }

    /// The entry of a `pushState` or a fragment in a frame of the page.
    pub(crate) fn push_frame_state(&mut self, frame: NodeId, events: &mut Events) {
        let pushes = &mut self.host.frames.joint.pushes;
        let Some(i) = pushes.iter().position(|p| p.frame == frame) else { return };
        let PendingPush { from, to, .. } = pushes.remove(i);
        self.push_frame_step(frame, from, to, events);
    }

    /// The document a navigation of `frame` asked for is about to show `url`.
    pub(crate) fn frame_document_arrived(&mut self, frame: NodeId, url: &Url, events: &mut Events) {
        let joint = &mut self.host.frames.joint;
        let (adds, _) = (joint.adding.remove(&frame), joint.traversing.remove(&frame));
        if !adds { return; }
        let Some(from) = self.host.frame_place(frame) else { return };
        let document = self.host.frames.joint.new_document();
        self.host.frames.by_iframe.get_mut(&frame).unwrap().next.document = Some(document);
        let to = FramePlace { document, url: url.clone(), state: None, seed: None, ..from.clone() };
        self.push_frame_step(frame, from, to, events);
    }

    /// Brings the entries next to the shown one up to date for each frame of the window `top`.
    fn save_frame_places(&mut self, top: Option<NodeId>, cursor: usize) {
        let history = match top {
            None => &self.host.frames.joint.page,
            Some(popup) => match self.host.frames.popups.get(&popup) { Some(p) => &p.history, None => return },
        };
        let frames: HashSet<NodeId> = history.steps.values().map(|s| s.frame).collect();
        for frame in frames {
            // The document of the entry left is gone once its replacement is on the way.
            if self.host.frames.joint.traversing.contains(&frame) { continue; }
            if !self.host.frames.by_iframe.get(&frame).is_some_and(|f| f.active) { continue; }
            let Some(place) = self.host.frame_place(frame) else { continue };
            if let Some(history) = self.host.window_history_mut(frame) { history.update(frame, cursor, &place); }
        }
    }

    /// Applies the frame changes between the page's entry left and the one now shown; `true`
    /// when nothing of the page's own changed.
    pub(crate) fn traverse_frames(&mut self, events: &mut Events) -> bool {
        let (from, to) = (self.host.frames.joint.page.previous, self.host.frames.joint.page.cursor);
        self.save_frame_places(None, from);
        let (shown, frames_only) = self.host.frames.joint.page.crossed(from, to, |index, step| {
            self.history.get(index).zip(step.entry.as_ref()).is_some_and(|(e, s)| e.url == s.0 && e.document == s.1)
        });
        for (frame, place) in shown { self.show_frame_place(frame, place, events); }
        frames_only
    }

    /// `history.go(delta)` of the window `popup` and of every frame in it.
    pub(crate) fn traverse_popup(&mut self, popup: NodeId, delta: isize, events: &mut Events) {
        let Some(history) = self.host.frames.popups.get(&popup).map(|p| &p.history) else { return };
        let from = history.cursor;
        let Some(to) = history.target(delta) else { return };
        self.save_frame_places(Some(popup), from);
        let Some(p) = self.host.frames.popups.get_mut(&popup) else { return };
        p.history.cursor = to;
        let (shown, _) = p.history.crossed(from, to, |_, _| true);
        for (frame, place) in shown { self.show_frame_place(frame, place, events); }
    }

    /// Loads the document of `place` into `iframe`, whose entry is shown already.
    fn load_frame_place(&mut self, iframe: NodeId, place: FramePlace, events: &mut Events) {
        let Some(doc) = self.host.frames.by_iframe.get(&iframe).filter(|f| f.active).map(|f| f.doc) else { return };
        let mut job = self.host.doc_nav(doc, place.url);
        (job.referrer, job.referrer_policy) = place.referrer;
        self.host.frames.by_iframe.get_mut(&iframe).unwrap().next =
            NextDocument { seed: place.seed, state: place.state, document: Some(place.document), ..Default::default() };
        self.host.frames.joint.abandon(iframe);
        self.host.frames.joint.traversing.insert(iframe);
        navigate_iframe_job(self, iframe, job, events)
    }

    /// `location.reload()` or `history.go(0)` in a frame.
    pub(crate) fn reload_frame(&mut self, iframe: NodeId, events: &mut Events) {
        self.ask_before_unload(iframe, events);
        if let Some(place) = self.host.frame_place(iframe) { self.load_frame_place(iframe, place, events); }
    }

    fn show_frame_place(&mut self, iframe: NodeId, place: FramePlace, events: &mut Events) {
        let popup = self.host.frames.popups.contains_key(&iframe);
        if !popup && !self.host.is_in_active_doc(iframe) { return; }
        let Some((doc, document)) = self.host.frames.by_iframe.get(&iframe).filter(|f| f.active).map(|f| (f.doc, f.document)) else { return };
        // A navigation under way gives way to the traversal, and so does a `pushState` after it.
        let away = self.host.frames.joint.traversing.contains(&iframe);
        self.abandon_frame_load(iframe);
        self.host.frames.joint.pushes.retain(|p| p.frame != iframe);
        if place.document != document {
            self.ask_before_unload(iframe, events);
            return self.load_frame_place(iframe, place, events);
        }
        let frame = self.host.frames.by_iframe.get_mut(&iframe).unwrap();
        // Back at the place it had not left yet.
        if away && frame.url == place.url && self.host.frames.joint.state(doc) == place.state.as_deref() { return; }
        let (old, url, state) = (std::mem::replace(&mut frame.url, place.url.clone()), place.url, place.state);
        self.host.documents.urls.insert(doc, url.clone());
        self.host.frames.joint.set_state(doc, state.clone());
        self.fire_frame_event(iframe, "PopStateEvent", "popstate", state.as_deref(), &[], events);
        if old.fragment() != url.fragment() {
            let (old, new) = (old.as_str(), url.as_str());
            let urls = [("oldURL", &*old), ("newURL", &*new)];
            self.fire_frame_event(iframe, "HashChangeEvent", "hashchange", None, &urls, events);
        }
    }

    /// Drops the document on its way to `iframe`; the one it shows stays.
    pub(crate) fn abandon_frame_load(&mut self, iframe: NodeId) {
        self.host.frames.joint.abandon(iframe);
        let Some(frame) = self.host.frames.by_iframe.get_mut(&iframe).filter(|f| f.pending_doc_url.is_some()) else { return };
        frame.load_id = frame.load_id.wrapping_add(1);
        frame.pending_doc_url = None;
        (frame.next, frame.nav_source) = (NextDocument::default(), None);
        self.release_frame_load(iframe);
    }
}
