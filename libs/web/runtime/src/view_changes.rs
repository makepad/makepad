#![forbid(unsafe_code)]
//! What a document learns in the next frame after its view changed: `resize` at the window of a
//! frame (CSSOM View §13.1), and the media query lists with another answer (§4.2). The window of
//! the page hears of a new size with the input that brings it.

use crate::frame_render::FrameRenderState;
use crate::js_host::WebHost;
use crate::scripts::ReadyState;
use crate::session::{Events, PageSession};
use crate::tree_build::layout_id;
use makepad_web_dom::NodeId;
use makepad_web_types::Size;

impl FrameRenderState {
    /// The viewport of the document, which is empty while its element is not rendered, and
    /// whether it prefers a dark scheme.
    fn own_view(&self) -> (Size, bool) {
        (self.styled_size.unwrap_or(Size::ZERO), self.dark)
    }
}

impl WebHost {
    /// Takes the view a frame has when its document is loaded for the one that knows of.
    /// O(frames) in each turn.
    pub(crate) fn meet_views(&mut self) {
        let unmet = |f: &crate::frames::FrameState| f.active && f.render.told.is_none() && f.ready_state == ReadyState::Complete;
        let frames: Vec<NodeId> = self.frames.by_iframe.iter().filter(|(_, f)| unmet(f)).map(|(&iframe, _)| iframe).collect();
        for iframe in frames {
            let has_box = self.holder_tree(iframe).is_some_and(|tree| tree.index_of(layout_id(iframe)).is_some());
            let Some(frame) = self.frames.by_iframe.get_mut(&iframe) else { continue };
            // A box without a size yet gets one in a layout to come.
            if has_box && frame.render.styled_size.is_none() { continue; }
            frame.render.told = Some(frame.render.own_view());
        }
    }

    /// Whether a document is to be told of a change of its view.
    pub(crate) fn views_moved(&self) -> bool {
        !self.media_queries.is_empty() && self.color_preference.told != self.dark_mode
            || self.frames.by_iframe.values().any(|f| f.active && f.render.told.is_some_and(|told| told != f.render.own_view()))
    }
}

impl PageSession {
    pub(crate) fn tell_views(&mut self, events: &mut Events) {
        self.host.color_preference.told = self.host.dark_mode;
        let mut resized = Vec::new();
        for (&iframe, f) in self.host.frames.by_iframe.iter_mut().filter(|(_, f)| f.active) {
            let view = f.render.own_view();
            let Some(told) = f.render.told.as_mut().filter(|told| **told != view) else { continue };
            if told.0 != view.0 { resized.push((f.doc, iframe)); }
            *told = view;
        }
        resized.sort_unstable_by_key(|&(doc, _)| doc.0);
        let document = self.document;
        for (_, iframe) in resized {
            self.fire_frame_event(iframe, "Event", "resize", None, &[], events);
            if self.document != document { return; }
        }
        if !self.host.media_queries.is_empty() { self.notify_media(events); }
    }
}
