//! A tile hosting an in-process module instance (aicontrol.md §3).
//!
//! Where `MpRunView` presents a child process's swapchain, this widget
//! draws an instance's ROOT — a widget minted inside the instance's own
//! splash isolate by `module_host.rs` — as a subtree of the desk, at the
//! rect the layout gives the tile. Pointer events reach the root as they
//! reach any widget (coordinates stay absolute: `Area` hit-testing is
//! `Cx`-absolute); keys reach it only while the window manager's focus is
//! on this tile, which is the gate a process tile gets from its swapchain
//! forwarding and a module tile has to make explicit. A press inside the
//! tile tells the WM to focus it, the way a press on a process tile does.
//!
//! The root is set by the host after `create` and cleared BEFORE the
//! instance's isolate is freed: the tile outlives the instance by its
//! close animation, and a widget whose heap is gone must not be drawn.
//!
//! The instance draws into a texture of its own (`WindowFrame`): its root,
//! every list it lifts as an overlay, the gauss pyramid those may ask for
//! — all inside that texture's pass tree, nothing in the window's overlay
//! slot — and the tile presents the texture. On the phone the desk is
//! already recording the tile into such a texture (a card, a home tile,
//! the full screen); then the instance draws straight into that one.
//!
//! The texture is kept while nothing in it asks to be drawn, however often the desk around it
//! draws: a still app beside a running one costs its one quad (`Recorded`). As with any
//! retained list, what changes a widget redraws it; input the root sees records it again
//! without being asked.
//!
//! The tile is also the fault line. A root that panics — in an event, in
//! its draw — is caught HERE, not by the platform's last-resort catcher:
//! the isolate scope and the script VM come back on their own on the way
//! up (`with_isolate`, `with_vm`), the tile cuts the draw stacks back to
//! where its own draw stood, lets go of the root, shows "crashed" in the
//! instance's place and tells the WM, which tears the instance down in
//! the host's order. The desk, the other tiles and the phone shell never
//! see the panic.

use crate::window_frame::WindowFrame;
use makepad_app_host::ClientId;
use crate::module_host::as_client;
use crate::run_view::MpRunViewAction;
use crate::tile::{draw_parts, TileHost};
use makepad_widgets::gauss_view::CaptureGauss;
use makepad_widgets::widget_async::with_isolate;
use makepad_widgets::*;
use std::panic::{catch_unwind, AssertUnwindSafe};

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*

    set_type_default() do #(DrawModuleCapture::script_shader(vm)) {
        ..mod.draw.DrawQuad
        image: texture_2d(float)
        opacity: 1.0
        pixel: fn() { return self.image.sample(self.pos) * self.opacity }
    }

    mod.widgets.MpModuleViewBase = #(MpModuleView::register_widget(vm))

    mod.widgets.MpModuleView = set_type_default() do mod.widgets.MpModuleViewBase {
        width: Fill
        height: Fill
        // The instance's ground: the theme's window background, so a root
        // that paints only its own chrome still sits on the desk's colour.
        draw_bg +: { color: mod.wm_theme.background }
        // What a tile says in the instance's place once its root panicked;
        // its ink is chosen against the instance's ground at draw time.
        draw_crash +: {
            text_style: theme.font_regular
            text_style.font_size: 15
        }
    }
}

/// What a panic said, for the log and the WM's action.
fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "panic".to_string()
    }
}

/// What a recording of the instance was made for: it stands for no other.
#[derive(Clone, Copy, PartialEq)]
struct Recorded {
    rect: Rect,
    root_size: Vec2d,
    dpi: f64,
    ground: Vec4f,
    focused: bool,
}

/// An instance's whole texture, premultiplied, square on its tile.
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawModuleCapture {
    #[deref] draw_super: DrawQuad,
    #[live] pub opacity: f32,
}

