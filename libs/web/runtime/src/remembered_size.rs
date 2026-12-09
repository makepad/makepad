#![forbid(unsafe_code)]
//! Sizes one rendering update measures for the next layout (CSS Sizing 4), taken at the
//! ResizeObserver step, after layout:
//! - the last remembered size (§5.2.1) of a box with `contain-intrinsic-size: auto ...`, which
//!   sizes it while it skips its contents (`content-visibility: hidden`);
//! - the natural size of a responsive `<iframe>` (§7, `frame-sizing`): its child document's
//!   content size, when that document opts in with `<meta name="responsive-embedded-sizing"
//!   content="allow-origins=...">` in its `<head>` and the list admits the embedder's origin.
//!
//! Both live in `Pictures` (`tree_build.rs`), which the layout input reads. A changed natural
//! size costs one more layout of the page in the same update (bounded: one pass, not a loop).
//! Cost: one pass over the rendered elements' styles per rendering update for remembered sizes
//! (a lookup in each box's extra properties), and one look at each active frame.
use crate::js_host::WebHost;
use crate::tree_build::{layout_id, Styles};
use makepad_web_layout::{PaintContent, PaintableTree};
use makepad_web_css::{ComputedStyle, ContainIntrinsicAxis, PropId};
use makepad_web_dom::{ElementData, NodeId};
use makepad_web_types::{Rect, Size};
use std::collections::HashMap;

/// The axis `frame-sizing` takes from the child document: `Some(true)` width, `Some(false)` height.
pub(crate) fn frame_axis(style: &ComputedStyle) -> Option<bool> {
    let value = style.box_style.ext.as_ref()?.extra(PropId::FrameSizing)?;
    let vertical = style.inherited.writing_mode().is_vertical();
    match value {
        "content-width" => Some(true),
        "content-height" => Some(false),
        "content-inline-size" => Some(!vertical),
        "content-block-size" => Some(vertical),
        _ => None,
    }
}

