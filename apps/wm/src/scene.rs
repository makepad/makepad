//! WM-owned framebuffer transition. Detaching a cached render target freezes
//! pixels without readback or a second app/widget tree.
//!
//! The cache is what a transition fades out from, so the scene keeps it
//! wherever a switch can start. It costs a full-screen pass and a copy on
//! every painted frame, so a pointer drag, which repaints every frame and
//! which a switch cancels, draws straight into the window instead.
//!
//! On MakepadOS that pass and copy are a large part of a frame, so there any
//! desktop that keeps repainting (a menu under the pointer, an animation)
//! draws straight into the window, and paints the cache once it holds still.
//! At rest the cache also keeps a cursor move, which repaints the window, to
//! one copy instead of the whole desktop.
use crate::tile::draw_parts;
use makepad_widgets::*;
script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*
    // The wallpaper's cached picture. `hidden` moves its quad off screen: the texture is painted,
    // and nothing of it shown here (`WallpaperLayer`).
    mod.widgets.WmWallpaperView = CachedView{
        draw_bg +: {
            hidden: instance(0.0)
            vertex: fn() {
                let dpi = self.draw_pass.dpi_factor
                let ceil_size = ceil(self.rect_size * dpi) / dpi
                let floor_pos = floor(self.rect_pos * dpi) / dpi
                self.scale = self.rect_size / ceil_size
                self.shift = (self.rect_pos - floor_pos) / ceil_size
                let away = vec2(self.hidden, self.hidden) * 1000000.0
                return self.clip_and_transform_vertex(self.rect_pos - away, self.rect_size)
            }
        }
    }
    mod.widgets.WallpaperLayerBase = #(WallpaperLayer::register_widget(vm))
    mod.widgets.WallpaperLayer = set_type_default() do mod.widgets.WallpaperLayerBase {
        width: Fill height: Fill flow: Overlay
    }
    mod.widgets.WallpaperShowBase = #(WallpaperShow::register_widget(vm))
    mod.widgets.WallpaperShow = set_type_default() do mod.widgets.WallpaperShowBase {
        width: 0 height: 0
    }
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
/// The wallpaper under the desk. Which parts of it show is known only once the desk has laid its
/// windows out, and the wallpaper comes before them in paint order: the layer paints the picture
/// into its cache and holds the place with an empty draw list, the desk says what shows
/// (`set_parts`), and the scene's last child fills the list in the same draw (`WallpaperShow`).
#[derive(Script, ScriptHook, Widget)]
pub struct WallpaperLayer {
    #[deref]
    view: View,
    #[rust]
    list: Option<DrawList2d>,
    /// What of the picture shows in this draw (None: all of it).
    #[rust]
    parts: Option<Vec<Rect>>,
}
impl WallpaperLayer {
    fn hide(&self, cx: &mut Cx, hidden: bool) {
        if let Some(mut picture) = self.view.child(id!(wallpaper)).borrow_mut::<View>() {
            picture.draw_bg.draw_vars.set_dyn_instance(cx, id!(hidden), &[hidden as u32 as f32]);
        }
    }

    /// The parts of the picture that show in this draw.
    pub fn set_parts(&mut self, parts: Vec<Rect>) {
        self.parts = Some(parts);
    }

    /// Fills the layer's place. Once in each draw of it, in the same pass and turtle.
    fn show(&mut self, cx: &mut Cx2d) {
        let Some(list) = &mut self.list else { return };
        let picture = self.view.child(id!(wallpaper));
        let bounds = picture.area().rect(cx);
        let Some(mut picture) = picture.borrow_mut::<View>() else { return };
        cx.draw_list_stack.push(list.id());
        draw_parts(cx, self.parts.take().as_deref(), |cx| { picture.draw_cached_texture(cx, bounds); });
        list.end(cx);
    }
}
impl Widget for WallpaperLayer {
    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        self.view.handle_event(cx, event, scope);
    }
    fn draw_walk(&mut self, cx: &mut Cx2d, scope: &mut Scope, walk: Walk) -> DrawStep {
        self.parts = None;
        self.hide(cx, true);
        self.view.draw_walk(cx, scope, walk)?;
        self.hide(cx, false);
        let list = self.list.get_or_insert_with(|| DrawList2d::new(cx));
        list.begin_always(cx);
        list.end(cx);
        DrawStep::done()
    }
}