#[derive(Script, ScriptHook, WidgetRef, WidgetRegister)]
pub struct MpModuleView {
    #[uid]
    uid: WidgetUid,
    #[source]
    source: ScriptObjectRef,
    #[walk]
    walk: Walk,
    #[layout]
    layout: Layout,
    #[live]
    draw_bg: DrawColor,
    /// The instance's texture, presented by this quad — on a desk that is
    /// not already recording the tile into a texture of the host's.
    #[live]
    draw_capture: DrawModuleCapture,
    #[live]
    draw_crash: DrawText,
    /// The root panicked, with what it said: the tile shows "crashed" in
    /// its place until the WM has torn the instance down.
    #[rust]
    crashed: Option<String>,
    #[rust]
    frame: Option<WindowFrame>,
    /// What `frame` holds, while it may be shown again as it is.
    #[rust]
    recorded: Option<Recorded>,
    /// The last drawing (`Cx::drawing_id`) that showed the tile. A redraw asked while the desk
    /// passes the tile over is gone by its next turn, so a recording outlives no such gap.
    #[rust]
    shown_in: u64,
    #[rust]
    root: Option<WidgetRef>,
    #[rust]
    client: Option<ClientId>,
    /// The isolate the root was minted in: installed on `Cx` around every
    /// draw and every event the root sees, so its lazily made children,
    /// first-draw shader compiles and callbacks resolve in their own heap.
    #[rust]
    vm_id: SplashVmId,
    #[rust]
    area: Area,
    /// FOCUS RULE (see `MpRunView`): a preview never takes the keyboard.
    #[rust(true)]
    takes_key_focus: bool,
    /// The WM's focus is on this tile: keys reach the root.
    #[rust]
    focused: bool,
    /// The root has drawn at least once.
    #[rust]
    drawn: bool,
    /// The popin fade the desk drives; a module tile has no frozen frame to
    /// fade, so the ground follows it and the root draws solid.
    #[rust(1.0f32)]
    fade: f32,
    /// What of the instance its next draw shows (`set_visible_parts`).
    #[rust]
    parts: Option<Vec<Rect>>,
}

impl MpModuleView {
    /// Seat an instance's root here. The WM's view of the client is set
    /// with it so a press can name the tile to focus.
    pub fn set_root(&mut self, cx: &mut Cx, client: ClientId, vm_id: SplashVmId, root: WidgetRef) {
        cx.widget_tree_insert_child(self.uid, id!(root), root.clone());
        self.root = Some(root);
        self.client = Some(client);
        self.vm_id = vm_id;
        self.drawn = false;
        self.recorded = None;
        self.crashed = None;
        self.draw_bg.redraw(cx);
    }

    /// The keyboard is (as far as can be told) on a widget of this tile's
    /// root. A module's widgets claim the key focus themselves, so there is
    /// no one area to compare as `MpRunView` does; they draw in the tile's
    /// draw list inside its rect, so a focused area that does both counts
    /// as ours. A field elsewhere (another tile, the bar, a flyout away
    /// from this tile) keeps the keyboard.
    fn holds_key_focus(&self, cx: &Cx) -> bool {
        let key = cx.key_focus();
        if key == Area::Empty || !key.is_valid(cx) || !self.area.is_valid(cx) {
            return false;
        }
        key.draw_list_id().is_some()
            && key.draw_list_id() == self.area.draw_list_id()
            && self.area.rect(cx).contains(key.rect(cx).center())
    }

    /// The tile is on screen, with `abs` on it.
    fn shows(&self, cx: &Cx, abs: Vec2d) -> bool {
        self.area.is_valid(cx) && self.area.rect(cx).contains(abs)
    }

    /// What the root's panic said, once it has.
    pub fn crashed(&self) -> Option<&str> {
        self.crashed.as_deref()
    }

    /// The root panicked in `what` (an event, its draw): let go of it —
    /// nothing draws or dispatches to it again — and tell the WM, which
    /// tears the instance down in the host's order.
    fn crash(&mut self, cx: &mut Cx, what: &str, payload: Box<dyn std::any::Any + Send>) {
        let message = panic_message(&*payload);
        error!("wm: module instance for client {:?} panicked in {what}: {message}", self.client);
        self.root = None;
        self.recorded = None;
        self.focused = false;
        self.crashed = Some(message.clone());
        if let Some(client) = self.client {
            cx.widget_action(self.uid, MpRunViewAction::Crashed { client, message });
        }
        self.draw_bg.redraw(cx);
    }

