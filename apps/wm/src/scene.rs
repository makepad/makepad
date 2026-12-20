//! WM-owned framebuffer transition. Detaching a cached render target freezes
//! pixels without readback or a second app/widget tree.
//!
//! The cache is what a transition fades out from, so the scene keeps it
//! wherever a switch can start. It costs a full-screen pass and a copy on
//! every painted frame, so a pointer drag, which repaints every frame and
//! which a switch cancels, draws straight into the window instead.
use makepad_widgets::*;
script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*
    mod.widgets.WmSceneBase = #(WmScene::register_widget(vm))
    mod.widgets.WmScene = set_type_default() do mod.widgets.WmSceneBase {
        width: Fill height: Fill flow: Overlay
        // Its own draw list either way; `WmScene::use_texture` picks the target.
        new_batch: true
        draw_bg +: {
            image: texture_2d(float)
            pixel: fn() { return self.image.sample(self.pos) }
        }
        draw_old +: {
            image: texture_2d(float)
            opacity: uniform(0.0)
            pixel: fn() { return self.image.sample(self.pos) * self.opacity }
        }
    }
}
#[derive(Script, ScriptHook, Widget)]
pub struct WmScene {
    #[deref]
    view: View,
    #[live]
    draw_old: DrawQuad,
    #[rust]
    frozen: Vec<(ViewTextureSnapshot, f32)>,
    #[rust]
    progress: f64,
    #[rust]
    next: NextFrame,
    #[rust]
    last: f64,
}
impl WmScene {
    /// A hosted application paints into a pass owned by its window capture,
    /// rather than into this view's draw-list tree.  Its redraw therefore
    /// cannot always invalidate the scene texture cache through the normal
    /// ancestor walk.  Force that cache to be rebuilt when a new frame is
    /// available so transparent captures and backdrop passes never reveal a
    /// previous scene underneath the current application.
    ///
    /// Only the scene's own draw list is recorded again: the views and cached
    /// textures inside it (the wallpaper) have not changed because a window
    /// presented, and keep their last recording.
    pub fn redraw_content(&mut self, cx: &mut Cx) {
        self.view.redraw_texture_cache();
        self.view.redraw_self(cx);
    }

    /// Like `redraw_content`, for pixels drawn into the scene by something
    /// other than the desk's own draws: everything under the view is redrawn.
    pub fn redraw_content_all(&mut self, cx: &mut Cx) {
        self.view.redraw_texture_cache();
        self.view.redraw(cx);
    }

    /// A pointer drag repaints the desk every frame and a switch cancels it,
    /// so it needs no frame to fade from; a running transition keeps its
    /// texture for the next rapid switch.
    fn wants_texture(&self, dragging: bool) -> bool {
        !self.frozen.is_empty() || !dragging
    }

    /// Render the scene into its texture, or straight into the window.
    fn use_texture(&mut self, cx: &mut Cx, texture: bool) {
        if self.view.texture_caching == texture {
            return;
        }
        self.view.texture_caching = texture;
        self.view.set_optimize(cx, if texture { ViewOptimize::Texture } else { ViewOptimize::DrawList });
        // The list moves between the texture's pass and the window's: record
        // it again in its new place, this frame.
        if let Some(list) = self.view.draw_list_id() {
            cx.redraw_list(list);
        }
    }