/// The natural size of a replaced element without a resource (300 x 150), with a responsive
/// `<iframe>`'s `frame-sizing` axis taken from its child document's measured size.
pub(crate) fn frame_natural_size(data: &ElementData, style: &ComputedStyle, natural: Option<Size>) -> Size {
    let mut size = Size::new(300.0, 150.0);
    if let (true, Some(n), Some(width)) = (data.is_html("iframe"), natural, frame_axis(style)) {
        if width { size.width = n.width } else { size.height = n.height }
    }
    size
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct RememberedAxes {
    pub inline: Option<f32>,
    pub block: Option<f32>,
    pub offscreen: bool,
}

impl RememberedAxes {
    // Pictures stores Size. Its two slots carry logical dimensions so that changing
    // writing-mode while contents are skipped preserves the remembered inline size.
    fn decode(size: Size) -> Self {
        let offscreen = size.width <= -4.0 || size.height <= -4.0;
        let axis = |v: f32| if offscreen { (v <= -16.0).then(|| (-v - 16.0f32).max(0.0)) } else { (v >= 0.0).then_some(v) };
        Self { inline: axis(size.width), block: axis(size.height), offscreen }
    }

    fn encode(self) -> Option<Size> {
        let axis = |v: Option<f32>| if self.offscreen { v.map_or(-8.0, |px| -(px + 16.0)) } else { v.unwrap_or(-1.0) };
        (self.inline.is_some() || self.block.is_some() || self.offscreen).then(|| Size::new(axis(self.inline), axis(self.block)))
    }
}

pub(crate) fn style_uses_auto_sizing(style: &ComputedStyle) -> bool {
    auto_axis(style, true) || auto_axis(style, false)
}

fn auto_axis(style: &ComputedStyle, width: bool) -> bool {
    let bs = &style.box_style;
    matches!(bs.contain_intrinsic(width), ContainIntrinsicAxis::AutoNone | ContainIntrinsicAxis::AutoLength(_))
        || bs.ext.as_ref().and_then(|e| e.extra(PropId::ContentVisibility)) == Some("auto")
}

pub(crate) fn apply_remembered(used: &mut ComputedStyle, size: Size) {
    let axes = RememberedAxes::decode(size);
    let cv_auto = used.box_style.ext.as_ref().and_then(|e| e.extra(PropId::ContentVisibility)) == Some("auto");
    if !(used.box_style.skips_contents() || cv_auto && axes.offscreen) { return; }
    let vertical = used.inherited.writing_mode().is_vertical();
    for (width, id) in [(true, PropId::ContainIntrinsicWidth), (false, PropId::ContainIntrinsicHeight)] {
        let remembered = if width != vertical { axes.inline } else { axes.block };
        if let Some(px) = remembered.filter(|_| auto_axis(used, width)) {
            used.box_style.ext.get_or_insert_with(Default::default).set_extra(id, Some(format!("{px}px")));
        }
    }
    if cv_auto && axes.offscreen {
        used.box_style.ext.get_or_insert_with(Default::default).set_extra(PropId::ContentVisibility, Some("hidden".into()));
    }
}

fn observe_sizes(remembered: &mut HashMap<NodeId, Size>, styles: &Styles, tree: &PaintableTree) -> bool {
    if !styles.has_auto_sizing && remembered.is_empty() {
        return false;
    }
    let vp = Rect::new(tree.viewport_scroll.x, tree.viewport_scroll.y, tree.viewport.width, tree.viewport.height);
    let mut changed = false;
    for (&node, style) in &styles.elements {
        if style.box_style.ext.is_none() && !remembered.contains_key(&node) { continue; }
        let vertical = style.inherited.writing_mode().is_vertical();
        let track_inline = auto_axis(style, !vertical);
        let track_block = auto_axis(style, vertical);
        if !track_inline && !track_block && !remembered.contains_key(&node) { continue; }
        let Some(paint) = tree.find(layout_id(node)) else { continue };
        if paint.content == PaintContent::Inline { continue; }
        let old = remembered.get(&node).copied().map(RememberedAxes::decode).unwrap_or_default();
        let cv_auto = style.box_style.ext.as_ref().and_then(|e| e.extra(PropId::ContentVisibility)) == Some("auto");
        let (mut x0, mut y0, mut x1, mut y1) = (
            paint.border_box.x,
            paint.border_box.y,
            paint.border_box.right(),
            paint.border_box.bottom(),
        );
        if cv_auto && !style.box_style.is_scroll_container() {
            let (visual, margin) = style.box_style.overflow_clip_margin();
            if margin > 0.0 {
                let edge = match visual {
                    makepad_web_css::VisualBox::ContentBox => paint.content_box,
                    makepad_web_css::VisualBox::PaddingBox => paint.padding_box,
                    makepad_web_css::VisualBox::BorderBox => paint.border_box,
                };
                x0 = x0.min(edge.x - margin);
                y0 = y0.min(edge.y - margin);
                x1 = x1.max(edge.right() + margin);
                y1 = y1.max(edge.bottom() + margin);
            }
        }
        let offscreen = (track_inline || track_block)
            && !(x1 >= vp.x && x0 <= vp.right() && y1 >= vp.y && y0 <= vp.bottom());
        changed |= cv_auto && old.offscreen != offscreen;
        let skipping = style.box_style.skips_contents() || (cv_auto && old.offscreen);
        let observe = |track: bool, old: Option<f32>, size: f32| {
            if !track { None } else if skipping { old } else { Some(size) }
        };
        let rect = paint.content_box;
        let axes = RememberedAxes {
            offscreen,
            inline: observe(track_inline, old.inline, if vertical { rect.height } else { rect.width }),
            block: observe(track_block, old.block, if vertical { rect.width } else { rect.height }),
        };
        if let Some(size) = axes.encode() { remembered.insert(node, size); }
        else { remembered.remove(&node); }
    }
    changed
}

fn retain_auto_axes(slot: &mut Size, style: &ComputedStyle) -> bool {
    let mut axes = RememberedAxes::decode(*slot);
    let vertical = style.inherited.writing_mode().is_vertical();
    let track_inline = auto_axis(style, !vertical);
    let track_block = auto_axis(style, vertical);
    if !track_inline { axes.inline = None; }
    if !track_block { axes.block = None; }
    axes.offscreen &= track_inline || track_block;
    if let Some(size) = axes.encode() { *slot = size; true } else { false }
}

pub(crate) fn forget_disconnected_and_non_auto(h: &mut WebHost) {
    let mut sizes = std::mem::take(&mut h.page.pictures.remembered);
    sizes.retain(|&node, slot| {
        if !h.is_in_active_doc(node) { return false; }
        let Some(n) = h.holder_tree(node).and_then(|t| t.find(layout_id(node))) else { return true };
        if n.content == PaintContent::Inline { return true; }
        let doc = h.owner_document(node);
        let styles = if doc == h.page.doc {
            &h.styles
        } else {
            let Some(frame) = h.frames.frame_of_doc(doc).and_then(|id| h.frames.by_iframe.get(&id)) else { return false };
            &frame.render.styles
        };
        let Some(style) = styles.elements.get(&node) else { return true };
        retain_auto_axes(slot, style)
    });
    h.page.pictures.remembered = sizes;
}

pub(crate) fn request_resize_for_frame(h: &mut WebHost, doc: NodeId) -> Result<bool, &'static str> {
    let iframe = h.frames.frame_of_doc(doc).filter(|&id| h.is_in_active_doc(id)).ok_or("NotAllowedError")?;
    crate::frames::latch_responsive_meta(h, iframe);
    let Some(frame) = h.frames.by_iframe.get(&iframe) else { return Err("NotAllowedError") };
    if !frame.responsive_opted_in { return Err("NotAllowedError"); }
    h.ensure_layout_for_js();
    if h.holder_tree(iframe).and_then(|t| t.find(layout_id(iframe))).and_then(|n| frame_axis(&n.style)).is_none() {
        return Ok(false);
    }
    let Some(frame) = h.frames.by_iframe.get_mut(&iframe) else { return Err("NotAllowedError") };
    frame.needs_responsive_measure = true;
    frame.render.dirty_layout = true;
    h.dirty.layout = true;
    Ok(true)
}