    /// Drop the root — called by the host right before the instance's
    /// isolate is freed. The tile keeps drawing its ground through the
    /// close animation, nothing else.
    pub fn clear_root(&mut self, cx: &mut Cx) {
        self.root = None;
        self.recorded = None;
        self.focused = false;
        self.draw_bg.redraw(cx);
    }

    pub fn root(&self) -> Option<WidgetRef> {
        self.root.clone()
    }

    /// Draws the instance: into its own frame (`own`), or the one its tile is recorded into.
    fn record(&mut self, cx: &mut Cx2d, scope: &mut Scope, client: ClientId, root: &WidgetRef, rect: Rect, own: bool) {
        if own {
            let frame = self.frame.get_or_insert_with(|| WindowFrame::new_with_name(cx, "wm_module_tile"));
            frame.begin(cx, rect);
        }
        self.draw_bg.draw_abs(cx, rect);
        // The root draws under a catch: what its panic leaves open on the
        // draw context — turtles, lists, passes, an overlay, a capture —
        // is cut back to here, so the frame the tile began still ends.
        let mark = cx.unwind_mark();
        let captures = CaptureGauss::scope_depth(cx);
        let vm_id = self.vm_id;
        let drawn = as_client(cx, client, |cx| catch_unwind(AssertUnwindSafe(|| {
            with_isolate(cx, vm_id, |cx| {
                root.draw_walk_all(cx, scope, if own { Walk::abs_rect(rect) } else { Walk::fill() })
            })
        })));
        if let Err(payload) = drawn {
            cx.unwind_to(mark);
            CaptureGauss::unwind_scope_to(cx, captures);
            self.crash(cx, "its draw", payload);
            self.draw_crashed(cx, rect);
        }
        self.drawn = true;
        if own {
            self.frame.as_mut().unwrap().end(cx);
        }
    }

    /// "crashed", centred in the tile, in whichever ink reads on the
    /// instance's ground (its theme's window colour, light or dark).
    fn draw_crashed(&mut self, cx: &mut Cx2d, rect: Rect) {
        if self.crashed.is_none() {
            return;
        }
        let ground = self.draw_bg.color;
        let luminance = 0.299 * ground.x + 0.587 * ground.y + 0.114 * ground.z;
        self.draw_crash.color = if luminance > 0.5 { vec4(0.11, 0.11, 0.12, 1.0) } else { vec4(0.94, 0.94, 0.96, 1.0) };
        cx.begin_turtle(Walk::abs_rect(rect), Layout { align: Align { x: 0.5, y: 0.5 }, ..Layout::flow_down() });
        self.draw_crash.draw_walk(cx, Walk::fit(), Align::default(), "crashed");
        cx.end_turtle();
    }
}

impl TileHost for MpModuleView {
    fn client(&self) -> Option<ClientId> {
        self.client
    }

    fn set_status_line(&mut self, _cx: &mut Cx, _line: &str) {
        // A module has no build, no exec scan, no stdout: nothing to show.
    }

    /// The WM's focus lands here: keys may reach the root from now on.
    /// The widget INSIDE that holds the keyboard is the root's own affair
    /// — a cell the person clicked, a text field — so this never moves
    /// the key focus itself (a process tile must, to forward keys; a
    /// module's widgets are in this very tree and claim it themselves).
    fn focus_keyboard(&mut self, cx: &mut Cx) -> bool {
        if !self.takes_key_focus {
            return true;
        }
        if !self.area.is_valid(cx) {
            return false;
        }
        self.focused = true;
        true
    }

    fn release_keyboard(&mut self, cx: &mut Cx) {
        let held = self.focused && self.holds_key_focus(cx);
        self.focused = false;
        // Whatever inside held the keyboard must let go too, or a field in
        // a tile behind the pane would keep eating keys. Only when it is
        // ours (as `MpRunView` checks `has_key_focus`): a field in a menu,
        // flyout or another tile keeps it.
        if held {
            cx.set_key_focus(Area::Empty);
        }
    }

