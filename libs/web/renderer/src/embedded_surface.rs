//! A child placement owns its resources, display list, render target and scroll state.
//! Its target survives parent redraws. Only a new child revision, resource change, or
//! child scroll repaints it.
use crate::{wt, CompositorFrame, CompositorState, DisplayListPainter, FrameInstallAction, WebResourceStore};
use crate::{draw_web_box::premultiplied, image_store::WebTexture, painter::Affine};
use makepad_widgets::{makepad_draw::render_target::{RenderTarget, RenderTargetFormat}, *};
use std::sync::Arc;

#[derive(Default)]
pub(crate) struct EmbeddedSurface {
    pub(crate) resources: WebResourceStore,
    pub(crate) epoch: u64,
    pub(crate) compositor: CompositorState,
    list: Option<Arc<wt::DisplayList>>,
    dirty: bool,
    gpu: Option<(RenderTarget, DisplayListPainter)>,
    pub(crate) texture: Option<WebTexture>,
}

impl EmbeddedSurface {
    pub(crate) fn update_resources(&mut self, epoch: u64) -> Option<&mut WebResourceStore> {
        if epoch < self.epoch { return None; }
        self.epoch = epoch;
        self.dirty = true;
        Some(&mut self.resources)
    }

    pub(crate) fn commit(&mut self, frame: CompositorFrame) -> bool {
        if frame.nav_epoch < self.epoch { return false; }
        let previous = self.compositor.committed.as_ref();
        if previous.is_some_and(|p| p.nav_epoch == frame.nav_epoch && p.frame_rev > frame.frame_rev) { return false; }
        let same = previous.is_some_and(|p| (p.nav_epoch, p.frame_rev) == (frame.nav_epoch, frame.frame_rev));
        let same_density = previous.is_some_and(|p| p.dpi == frame.dpi);
        let changed_scroll = self.compositor.displayed_scroll != frame.scroll_offset;
        let epoch = frame.nav_epoch;
        let FrameInstallAction::Install { scroll, .. } = self.compositor.on_frame_committed(frame) else { return false };
        self.epoch = epoch;
        if same && same_density && !changed_scroll && self.list.is_some() { return self.dirty; }
        let frame = self.compositor.committed.as_ref().unwrap();
        let mut list = frame.display_list.clone();
        if frame.can_shift_scroll && scroll != crate::web_surface::scroll_offset_of(&list) {
            makepad_web_paint::shift_display_list_root_scroll(Arc::make_mut(&mut list), &frame.shift_plan, 0, scroll, 1.);
        }
        self.list = Some(list);
        self.dirty = true;
        true
    }

    pub(crate) fn draw(&mut self, cx: &mut Cx2d) {
        let Some(list) = &self.list else { return };
        let Some(frame) = &self.compositor.committed else { return };
        if !self.dirty || frame.nav_epoch != self.epoch { return; }
        let size = dvec2(f64::from(list.viewport.width), f64::from(list.viewport.height));
        let requested = f64::from(frame.dpi);
        if !(requested.is_finite() && requested > 0. && size.x.is_finite() && size.y.is_finite() && size.x > 0. && size.y > 0.) { return; }
        let limits = crate::IMAGE_LIMITS;
        let pixels = (limits.max_decoded_bytes / cx.render_target_bytes_per_texel()) as f64;
        let dpi = requested.min(limits.max_dimension as f64 / size.x.max(size.y)).min((pixels / (size.x * size.y)).sqrt());
        if dpi < requested && self.gpu.is_none() { log!("web renderer: embedded surface drawn at reduced resolution"); }
        let (w, h) = Cx::pass_pixel_size(size, dpi);
        let px = (w.max(1) as u32, h.max(1) as u32);
        let (target, painter) = self.gpu.get_or_insert_with(|| {
            (RenderTarget::new(cx, "embedded web surface"), cx.with_vm(DisplayListPainter::script_new_with_default))
        });
        target.ensure_kept(cx, px, RenderTargetFormat::Bgra8);
        target.pass.set_size(cx, size);
        target.pass.set_color_texture(cx, &target.texture, DrawPassClearColor::ClearWith(vec4(0., 0., 0., 0.)));
        cx.make_child_pass(&target.pass);
        cx.begin_pass(&target.pass, Some(dpi));
        target.list.begin_always(cx);
        cx.begin_root_turtle(size, Layout::flow_overlay());
        painter.paint(cx, dvec2(0., 0.), list, &mut self.resources);
        let mut bars = Vec::new();
        list.scrollbars.paint(wt::Rect::new(0., 0., list.viewport.width, list.viewport.height), list.content_size, list.root_scroll(), &mut bars);
        if !bars.is_empty() { painter.draw_box.new_draw_call(cx); }
        for bar in &bars {
            let wt::DisplayItem::FillRect { rect, color, radii } = *bar else { continue };
            painter.draw_box.draw_fill(cx, Affine::IDENTITY, rect, radii, premultiplied(color, 1.), None);
        }
        cx.end_pass_sized_turtle();
        target.list.end(cx);
        cx.end_pass(&target.pass);
        self.texture = Some(WebTexture { texture: target.texture.clone(), width: px.0, height: px.1,
            generation: frame.frame_rev, flip_y: false });
        self.dirty = false;
    }
}