impl WebHost {
    /// Losing auto takes effect at a forced layout too. A missing box (including a
    /// disconnected node) keeps its remembered size until the rendering update.
    pub(crate) fn forget_lost_auto(&mut self) {
        use makepad_web_css::Display;
        if !self.dirty.layout_pending() { return; }
        let dom = &self.page.dom;
        self.page.pictures.remembered.retain(|node, slot| {
            let Some(style) = self.styles.elements.get(node) else { return true };
            match style.box_style.display {
                Display::None | Display::Contents => true,
                Display::Inline if !dom.element_data(*node).is_some_and(crate::tree_build::is_replaced) => true,
                _ => retain_auto_axes(slot, style),
            }
        });
    }

    pub(crate) fn measured_extent(tree: &PaintableTree) -> Option<Size> {
        let root = tree.root()?;
        let mut left = root.border_box.x;
        let mut right = root.border_box.right();
        let mut bottom = root.border_box.bottom();
        for n in std::iter::once(root).chain(root.children.iter().map(|&i| &tree.nodes[i])) {
            for r in [n.border_box, n.overflow_rect] {
                left = left.min(r.x);
                right = right.max(r.right());
                bottom = bottom.max(r.bottom());
            }
        }
        if root.style.inherited.writing_mode().is_block_rtl() { right -= left; }
        Some(Size::new(right.max(0.), bottom.max(0.)))
    }

    /// Records last remembered sizes (after a layout) and responsive frames' natural sizes. True
    /// when a natural size changed: the page needs one more layout.
    pub(crate) fn sync_rendered_sizes(&mut self) -> bool {
        let mut remembered = std::mem::take(&mut self.page.pictures.remembered);
        let mut changed = observe_sizes(&mut remembered, &self.styles, &self.paint_tree);
        let active_frames: Vec<_> = self.frames.by_iframe.iter().filter_map(|(&iframe, frame)| {
            (frame.active && self.is_in_active_doc(iframe)).then_some(iframe)
        }).collect();
        for iframe in active_frames {
            let Some(frame) = self.frames.by_iframe.get_mut(&iframe) else { continue };
            let update = observe_sizes(&mut remembered, &frame.render.styles, &frame.render.paint_tree);
            frame.render.dirty_layout |= update;
            changed |= update;
        }
        self.page.pictures.remembered = remembered;
        self.dirty.layout |= changed;
        self.sync_responsive_frames() || changed
    }