    fn set_takes_key_focus(&mut self, on: bool) {
        self.takes_key_focus = on;
    }

    fn set_remote_cursor(&mut self, _cx: &mut Cx, _cursor: MouseCursor) {}

    fn has_frame(&self) -> bool {
        self.drawn
    }

    fn arrival_fade(&self) -> f32 {
        1.0
    }

    fn set_target_size(&mut self, _size: Option<Vec2d>) {}

    /// The instance is drawn over its ground, whose colour is set opaque.
    fn opaque(&self) -> bool {
        self.root.is_some() && self.drawn && self.fade >= 1.0 && self.draw_bg.color.w >= 1.0
    }

    fn set_visible_parts(&mut self, parts: Option<Vec<Rect>>) {
        self.parts = parts;
    }

    fn set_close_crop(&mut self, _crop: Option<(Vec2d, Vec2d)>) {}

    fn set_fade(&mut self, fade: f32) {
        self.fade = fade;
    }
}

impl WidgetNode for MpModuleView {
    fn widget_uid(&self) -> WidgetUid {
        self.uid
    }

    fn walk(&mut self, _cx: &mut Cx) -> Walk {
        self.walk
    }

    fn area(&self) -> Area {
        self.area
    }

    fn redraw(&mut self, cx: &mut Cx) {
        self.draw_bg.redraw(cx);
    }

    /// The tile is the edge of another app: the root under it was minted in the instance's
    /// isolate, in that isolate's heap, and its widgets' names are the instance's own. A lookup
    /// by name from the host's tree (`ui.widget(cx, ids!(bar))`) stops here, so it never answers
    /// with a widget of the instance -- whose script objects the host's VM cannot use -- in
    /// place of the host's own or of nothing. The host reaches the instance through its root.
    fn search_scope(&self) -> bool {
        true
    }
}

