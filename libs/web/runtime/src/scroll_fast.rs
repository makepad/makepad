#![forbid(unsafe_code)]
//! Viewport-windowed display-list cache and indexed hit-test helpers for `WebHost`.

pub(crate) use crate::js_host::PaintCache;
use crate::js_host::{next_structure_gen, overscan_for, WebHost};
pub(crate) use crate::session::FrameChange;
use std::collections::HashSet;
use makepad_web_paint::{build_display_list_windowed, hit_test_indexed, HitResult};
use makepad_web_types::{DisplayItem, Point, Rect, Size};

/// Whether `scroll` has used up more than half of `window`'s margin on a side where the
/// document goes on past the window: the list is then built again around `scroll`, so the
/// compositor that scrolls it keeps room ahead of it. A window already at the document's edge
/// on that side has nothing more to cover there. The document spans `content` from `min`, the
/// root's smallest scroll (negative where its overflow grows to the left or up).
fn needs_recenter(window: Rect, scroll: Point, viewport: Size, overscan: Size, content: Size, min: Point) -> bool {
    let (hx, hy) = (overscan.width * 0.5, overscan.height * 0.5);
    (scroll.x - window.x < hx && window.x > min.x)
        || (window.right() - (scroll.x + viewport.width) < hx && window.right() < min.x + content.width)
        || (scroll.y - window.y < hy && window.y > min.y)
        || (window.bottom() - (scroll.y + viewport.height) < hy && window.bottom() < min.y + content.height)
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
    /// - With the same viewport and scroll offset, reuse the list in O(1) plus any queued fades.
    /// - When only `viewport_scroll` moved within the overscan margin (and no sticky /
    ///   fixed-background / clipped-fixed elements intersect the window), updates root
    ///   `PushScroll` and fixed transforms in O(1 + N_fixed), unless the scroll has used up
    ///   half the margin on a side where the document goes on ([`needs_recenter`]).
    /// - Otherwise rebuilds only the visible viewport + overscan in O(log N + N_visible),
    ///   centred on the scroll.
    pub(crate) fn build_frame_display_list(&mut self) -> FrameChange {
        crate::interaction::carousel_active::frame_reconcile(self);
        if let Some(list) = self.vt_frame_list() {
            self.paint_cache.ensure_index(&self.paint_tree);
            return self.paint_cache.show_in_place(&self.paint_tree, list);
        }
        let viewport = self.viewport;
        let scroll = self.paint_tree.viewport_scroll;
        let overscan = overscan_for(viewport);
        let content = self.paint_tree.content_size;
        if !self.paint_cache.inner_scroll_dirty {
            if let Some(win) = self.paint_cache.windowed.as_mut() {
                let same = win.list.viewport == viewport && matches!(win.list.items.first(),
                    Some(DisplayItem::PushScroll { id, offset }) if id.0 == 0 && *offset == scroll);
                if same || (win.can_shift_scroll(viewport, scroll)
                    && !needs_recenter(win.window_rect, scroll, viewport, overscan, content, makepad_web_paint::root_scroll_bounds(&self.paint_tree).0)
                    && win.shift_scroll(scroll))
                {
                    let mut changes = Vec::new();
                    for (slot, opacity) in self.paint_cache.pending_opacity.drain() {
                        let DisplayItem::PushOpacity(value) = &mut win.list.items[slot] else { unreachable!() };
                        if *value == opacity { continue; }
                        changes.push((slot, opacity));
                        *value = opacity;
                    }
                    if !changes.is_empty() {
                        self.paint_cache.structure_gen = next_structure_gen();
                        return FrameChange::Patched { opacity: changes, scrolled: !same };
                    }
                    return if same { FrameChange::Same } else { FrameChange::Scrolled };
                }
            }
        }
        self.paint_cache.drop_window();
        let highlights = self.highlight_paint();
        let tracks = self.animations.compositor_tracks(self);
        let idx = self.paint_cache.ensure_index(&self.paint_tree);
        let mut win = highlights.show(&mut self.paint_tree, |tree| {
            if tracks.is_empty() { return build_display_list_windowed(tree, idx, viewport, overscan); }
            let mut scratch = makepad_web_paint::WindowPaintScratch::default();
            scratch.set_animation_tracks(&tracks);
            makepad_web_paint::build_display_list_windowed_with_scratch(tree, idx, viewport, overscan, &mut scratch)
        });
        if !tracks.is_empty() {
            use makepad_web_types::display_list::{CompositorLayerProp as P, CompositorValue as V};
            let mut promoted = HashSet::new();
            for slot in &win.list.layer_slots {
                promoted.insert((slot.node, std::mem::discriminant(&slot.property)));
            }
            win.list.compositor_anims = tracks.into_iter().filter(|track| {
                let prop = match track.keyframes[0].value {
                    V::Transform(_) => P::Transform,
                    V::Opacity(_) => P::Opacity,
                    V::ClipPath(..) => P::ClipPath,
                    V::Filter(_) => P::Filter,
                };
                promoted.contains(&(track.node, std::mem::discriminant(&prop)))
            }).collect();
        }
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
    fn a_fixed_background_reuses_the_list_at_an_unchanged_scroll_offset() {
        let mut p = crate::hover_fast::tests::page("<!doctype html><style>
            body{margin:0} div{height:2000px;background:linear-gradient(red,blue) fixed}
            </style><div></div>");
        let win = p.host.paint_cache.windowed().unwrap();
        assert!(win.has_fixed_bg_in_window);
        assert_eq!(p.host.build_frame_display_list(), FrameChange::Same);
        p.host.paint_tree.viewport_scroll = Point::new(0., 20.);
        assert_eq!(p.host.build_frame_display_list(), FrameChange::Rebuilt);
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
        // A 400x300 viewport has a 384 px margin above and below. Inside half of it the list
        // shifts; past half, with more page below, it is built again around the scroll.
        page.host.paint_tree.viewport_scroll = Point::new(0.0, 4150.0);
        assert_eq!(page.host.build_frame_display_list(), FrameChange::Scrolled, "half the margin is left");
        page.host.paint_tree.viewport_scroll = Point::new(0.0, 4200.0);
        assert_eq!(page.host.build_frame_display_list(), FrameChange::Rebuilt, "the window slides ahead of the scroll");
        let window = page.host.paint_cache.windowed().expect("a window").window_rect;
        assert_eq!((window.y, window.bottom()), (4200.0 - 384.0, 4200.0 + 300.0 + 384.0), "centred on the scroll");
    }
}