    pub(crate) fn sync_responsive_frames(&mut self) -> bool {
        let mut relayout = false;
        let frames: Vec<_> = self.frames.by_iframe.keys().copied().collect();
        for iframe in frames {
            crate::frames::latch_responsive_meta(self, iframe);
            let Some(f) = self.frames.by_iframe.get_mut(&iframe) else { continue };
            let changed = if !f.active || (!f.responsive_opted_in && f.dcl_fired) {
                self.page.pictures.frame_natural.remove(&iframe).is_some()
            } else if f.responsive_opted_in && f.needs_responsive_measure && f.last_non_responsive_size.is_some()
                && f.pending_doc_url.is_none() {
                let Some(size) = Self::measured_extent(&f.render.paint_tree) else { continue };
                self.page.pictures.frame_natural.insert(iframe, size);
                f.needs_responsive_measure = false;
                f.render.dirty_layout = true;
                true // Restore the actual child viewport even if the natural size is unchanged.
            } else { false };
            if changed {
                let doc = self.owner_document(iframe);
                if let Some(parent) = self.frames.frame_of_doc(doc).and_then(|p| self.frames.by_iframe.get_mut(&p)) {
                    parent.render.dirty_layout = true;
                }
                relayout = true;
            }
        }
        self.dirty.layout |= relayout;
        relayout
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PageSession, RuntimeEvent};
    use makepad_web_net::MockTransport;
    use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent};

    #[test]
    fn remembered_size_per_axis_contain_size_and_disconnect_forget() {
        let axes = RememberedAxes { offscreen: false, inline: None, block: Some(0.) };
        assert_eq!(axes.encode().map(RememberedAxes::decode), Some(axes));
        let mut page = PageSession::with_transport(Size::new(200., 100.), Default::default(), MockTransport::default());
        let html = "<!doctype html><div id=t style='width:fit-content;contain:size;contain-intrinsic-width:auto 37px;contain-intrinsic-height:12px'><div style='width:80px;height:40px'></div></div><iframe id=f srcdoc='<div id=child style=&quot;width:42px;contain-intrinsic-width:auto 3px&quot;></div>'></iframe>";
        page.handle_command(PageCommand::LoadHtml { base_url: "about:blank".into(), html: html.into() }, &mut FixedTextMeasurer);
        let doc = page.host.page.doc;
        let t = page.host.page.dom.get_element_by_id(doc, "t").expect("test target");
        page.host.sync_rendered_sizes();
        let size = page.host.page.pictures.remembered.get(&t).copied();
        assert_eq!(size.map(RememberedAxes::decode), Some(RememberedAxes { offscreen: false, inline: Some(37.), block: None }));
        let eval = |page: &mut PageSession, source: &str| {
            page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer)
                .into_iter().find_map(|e| match e {
                    RuntimeEvent::Page(PageEvent::EvalResult { ok: true, value, .. }) => Some(value),
                    _ => None,
                }).expect("successful evaluation")
        };
        assert_eq!(eval(&mut page, "var t=document.getElementById('t'); t.style.containIntrinsicWidth='auto 19px'; var w=t.clientWidth; t.style.contentVisibility='hidden'; t.style.containIntrinsicHeight='auto 9px'; [w,t.clientWidth,t.clientHeight].join(',')"), "19,37,9");
        let iframe = page.host.page.dom.get_element_by_id(doc, "f").expect("test iframe");
        let Some(frame) = page.host.frames.by_iframe.get(&iframe) else { panic!("missing child document") };
        let child_doc = frame.doc;
        let child = page.host.page.dom.get_element_by_id(child_doc, "child").expect("child box");
        let remembered = page.host.page.pictures.remembered.get(&child).copied();
        assert_eq!(remembered.map(RememberedAxes::decode), Some(RememberedAxes { offscreen: false, inline: Some(42.), block: None }));
        eval(&mut page, r#"var nested = f.contentDocument.createElement('iframe'); nested.id = 'nested';
            nested.srcdoc = '<div id=leaf style="contain-intrinsic-width:auto 3px"></div>';
            f.contentDocument.body.appendChild(nested); 'ok'"#);
        let nested = page.host.page.dom.get_element_by_id(child_doc, "nested").expect("nested iframe");
        let Some(frame) = page.host.frames.by_iframe.get(&nested) else { panic!("missing nested document") };
        let leaf = page.host.page.dom.get_element_by_id(frame.doc, "leaf").expect("nested box");
        assert!(page.host.page.pictures.remembered.contains_key(&leaf));
        eval(&mut page, "t.remove(); document.getElementById('f').remove(); 'ok'");
        page.host.sync_rendered_sizes();
        assert!(!page.host.page.pictures.remembered.contains_key(&t));
        assert!(!page.host.page.pictures.remembered.contains_key(&child));
        assert!(!page.host.page.pictures.remembered.contains_key(&leaf), "a retained nested frame must not restore a detached box's size");
    }
}

#[cfg(test)]
#[path = "b2e_runtime_tests.rs"]
mod b2e_tests;