/// The last child of the scene that holds `layer`: with the desk drawn, shows the wallpaper.
#[derive(Script, ScriptHook, Widget)]
pub struct WallpaperShow {
    #[uid]
    uid: WidgetUid,
    #[source]
    source: ScriptObjectRef,
    #[walk]
    walk: Walk,
    #[redraw]
    #[rust]
    area: Area,
    #[rust]
    pub layer: WidgetRef,
}
impl Widget for WallpaperShow {
    fn draw_walk(&mut self, cx: &mut Cx2d, _scope: &mut Scope, _walk: Walk) -> DrawStep {
        if let Some(mut layer) = self.layer.borrow_mut::<WallpaperLayer>() {
            layer.show(cx);
        }
        DrawStep::done()
    }
}

/// Frames of the desktop closer together than this (s) are motion.
const MOTION_GAP: f64 = 0.25;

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
    /// Whether a desktop in motion draws straight into the window.
    #[rust(cfg!(makepad_os))]
    direct_motion: bool,
    /// The last drawing of the desktop, and when it was.
    #[rust]
    drawing: u64,
    #[rust(f64::NEG_INFINITY)]
    drawn_at: f64,
    /// Paints the cache once a desktop drawn straight into the window holds still.
    #[rust]
    settle: Timer,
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
    fn wants_texture(&self, dragging: bool, moving: bool) -> bool {
        !self.frozen.is_empty() || !(dragging || moving)
    }

    /// The desktop is drawn at `now`: whether that is motion to draw straight into the window.
    /// The motion's last frame leaves the settle timer running.
    fn moves(&mut self, cx: &mut Cx, now: f64) -> bool {
        let moving = self.direct_motion && now - self.drawn_at < MOTION_GAP;
        self.drawn_at = now;
        cx.stop_timer(self.settle);
        self.settle = if moving { cx.start_timeout(MOTION_GAP) } else { Timer::empty() };
        moving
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
        if self.settle.is_event(event).is_some() {
            // Drawn again as a desktop at rest: into the cache.
            self.settle = Timer::empty();
            self.drawn_at = f64::NEG_INFINITY;
            self.redraw_content(cx);
        }
        self.view.handle_event(cx, event, scope);
    }
    fn draw_walk(&mut self, cx: &mut Cx2d, scope: &mut Scope, walk: Walk) -> DrawStep {
        // Once a frame: a walk a child interrupted goes on where it was.
        if self.drawing != cx.redraw_id {
            self.drawing = cx.redraw_id;
            let dragging = scope.data.get::<crate::desk::WmState>().is_some_and(|s| !s.dragging.is_empty() || s.live_resize);
            let now = cx.seconds_since_app_start();
            let moving = self.moves(cx, now);
            self.use_texture(cx, self.wants_texture(dragging, moving));
        }
        self.view.draw_walk(cx, scope, walk)?;
        let t = smooth(self.progress);
        let mut accumulated = t;
        for (frame, weight) in &self.frozen {
            let contribution = weight * (1.0 - t);
            accumulated += contribution;
            self.draw_old.draw_vars.set_texture(0, frame.texture());
            self.draw_old.draw_vars.set_uniform(
                cx,
                id!(opacity),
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

/// Records everything of the desktop `ui` but its `wallpaper` layer again.
pub fn redraw_over_wallpaper(cx: &mut Cx, ui: &WidgetRef) {
    for id in [ids!(body_column), ids!(gallery_holder), ids!(bar)] {
        ui.widget(cx, id).redraw(cx);
    }
    if let Some(mut scene) = ui.widget(cx, ids!(scene)).borrow_mut::<WmScene>() {
        scene.redraw_content(cx);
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
        let texture = scene.wants_texture(dragging, false);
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

    /// A desktop: a cached wallpaper under a body.
    fn desktop(cx: &mut Cx) -> WidgetRef {
        let ui = cx.with_vm(|vm| {
            makepad_widgets::script_mod(vm);
            crate::scene::script_mod(vm);
            let ui = vm.eval(script! {
                use mod.prelude.widgets.*
                use mod.widgets.*
                View{width: Fill height: Fill flow: Overlay
                    scene := WmScene{
                        wallpaper := CachedView{width: Fill height: Fill
                            ground := SolidView{width: Fill height: Fill}
                        }
                        body_column := View{width: Fill height: Fill new_batch: true
                            menu := SolidView{width: 100 height: 100}
                        }
                    }
                }
            });
            WidgetRef::script_from_value(vm, ui)
        });
        set_ui_root(cx, &ui);
        ui
    }

    /// Draws a frame of `ui` with what was asked to redraw, in a window-sized root pass.
    fn draw_ui(cx: &mut Cx, ui: &WidgetRef, root: &DrawPass, list: &mut DrawList2d) {
        let size = dvec2(1280.0, 800.0);
        root.set_size(cx, size);
        let event = std::mem::take(&mut cx.new_draw_event);
        let mut draw = CxDraw::new(cx, &event);
        draw.begin_pass(root, Some(1.0));
        {
            let mut cx = Cx2d::new(&mut draw);
            list.begin_always(&mut cx);
            cx.begin_root_turtle(size, Layout::flow_overlay());
            ui.draw_walk_all(&mut cx, &mut Scope::empty(), Walk::fill());
            cx.end_pass_sized_turtle();
            list.end(&mut cx);
        }
        draw.end_pass(root);
    }

    /// On MakepadOS a menu under the pointer costs the window's pass alone: the scene is not
    /// painted into its cache and copied, nor is the wallpaper. Once the desktop holds still, the
    /// cache is painted for the next cursor move or switch, once.
    #[test]
    fn a_desktop_in_motion_paints_no_full_screen_pass_but_the_window() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let ui = desktop(&mut cx);
        ui.widget(&cx, ids!(scene)).borrow_mut::<WmScene>().unwrap().direct_motion = true;
        let (root, mut list) = (DrawPass::new(&mut cx), DrawList2d::new(&mut cx));
        // Draws the desktop again, `after` s since the last time; answers whether the scene's and
        // the wallpaper's caches are painted for it.
        let mut frame = |cx: &mut Cx, after: f64| {
            let scene = ui.widget(cx, ids!(scene));
            let now = cx.seconds_since_app_start();
            scene.borrow_mut::<WmScene>().unwrap().drawn_at = now - after;
            redraw_over_wallpaper(cx, &ui);
            draw_ui(cx, &ui, &root, &mut list);
            let caches = [scene.borrow::<WmScene>().unwrap().view.texture_cache_ids(), ui.widget(cx, ids!(wallpaper)).borrow::<View>().unwrap().texture_cache_ids()];
            caches.map(|cache| cache.is_some_and(|(pass, _)| std::mem::take(&mut cx.passes[pass].paint_dirty)))
        };
        let scene = |cx: &mut Cx| ui.widget(cx, ids!(scene));
        assert_eq!(frame(&mut cx, 10.0), [true, true], "the first frame paints both");
        assert_eq!(frame(&mut cx, 10.0), [true, false], "a lone redraw goes to the cache");
        for _ in 0..3 {
            assert_eq!(frame(&mut cx, 0.0), [false, false], "a hover's frames paint the window alone");
        }
        let settle = scene(&mut cx).borrow::<WmScene>().unwrap().settle;
        assert!(!settle.is_empty(), "the motion's end is waited for");
        cx.new_draw_event = DrawEvent::default();
        scene(&mut cx).handle_event(&mut cx, &Event::Timer(TimerEvent { time: None, timer_id: settle.0 }), &mut Scope::empty());
        assert!(cx.new_draw_event.will_redraw(), "still: the desktop is drawn once more");
        assert_eq!(frame(&mut cx, f64::INFINITY), [true, false], "into the cache");
        assert!(scene(&mut cx).borrow::<WmScene>().unwrap().settle.is_empty(), "and then rests");
        // Elsewhere the copy is cheap and a switch fades from it, moving or not.
        scene(&mut cx).borrow_mut::<WmScene>().unwrap().direct_motion = false;
        assert_eq!(frame(&mut cx, 0.0), [true, false]);
    }

    /// A menu under the pointer, a window that opens: the desktop records again and the
    /// wallpaper, with the blur the glass holds of it, is not painted again.
    #[test]
    fn redrawing_the_desktop_leaves_the_wallpaper_painted() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let ui = desktop(&mut cx);
        let (root, mut list) = (DrawPass::new(&mut cx), DrawList2d::new(&mut cx));
        // Draws a frame; answers how often the wallpaper and the body have been recorded.
        let mut frame = |cx: &mut Cx, redraw: &dyn Fn(&mut Cx)| {
            redraw(cx);
            draw_ui(cx, &ui, &root, &mut list);
            [ids!(wallpaper), ids!(body_column)].map(|id| {
                let list = ui.widget(cx, id).borrow::<View>().unwrap().draw_list_id().unwrap();
                cx.draw_lists[list].redraw_id
            })
        };
        let first = frame(&mut cx, &|_| ());
        let [wallpaper, body] = frame(&mut cx, &|cx| redraw_over_wallpaper(cx, &ui));
        assert_eq!(wallpaper, first[0], "the wallpaper keeps its picture");
        assert!(body > first[1], "what is over it records again");
        let changed = frame(&mut cx, &|cx| ui.widget(cx, ids!(wallpaper)).redraw(cx));
        assert!(changed[0] > wallpaper, "a new wallpaper is painted");
    }
}
