//! Viewport-windowed display-list cache and indexed hit-test helpers for `WebHost`.
#![forbid(unsafe_code)]

use crate::style_inval::{AttrInvalidator, HoverFilter};
use std::sync::atomic::{AtomicU64, Ordering};
use crate::js_host::WebHost;
use makepad_web_paint::{
    build_display_list_windowed, hit_test_indexed, HitResult, PaintIndex, WindowedDisplayList,
};
use makepad_web_types::{DisplayItem, DisplayList, Point, Size};

/// What building a frame did to the frame's display list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FrameChange {
    /// The list is the one built last time, untouched.
    Same,
    /// Only the root scroll offset (and the fixed transforms) moved.
    Scrolled,
    /// A new list was built; [`PaintCache::rebuilt_matches_previous`] compares it.
    Rebuilt,
}

/// The next frame structure generation; process-wide so no two lists share one.
static NEXT_STRUCTURE_GEN: AtomicU64 = AtomicU64::new(1);

fn next_structure_gen() -> u64 {
    NEXT_STRUCTURE_GEN.fetch_add(1, Ordering::Relaxed)
}

/// Per-document spatial & windowed-paint cache stored on `WebHost`.
pub(crate) struct PaintCache {
    index: Option<PaintIndex>,
    windowed: Option<WindowedDisplayList>,
    /// The list last built, kept (moved, never cloned) when `windowed` is dropped, so the
    /// session can show it until the next build and compare a rebuild against it.
    previous: Option<DisplayList>,
    pub(crate) layout_gen: u64,
    pub(crate) paint_gen: u64,
    inner_scroll_dirty: bool,
    pub(crate) hover_filter: Option<HoverFilter>,
    pub(crate) attr_invalidator: Option<AttrInvalidator>,
    /// Bumped (from the process-wide counter) each time the frame's list is built anew.
    pub(crate) structure_gen: u64,
}

impl Default for PaintCache {
    fn default() -> Self {
        Self {
            index: None, windowed: None, previous: None, layout_gen: 0, paint_gen: 0, inner_scroll_dirty: false,
            hover_filter: None, attr_invalidator: None, structure_gen: next_structure_gen(),
        }
    }
}

impl PaintCache {
    /// Call after `paint_tree` is rebuilt by layout.
    pub(crate) fn invalidate_layout(&mut self) {
        self.index = None;
        self.drop_window();
        self.inner_scroll_dirty = false;
        self.layout_gen = self.layout_gen.wrapping_add(1);
        self.paint_gen = self.paint_gen.wrapping_add(1);
    }

    /// Incrementally refreshes `PaintIndex` for locally relaid-out subtrees (`O(|subtree| + depth)`),
    /// dropping only the cached windowed display list without rebuilding the whole spatial index.
    pub(crate) fn refresh_index_subtrees(&mut self, tree: &makepad_web_layout::PaintableTree, roots: &[usize]) {
        if let Some(index) = self.index.as_mut() {
            for &root in roots {
                index.refresh_subtree(tree, root);
            }
        }
        self.drop_window();
        self.inner_scroll_dirty = false;
        self.paint_gen = self.paint_gen.wrapping_add(1);
    }

    /// Call when paint-only fields (form controls, paint-only `:hover`) mutate `paint_tree`
    /// without changing layout geometry or stacking structure.
    pub(crate) fn invalidate_paint(&mut self) {
        self.drop_window();
        self.paint_gen = self.paint_gen.wrapping_add(1);
    }

    /// Call when an inner scroll container's `scroll_offset` changes (keeps `PaintIndex`!).
    pub(crate) fn invalidate_inner_scroll(&mut self) {
        self.drop_window();
        self.inner_scroll_dirty = true;
        self.paint_gen = self.paint_gen.wrapping_add(1);
    }

    fn drop_window(&mut self) {
        if let Some(win) = self.windowed.take() {
            self.previous = Some(win.list);
        }
    }

    /// The list of the last frame built (or carried over from the previous document).
    pub(crate) fn frame_list(&self) -> Option<&DisplayList> {
        self.windowed.as_ref().map(|w| &w.list).or(self.previous.as_ref())
    }

    /// Moves the last frame's list out, for the next document's cache to carry.
    pub(crate) fn take_frame_list(&mut self) -> Option<DisplayList> {
        self.windowed.take().map(|w| w.list).or_else(|| self.previous.take())
    }

    /// Starts a new document's cache with the list the previous document showed.
    pub(crate) fn carry_frame_list(&mut self, list: Option<DisplayList>) {
        if self.windowed.is_none() {
            self.previous = list;
        }
    }

    /// After a [`FrameChange::Rebuilt`]: whether the new list equals the one before it
    /// (a full comparison, paid only on rebuilds).
    pub(crate) fn rebuilt_matches_previous(&self) -> bool {
        self.previous.is_some() && self.previous.as_ref() == self.windowed.as_ref().map(|w| &w.list)
    }

    /// Drops the previous list once a current one is built.
    pub(crate) fn release_previous(&mut self) {
        if self.windowed.is_some() {
            self.previous = None;
        }
    }

    /// Call when stylesheets or shadow style engines change.
    pub(crate) fn invalidate_hover_filter(&mut self) {
        self.hover_filter = None;
        self.attr_invalidator = None;
    }

    pub(crate) fn ensure_index<'a>(&'a mut self, tree: &makepad_web_layout::PaintableTree) -> &'a PaintIndex {
        if self.index.is_none() {
            self.index = Some(PaintIndex::build(tree));
        }
        self.index.as_ref().expect("index initialized")
    }
}