    pub fn cut(&mut self, cx: &mut Cx) {
        self.frozen.clear();
        self.progress = 1.0;
        self.last = 0.0;
        self.view.redraw(cx);
    }
    pub fn transition(&mut self, cx: &mut Cx) {
        // Only a texture the last frame painted is what is on screen.
        let frame = if self.view.texture_caching { self.view.take_texture_snapshot(cx) } else { None };
        if let Some(frame) = frame {
            let t = smooth(self.progress);
            for (_, weight) in &mut self.frozen {
                *weight *= 1.0 - t;
            }
            let weight = if self.frozen.is_empty() { 1.0 } else { t };
            self.frozen.push((frame, weight));
            self.frozen.retain(|(_, weight)| *weight > 0.001);
            // Keep GPU memory bounded during repeated rapid switches. The least
            // visible contribution is discarded, then the weights normalized.
            if self.frozen.len() > 6 {
                let i = self
                    .frozen
                    .iter()
                    .enumerate()
                    .min_by(|a, b| a.1 .1.total_cmp(&b.1 .1))
                    .unwrap()
                    .0;
                self.frozen.remove(i);
            }
            let sum: f32 = self.frozen.iter().map(|(_, w)| w).sum();
            for (_, weight) in &mut self.frozen {
                *weight /= sum;
            }
            self.progress = 0.0;
            self.last = 0.0;
            self.next = cx.new_next_frame();
        }
        self.view.redraw(cx);
    }
}
impl Widget for WmScene {
    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        // the frozen frames of a transition were GPU-only: the transition ends
        if let Event::GpuReset = event {
            self.frozen.clear();
        }
        if let Some(ne) = self.next.is_event(event) {
            let dt = if self.last == 0.0 {
                0.0
            } else {
                (ne.time - self.last).min(0.05)
            };
            self.last = ne.time;
            self.progress = (self.progress + dt / 0.65).min(1.0);
            if self.progress < 1.0 {
                self.next = cx.new_next_frame();
            } else {
                self.frozen.clear();
            }
            self.view.redraw(cx);
        }
        self.view.handle_event(cx, event, scope);
    }
    fn draw_walk(&mut self, cx: &mut Cx2d, scope: &mut Scope, walk: Walk) -> DrawStep {
        let dragging = scope.data.get::<crate::desk::WmState>().is_some_and(|s| !s.dragging.is_empty() || s.live_resize);
        self.use_texture(cx, self.wants_texture(dragging));
        self.view.draw_walk(cx, scope, walk)?;
        let t = smooth(self.progress);
        let mut accumulated = t;
        for (frame, weight) in &self.frozen {
            let contribution = weight * (1.0 - t);
            accumulated += contribution;
            self.draw_old.draw_vars.set_texture(0, frame.texture());
            self.draw_old.draw_vars.set_uniform(
                cx,
                live_id!(opacity),
                &[contribution / accumulated.max(0.00001)],
            );
            self.draw_old.draw_abs(cx, self.view.area().rect(cx));
        }
        if let Some(mut desk) = self.view.widget(cx, ids!(desk_row.desk)).borrow_mut::<crate::desk::WmDesk>() {
            desk.draw_vr_output(cx);
        }
        DrawStep::done()
    }
}

fn smooth(t: f64) -> f32 {
    let t = t as f32;
    t * t * (3.0 - 2.0 * t)
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_widgets::makepad_draw::cx_draw::CxDraw;

    /// One frame of the scene in a window-sized root pass, with the target
    /// `draw_walk` would pick; returns the cache's pass, once it has one.
    fn draw(cx: &mut Cx, scene: &mut WmScene, dragging: bool) -> Option<DrawPassId> {
        let size = dvec2(1280.0, 800.0);
        let root = DrawPass::new(cx);
        root.set_size(cx, size);
        let mut list = DrawList2d::new(cx);
        let texture = scene.wants_texture(dragging);
        scene.use_texture(cx, texture);
        let event = DrawEvent::default();
        let mut draw = CxDraw::new(cx, &event);
        draw.begin_pass(&root, Some(1.0));
        {
            let mut cx = Cx2d::new(&mut draw);
            list.begin_always(&mut cx);
            cx.begin_root_turtle(size, Layout::flow_overlay());
            scene.view.draw_walk_all(&mut cx, &mut Scope::empty(), Walk::fill());
            cx.end_pass_sized_turtle();
            list.end(&mut cx);
        }
        draw.end_pass(&root);
        drop(draw);
        let pass = scene.view.texture_cache_ids().map(|(pass, _)| pass);
        // The GPU painted it.
        if let Some(pass) = pass { cx.passes[pass].paint_dirty = false; }
        pass
    }

    #[test]
    fn a_drag_passes_through_and_a_switch_fades_from_a_painted_texture() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut scene = cx.with_vm(WmScene::script_new);
        // Dragging from the first frame: straight into the window, no cache.
        assert_eq!(draw(&mut cx, &mut scene, true), None);
        assert!(!scene.view.texture_caching);
        // At rest the scene paints its texture, and a switch freezes it.
        let cache = draw(&mut cx, &mut scene, false).expect("a cache at rest");
        assert!(scene.view.texture_caching);
        scene.transition(&mut cx);
        assert_eq!(scene.frozen.len(), 1);
        // The fade keeps the texture (for a rapid second switch) even under
        // a drag; the next cache is a new one.
        let next = draw(&mut cx, &mut scene, true).expect("a cache while fading");
        assert!(scene.view.texture_caching);
        assert_ne!(next, cache);
        // Faded out, a drag passes through again, and a switch made then
        // never fades from the texture the drag left stale.
        scene.cut(&mut cx);
        assert_eq!(draw(&mut cx, &mut scene, true), Some(next));
        assert!(!scene.view.texture_caching);
        scene.transition(&mut cx);
        assert!(scene.frozen.is_empty());
    }
}