impl Widget for MpModuleView {
    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        let (Some(root), Some(client)) = (self.root.clone(), self.client) else {
            return;
        };
        // Keys only while the WM focus is here: a text field inside a tile
        // in the background must not eat what the person types elsewhere.
        if matches!(event, Event::KeyDown(_) | Event::KeyUp(_) | Event::TextInput(_)) && !self.focused {
            return;
        }
        let input = match event {
            Event::KeyDown(_) | Event::KeyUp(_) | Event::TextInput(_) => true,
            Event::MouseDown(e) => self.shows(cx, e.abs),
            Event::MouseUp(e) => self.shows(cx, e.abs),
            Event::Scroll(e) => self.shows(cx, e.abs),
            Event::TouchUpdate(e) => e.touches.iter().any(|t| self.shows(cx, t.abs)),
            _ => false,
        };
        if input {
            self.recorded = None;
        }
        let press = match event {
            Event::MouseDown(e) => Some(e.abs),
            Event::TouchUpdate(e) => e.touches.iter().find(|t| t.state == makepad_widgets::makepad_platform::event::TouchState::Start).map(|t| t.abs),
            _ => None,
        };
        if let Some(abs) = press {
            if self.shows(cx, abs) {
                // The WM moves focus here (and back to us through
                // `focus_keyboard`), exactly as for a process tile.
                cx.widget_action(self.uid, MpRunViewAction::Clicked { client });
            }
        }
        let vm_id = self.vm_id;
        let handled = as_client(cx, client, |cx| catch_unwind(AssertUnwindSafe(|| {
            with_isolate(cx, vm_id, |cx| root.handle_event(cx, event, scope))
        })));
        if let Err(payload) = handled {
            self.crash(cx, "an event", payload);
        }
    }

    fn draw_walk(&mut self, cx: &mut Cx2d, scope: &mut Scope, walk: Walk) -> DrawStep {
        cx.begin_turtle(walk, self.layout);
        let rect = cx.turtle().rect();
        let parts = self.parts.take();
        // The ground is painted first, at z 0, into a pass that has a depth
        // buffer — and an instance that orders its own ink in depth draws
        // BELOW z 0 too (the map's ground at -50, its tilted tiles around
        // -24). A ground that wrote depth would win the LessEqual test
        // against all of that and show nothing but itself: paint order is
        // its whole claim, so it never writes depth.
        self.draw_bg.draw_vars.options.depth_write = false;
        let Some((root, client)) = self.root.clone().zip(self.client) else {
            self.draw_bg.draw_abs(cx, rect);
            self.draw_crashed(cx, rect);
            cx.end_turtle_with_area(&mut self.area);
            return DrawStep::done();
        };
        // The ground is the instance's OWN background — its theme's
        // `color_bg_app`, what its own window would clear to — never the
        // desk's colour: a light-theme app that leaves its ground showing
        // put its dark ink on the desk's dark ground (the clock's title).
        if let Some(ground) = cx.cx.with_script_vm_id(self.vm_id, |vm| {
            let theme = vm.module(id!(theme));
            vm.value(theme, id!(color_bg_app)).as_color()
        }) {
            self.draw_bg.color = vec4(((ground >> 24) & 0xff) as f32 / 255.0, ((ground >> 16) & 0xff) as f32 / 255.0, ((ground >> 8) & 0xff) as f32 / 255.0, 1.0);
        }
        // Inside a host capture the texture being recorded IS the
        // instance's; otherwise the tile opens the instance's own.
        let own = !CaptureGauss::inside_capture(cx) && rect.size.x >= 1.0 && rect.size.y >= 1.0;
        let recording = Recorded {
            rect,
            root_size: cx.owning_window_or_root_pass_size(),
            dpi: cx.owning_window_dpi_factor(),
            ground: self.draw_bg.color,
            focused: self.focused,
        };
        let drawing = cx.drawing_id();
        let kept = own && self.recorded == Some(recording) && drawing - self.shown_in <= 1
            && self.frame.as_mut().is_some_and(|frame| frame.keep(cx));
        self.shown_in = drawing;
        if !kept {
            self.recorded = own.then_some(recording);
            self.record(cx, scope, client, &root, rect, own);
        }
        if own {
            let frame = self.frame.as_ref().unwrap();
            self.draw_capture.draw_vars.set_texture(0, frame.texture());
            self.draw_capture.opacity = self.fade;
            let draw_capture = &mut self.draw_capture;
            draw_parts(cx, parts.as_deref(), |cx| draw_capture.draw_abs(cx, rect));
        }
        cx.end_turtle_with_area(&mut self.area);
        DrawStep::done()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_widgets::makepad_script::script;
    use makepad_widgets::widget_tree::set_ui_root;

    /// An app that asks for nothing is recorded once, however often the desk draws. A redraw of a
    /// widget in it, input on it, and another size, focus or root each record it again at once; so
    /// does its return after a drawing without it.
    #[test]
    fn a_still_module_is_recorded_once_and_again_when_it_changes() {
        use makepad_widgets::makepad_draw::cx_draw::CxDraw;
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let vm_id = cx.alloc_splash_vm();
        let mut view = cx.with_vm(|vm| {
            makepad_widgets::script_mod(vm);
            vm.eval(script! { mod.wm_theme = { background: #000 } true });
            crate::module_view::script_mod(vm);
            MpModuleView::script_from_value(vm, NIL)
        });
        let root = with_isolate(&mut cx, vm_id, |cx| cx.with_vm(|vm| {
            let ui = vm.eval(script! {
                use mod.prelude.widgets.*
                View{ inner := View{ show_bg: true, width: 20, height: 20 } }
            });
            WidgetRef::script_from_value(vm, ui)
        }));
        view.set_root(&mut cx, 1, vm_id, root.clone());
        let window = DrawPass::new(&mut cx);
        window.set_size(&mut cx, dvec2(1280.0, 800.0));
        let mut desk = DrawList2d::new(&mut cx);
        // One drawing of the desk, with what was asked for so far: whether it recorded the app.
        let mut draw = |cx: &mut Cx, view: &mut MpModuleView, size: Option<f64>| {
            let event = std::mem::take(&mut cx.new_draw_event);
            let recorded = |cx: &Cx, view: &MpModuleView| {
                view.frame.as_ref().and_then(|f| cx.passes[f.pass_id()].main_draw_list_id).map(|list| cx.draw_lists[list].redraw_id)
            };
            let before = recorded(cx, view);
            let mut draw = CxDraw::new(cx, &event);
            draw.begin_pass(&window, Some(1.0));
            {
                let mut cx = Cx2d::new(&mut draw);
                desk.begin_always(&mut cx);
                cx.begin_root_turtle(dvec2(1280.0, 800.0), Layout::flow_overlay());
                if let Some(size) = size {
                    let walk = Walk::abs_rect(Rect { pos: dvec2(10.0, 10.0), size: dvec2(size, 200.0) });
                    let _ = view.draw_walk(&mut cx, &mut Scope::empty(), walk);
                }
                cx.end_pass_sized_turtle();
                desk.end(&mut cx);
            }
            draw.end_pass(&window);
            drop(draw);
            recorded(cx, view) != before
        };
        let still = |cx: &mut Cx, view: &mut MpModuleView, draw: &mut dyn FnMut(&mut Cx, &mut MpModuleView, Option<f64>) -> bool, size| {
            for _ in 0..3 { assert!(!draw(cx, view, size), "nothing in it changed"); }
            let frame = view.frame.as_ref().unwrap().pass_id();
            assert!(!matches!(cx.passes[frame].parent, CxDrawPassParent::None), "its pass stays in the tree");
        };
        let size = Some(300.0);
        assert!(draw(&mut cx, &mut view, size));
        still(&mut cx, &mut view, &mut draw, size);

        root.widget(&cx, ids!(inner)).redraw(&mut cx);
        assert!(draw(&mut cx, &mut view, size), "a widget in it asked");
        still(&mut cx, &mut view, &mut draw, size);

        let press = |abs| Event::MouseDown(MouseDownEvent {
            abs, button: MouseButton::PRIMARY, window_id: CxWindowPool::id_zero(), modifiers: Default::default(), handled: Default::default(), time: 0.0,
        });
        view.handle_event(&mut cx, &press(dvec2(900.0, 700.0)), &mut Scope::empty());
        still(&mut cx, &mut view, &mut draw, size);
        view.handle_event(&mut cx, &press(dvec2(50.0, 50.0)), &mut Scope::empty());
        assert!(draw(&mut cx, &mut view, size), "input on it");
        still(&mut cx, &mut view, &mut draw, size);

        let wide = Some(400.0);
        assert!(draw(&mut cx, &mut view, wide), "another size");
        still(&mut cx, &mut view, &mut draw, wide);
        view.focus_keyboard(&mut cx);
        assert!(draw(&mut cx, &mut view, wide), "focus");
        still(&mut cx, &mut view, &mut draw, wide);

        assert!(!draw(&mut cx, &mut view, None));
        assert!(draw(&mut cx, &mut view, wide), "back after a drawing without it");
        view.set_root(&mut cx, 1, vm_id, root.clone());
        assert!(draw(&mut cx, &mut view, wide), "another root");

        view.clear_root(&mut cx);
        drop(root);
        cx.free_splash_vm(vm_id);
    }

    /// A root that panics while it captures actions ends as crashed. The panic stays in the tile,
    /// and the actions queued before the event stay in `Cx`, first and in order.
    #[test]
    fn a_panic_in_captured_actions_stays_in_the_tile() {
        struct Root(WidgetUid);
        impl ScriptApply for Root {}
        impl WidgetNode for Root {
            fn widget_uid(&self) -> WidgetUid { self.0 }
            fn walk(&mut self, _: &mut Cx) -> Walk { Walk::default() }
            fn area(&self) -> Area { Area::Empty }
            fn redraw(&mut self, _: &mut Cx) {}
        }
        impl Widget for Root {
            fn handle_event(&mut self, cx: &mut Cx, _: &Event, _: &mut Scope) {
                cx.capture_actions(|_| panic!("in a capture"));
            }
            fn draw_walk(&mut self, _: &mut Cx2d, _: &mut Scope, _: Walk) -> DrawStep { DrawStep::done() }
        }

        let mut cx = Cx::new(Box::new(|_, _| {}));
        let vm_id = cx.alloc_splash_vm();
        let mut view = cx.with_vm(|vm| {
            makepad_widgets::script_mod(vm);
            vm.eval(script! { mod.wm_theme = { background: #000 } true });
            crate::module_view::script_mod(vm);
            MpModuleView::script_from_value(vm, NIL)
        });
        view.set_root(&mut cx, 1, vm_id, WidgetRef::new_with_inner(Box::new(Root(WidgetUid::new()))));
        let actions = cx.capture_actions(|cx| {
            for n in 0..3u32 { cx.action(n); }
            view.handle_event(cx, &Event::Signal, &mut Scope::empty());
        });
        assert_eq!(view.crashed(), Some("in a capture"));
        let before: Vec<_> = actions.iter().map_while(|a| a.downcast_ref::<u32>().copied()).collect();
        assert_eq!(before, [0, 1, 2], "queued before the event");
        assert!(view.root().is_none());
        assert!(actions.iter().filter_map(|a| a.as_widget_action()).any(|a| matches!(a.cast(), MpRunViewAction::Crashed { client: 1, .. })), "the WM is told");
        cx.free_splash_vm(vm_id);
    }

    /// The window manager finds its own widgets by name across its whole tree, and an
    /// in-process app on a tile has widgets of its own with the same names (the weather app
    /// has a `bar` beside the WM's). A lookup from the host stops at the tile: it answers with
    /// the host's widget, and an apply to that widget evaluates in the host's VM. The host's
    /// lookup used to walk into the tile and answer with the app's `bar`, an object of the
    /// app's isolate heap, and the host's apply to it panicked ("value from heap 4 used in
    /// heap 1"), once a frame, on a phone home screen with that app's tile.
    #[test]
    fn a_hosts_lookup_by_name_stops_at_a_module_tile() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let host = cx.with_vm(|vm| {
            makepad_widgets::script_mod(vm);
            vm.eval(script! { mod.wm_theme = { background: #000 } true });
            crate::module_view::script_mod(vm);
            let ui = vm.eval(script! {
                use mod.prelude.widgets.*
                use mod.widgets.*
                View{
                    tile := MpModuleView{}
                    bar := View{height: 10}
                }
            });
            WidgetRef::script_from_value(vm, ui)
        });
        set_ui_root(&mut cx, &host);
        let host_bar = host.child(id!(bar)).widget_uid();
        assert_ne!(host_bar, WidgetUid(0), "the host has its own bar");
        // The app's root, minted in its own isolate, with a `bar` of its own.
        let vm_id = cx.alloc_splash_vm();
        let root = with_isolate(&mut cx, vm_id, |cx| {
            cx.with_vm(|vm| {
                let ui = vm.eval(script! {
                    use mod.prelude.widgets.*
                    View{ bar := View{height: 20} }
                });
                WidgetRef::script_from_value(vm, ui)
            })
        });
        let app_bar = root.child(id!(bar)).widget_uid();
        assert_ne!(app_bar, WidgetUid(0), "the app has a bar");
        let tile = host.child(id!(tile));
        tile.borrow_mut::<MpModuleView>().unwrap().set_root(&mut cx, 1, vm_id, root.clone());

        let mut found = host.widget(&cx, ids!(bar));
        assert_eq!(found.widget_uid(), host_bar, "the host's lookup answers with the host's own bar, not the app's ({app_bar:?})");
        // the app still finds its own, from its root
        assert_eq!(root.widget(&cx, ids!(bar)).widget_uid(), app_bar);
        // and the host's apply to what it found evaluates in the host's heap
        script_apply_eval!(cx, found, {
            height: 30
        });

        tile.borrow_mut::<MpModuleView>().unwrap().clear_root(&mut cx);
        drop(root);
        cx.free_splash_vm(vm_id);
    }
}