/// Overscan margin around the visible viewport: half a viewport vertically (capped)
/// so typical scroll ticks stay inside the cached window for O(1) `shift_scroll`.
fn overscan_for(viewport: Size) -> Size {
    let ox = (viewport.width * 0.25).clamp(64.0, 256.0);
    let oy = (viewport.height * 0.5).clamp(128.0, 512.0);
    Size::new(ox, oy)
}

impl WebHost {
    /// Spatial-index accelerated hit test (O(log N + depth)).
    pub(crate) fn hit_test_fast(&mut self, point: Point) -> Option<HitResult> {
        let idx = self.paint_cache.ensure_index(&self.paint_tree);
        hit_test_indexed(&self.paint_tree, idx, point)
    }

    /// Builds or shifts the viewport-windowed display list for the current scroll position;
    /// the list stays in the cache (read it with [`PaintCache::frame_list`]), never cloned here.
    ///
    /// - When the scroll did not move and the cached window still applies, nothing changes: O(1).
    /// - When only `viewport_scroll` moved within the overscan margin (and no sticky /
    ///   fixed-background / clipped-fixed elements intersect the window), updates root
    ///   `PushScroll` and fixed transforms in O(1 + N_fixed).
    /// - Otherwise rebuilds only the visible viewport + overscan in O(log N + N_visible).
    pub(crate) fn build_frame_display_list(&mut self) -> FrameChange {
        let viewport = self.viewport;
        let scroll = self.paint_tree.viewport_scroll;
        if !self.paint_cache.inner_scroll_dirty {
            if let Some(win) = self.paint_cache.windowed.as_mut() {
                if win.can_shift_scroll(viewport, scroll) {
                    let at = match win.list.items.first() {
                        Some(DisplayItem::PushScroll { id, offset }) if id.0 == 0 => Some(*offset),
                        _ => None,
                    };
                    if at == Some(scroll) {
                        return FrameChange::Same;
                    }
                    if win.shift_scroll(scroll) {
                        return FrameChange::Scrolled;
                    }
                }
            }
        }
        self.paint_cache.drop_window();
        let overscan = overscan_for(viewport);
        let idx = self.paint_cache.ensure_index(&self.paint_tree);
        let win = build_display_list_windowed(&self.paint_tree, idx, viewport, overscan);
        self.paint_cache.windowed = Some(win);
        self.paint_cache.inner_scroll_dirty = false;
        self.paint_cache.structure_gen = next_structure_gen();
        FrameChange::Rebuilt
    }
}

#[cfg(test)]
mod tests {
    use super::FrameChange;
    use crate::{PageSession, RuntimeConfig, RuntimeEvent};
    use makepad_web_types::{DisplayItem, FixedTextMeasurer, PageCommand, PageEvent, Point, Size, WebInputEvent};

    fn frames(events: &[RuntimeEvent]) -> usize {
        events.iter().filter(|e| matches!(e, RuntimeEvent::Page(PageEvent::Frame(_)))).count()
    }

    fn root_scroll(page: &PageSession) -> Option<Point> {
        match page.display_list()?.items.first()? {
            DisplayItem::PushScroll { offset, .. } => Some(*offset),
            _ => None,
        }
    }

    #[test]
    fn scroll_fast_frame_gen_skips_duplicate_frame_emission() {
        let mut html = String::from("<!doctype html><body style='margin:0'>");
        for i in 0..200 {
            html.push_str(&format!("<p style='height:40px;margin:0'>row {i}</p>"));
        }
        let config = RuntimeConfig { enable_js: false, ..RuntimeConfig::default() };
        let mut page = PageSession::new(Size::new(400., 300.), config);
        let m = &mut FixedTextMeasurer;
        let ev = page.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html }, m);
        assert_eq!(frames(&ev), 1, "the first frame goes out");
        assert_eq!(frames(&page.poll(m)), 0, "a turn that changes nothing emits nothing");
        assert_eq!(page.host.build_frame_display_list(), FrameChange::Same, "an untouched list is reused as is");
        let wheel = WebInputEvent::Wheel { x: 100.0, y: 100.0, dx: 0.0, dy: 10.0 };
        let ev = page.handle_command(PageCommand::Input(wheel.clone()), m);
        assert_eq!(frames(&ev), 1, "an in-overscan scroll emits one frame");
        assert_eq!(root_scroll(&page), Some(Point::new(0.0, 10.0)), "the shown list is the shifted one");
        assert_eq!(page.host.build_frame_display_list(), FrameChange::Same);
        page.host.paint_tree.viewport_scroll = Point::new(0.0, 20.0);
        assert_eq!(page.host.build_frame_display_list(), FrameChange::Scrolled, "a shift, no rebuild");
        page.host.paint_tree.viewport_scroll = Point::new(0.0, 10.0);
        assert_eq!(page.host.build_frame_display_list(), FrameChange::Scrolled);
        // A paint invalidation rebuilds an identical list: compared once, not emitted.
        page.host.paint_cache.invalidate_paint();
        assert_eq!(root_scroll(&page), Some(Point::new(0.0, 10.0)), "the dropped list stays readable");
        page.host.dirty.paint = true;
        assert_eq!(frames(&page.poll(m)), 0, "an identical rebuild is not emitted");
        assert_eq!(page.host.build_frame_display_list(), FrameChange::Same);
        // Far beyond the overscan window: a rebuild that differs goes out once.
        let ev = page.scroll_viewport_to(0.0, 4000.0, m);
        assert_eq!(frames(&ev), 1, "a scroll past the window rebuilds and emits");
        assert_eq!(root_scroll(&page), Some(Point::new(0.0, 4000.0)));
        assert_eq!(frames(&page.poll(m)), 0);
    }
}
