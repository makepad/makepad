//! Modal — the layer that stops the page: a scrim over the whole window and
//! a content view on it.
//!
//! **Nothing under the scrim hears the pointer.** The modal is drawn over
//! widgets that the event is walked through before it, so a press claimed
//! when it reaches the modal has already been taken by whatever lay under
//! it: a list beside the page chose a row through the scrim. While it is
//! open the modal holds the sweep lock, which turns every other hit test
//! away, and lifts it only around its own content and scrim, the pairing
//! every popup in this crate uses. An overlay opened inside the content
//! stays above it.
//!
//! **The keyboard goes back where it was.** A handle to an area goes stale
//! the moment its list is drawn again, and the page under a modal is drawn
//! again all the time, so the place the keyboard came from is followed to
//! the handle it has when the modal closes.
//!
//! **A modal dropped while it is open lets go.** A page rebuilt under an
//! open modal (a theme or a story switch) takes the modal with it, and the
//! lock and the scroll block it held would otherwise stop the pointer and
//! the wheel for good; the next event releases them. A modal left open on a
//! page that is hidden lets go the same way, and takes both back when the
//! page is shown and draws it again.

use crate::{
    makepad_derive_widget::*,
    makepad_draw::*,
    makepad_platform::KeyCode,
    overlay_place::{names_nothing_drawn, orphan_sweep_locks},
    view::*,
    widget::*,
};

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*

    mod.widgets.ModalBase = #(Modal::register_widget(vm))

    // No `width`/`height`: a modal is an overlay and claims NO slot in its
    // parent's layout — `Modal::on_after_apply` pins the walk it reports
    // upward to `Walk::empty()`, and the overlay itself is sized by the pass
    // (see `Modal::draw_walk`). Declaring `Fill` here made the modal a
    // *deferred fill* of its parent, which took a share of the parent's
    // spare length whether or not the modal ever drew.
    mod.widgets.Modal = mod.widgets.ModalBase{
        flow: Overlay
        align: Center

        draw_bg +: {
            pixel: fn() {
                return vec4(0. 0. 0. 0.0)
            }
        }

        bg_view := View{
            width: Fill
            height: Fill
            show_bg: true
            draw_bg +: {
                color: uniform(#000000B3)
                /** the backdrop's fade, driven by `fade_ms` */
                fade: instance(1.0)
                pixel: fn() {
                    return vec4(self.color.x self.color.y self.color.z self.color.w * self.fade)
                }
            }
        }

        content := View{
            width: Fit
            height: Fit
            flow: Down
        }
    }

    // A modal over a blurred, slightly dimmed copy of the window behind it: the backdrop fades
    // in on `open` and out on `close` (`fade_ms`). Everything else is the Modal's: the content
    // card, Escape and a click outside dismiss, the pointer and keyboard stay in the card.
    mod.widgets.BlurModal = mod.widgets.Modal{
        fade_ms: 200
        bg_view := mod.widgets.GaussRoundedView{
            width: Fill
            height: Fill
            draw_bg +: {
                corner_radius: 0.0
                blur_level: 3.0
                edge_blur_level: 3.0
                lensing_effect: 0.0
                lensing_strength: 0.0
                lensing_width: 0.0
                tint_color: #000000
                tint_alpha: 0.2
                rim_alpha: 0.0
                border_alpha: 0.0
                inner_shadow_alpha: 0.0
                noise_strength: 0.0
            }
        }
    }
}

#[derive(Clone, Debug, Default)]
pub enum ModalAction {
    Dismissed,
    #[default]
    None,
}

impl ModalAction {
    /// Sent directly through a closing host's descendants, unlike the
    /// widget-tagged dismissal action observed by the application.
    pub(crate) fn is_dismissal(event: &Event) -> bool {
        matches!(event, Event::Actions(actions) if actions.iter().any(|action|
            matches!(action.downcast_ref::<Self>(), Some(Self::Dismissed))))
    }
}

#[derive(Script, Widget)]
pub struct Modal {
    #[source]
    source: ScriptObjectRef,

    #[deref]
    view: View,

    #[rust]
    draw_list: Option<DrawList2d>,

    #[live]
    draw_bg: DrawQuad,

    #[rust]
    is_open: bool,
    /// Held while open, so an Escape belongs to this modal rather than to whatever
    /// it was opened in front of. Kept even when `can_dismiss` is false: the modal
    /// still owns the press, it just declines to act on it.
    #[rust]
    cancel_scope: Option<CancelScope>,
    /// The content's area, carried across redraws.
    ///
    /// The keyboard is moved into this area, and a view hands out a fresh one
    /// on every redraw and migrates nothing — so without carrying it the
    /// focus would stop matching the moment the modal repainted.
    #[rust]
    content_area: Area,
    /// Set by `open`, spent by the first draw that gives the content an area, or that
    /// leaves the keyboard with a widget inside the content.
    #[rust]
    wants_focus: bool,
    /// Whether the modal can be dismissed via an external interaction, including:
    /// clicking outside the content view, pressing Escape, or performing
    /// the back navigational gesture (e.g., on Android).
    #[live(true)]
    can_dismiss: bool,
    /// Where the keyboard was when the modal opened.
    #[rust]
    restore_focus: SavedKeyFocus,
    /// How long the backdrop takes to fade in on `open` and out on `close`, in milliseconds; 0
    /// (the default) shows and hides it at once. The backdrop's draw reads the fade as the
    /// `fade` instance of its `draw_bg` (a scrim's alpha) or `layer_opacity` (a glass backdrop).
    #[live]
    fade_ms: f64,
    /// The backdrop's fade, 0..1, and the way it is moving (1 in, -1 out, 0 at rest).
    #[rust]
    fade: f32,
    #[rust]
    fade_dir: i8,
    #[rust]
    fade_last: Option<f64>,
    #[rust]
    fade_frame: Option<NextFrame>,
    /// Closed, but still drawn while the backdrop fades out.
    #[rust]
    closing: bool,
    /// Whether the modal holds the sweep lock, on `draw_bg`'s area.
    #[rust]
    locked: bool,
}

thread_local! {
    /// Scroll blocks whose modals were dropped while open. A widget is
    /// dropped where no `Cx` is at hand, so the blocks wait for the next
    /// event, as a dropped overlay's sweep locks do.
    static ORPHANED_BLOCKS: std::cell::RefCell<Vec<Area>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn orphan_scroll_blocks(areas: &[Area]) {
    let _ = ORPHANED_BLOCKS.try_with(|orphans| orphans.borrow_mut().extend_from_slice(areas));
}

/// Release every scroll block a dropped modal left behind, and every block
/// whose area is no longer drawn (a modal on a hidden page). The window does
/// this as each event reaches it, before anything can scroll; a modal does
/// it too, for a tree with no window above it. The blocks still drawn go
/// back in their order, and a modal drawn again re-asserts its own.
pub(crate) fn release_orphaned_scroll_blocks(cx: &mut Cx) {
    let orphans = ORPHANED_BLOCKS
        .try_with(|orphans| std::mem::take(&mut *orphans.borrow_mut()))
        .unwrap_or_default();
    for area in orphans {
        cx.unblock_scrolling_within_area(area);
    }
    let mut held = Vec::new();
    while let Some(top) = cx.fingers.blocked_scrolling_exception_area() {
        held.push(top);
        cx.unblock_scrolling();
    }
    for area in held.into_iter().rev() {
        if !names_nothing_drawn(cx, area) {
            cx.block_scrolling_except_within(area);
        }
    }
}

/// Whether two handles name the same drawn thing, however many redraws
/// apart: the identity the platform gives the owner of a lock or a block,
/// which leaves the `redraw_id` out.
fn same_slot(a: Area, b: Area) -> bool {
    match (a, b) {
        (Area::Instance(a), Area::Instance(b)) => {
            a.draw_list_id == b.draw_list_id
                && a.draw_item_id == b.draw_item_id
                && a.instance_offset == b.instance_offset
        }
        (Area::Rect(a), Area::Rect(b)) => a.draw_list_id == b.draw_list_id && a.rect_id == b.rect_id,
        (Area::Empty, Area::Empty) => true,
        _ => false,
    }
}

impl ScriptHook for Modal {
    fn on_after_new(&mut self, vm: &mut ScriptVm) {
        self.draw_list = Some(DrawList2d::script_new(vm));
    }

    fn on_after_apply(
        &mut self,
        vm: &mut ScriptVm,
        _apply: &Apply,
        _scope: &mut Scope,
        _value: ScriptValue,
    ) {
        // A modal occupies NO space in the layout that holds it. `draw_walk`
        // opens its own overlay draw list on a root turtle for the pass and
        // never walks the parent's turtle, so the walk this widget reports
        // upward must claim nothing.
        //
        // It used to report `Fill`/`Fill` — the size of the overlay it paints
        // inside its own pass, which is not a request the parent can honour.
        // A `Fill` child of a `flow: Down` parent is a *deferred fill*: the
        // parent hands it an equal share of the column's spare height at
        // resolve time, whether or not the child then draws a single pixel.
        // Three closed modals parked beside a `height: Fill` sibling split
        // that column four ways — on the VJ DJ page 856pt of spare height
        // became 214pt each, and the content under the fill was laid out
        // with a negative height and never drawn at all.
        //
        // Forced here rather than only left out of the DSL, so that an
        // instance writing `Modal{height: Fill}` cannot bring the bug back.
        self.view.walk = Walk::empty();
        vm.with_cx_mut(|cx| {
            if let Some(draw_list) = &self.draw_list {
                draw_list.redraw(cx);
            }
        });
    }
}

impl Widget for Modal {
    fn semantics(&self, cx: &Cx, node: &mut a11y_tree::Node) {
        let _ = cx;
        node.role = a11y_tree::Role::Dialog;
        makepad_platform::a11y::set_string(&mut node.name, &self.text());
        node.states.set(a11y_tree::States::MODAL, true);
        node.states.set(a11y_tree::States::HIDDEN, !self.is_open);
    }

    /// Opened, so the run draws its content.
    fn scan(&mut self, cx: &mut Cx, _scan: &ScanEvent, _scope: &mut Scope) {
        self.open(cx);
    }

    fn visit_cancel(&self, visit: &mut dyn FnMut(LiveId, WidgetRef)) -> bool {
        self.is_open && self.cancel_children_impl(visit)
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        release_orphaned_scroll_blocks(cx);
        self.tick_fade(cx, event);
        if !self.is_open {
            return;
        }
        if ModalAction::is_dismissal(event) {
            self.close(cx);
            return;
        }
        // The content's widgets and the scrim use plain hits, which this
        // modal's own lock turns away: lifted around them.
        let lifted = self.lift_lock(cx);

        // Forward the event to the inner `content` view.
        let content = self.view.widget(cx, ids!(content));
        content.handle_event(cx, event, scope);

        // Proactively consume any hit that occurred in the bg area, which prevents the hit
        // from being handled by any views underneath this modal.
        let bg_area = self.draw_bg.area();
        let bg_area_hit = event.hits(cx, bg_area);

        let owns_cancel = self.cancel_scope.as_ref().is_some_and(|s| cx.owns_cancel(s));
        // This needs to be done here such that a non-dismissable modal (`can_dismiss` = false)
        // will still block back-navigation handling for widgets that are behind it.
        let back_pressed = owns_cancel && event.back_pressed();

        if self.can_dismiss {
            // Close the modal if any of the following conditions occur:
            // * If this modal owns the back navigational action/gesture (e.g., on Android),
            // * If an `Escape` press this modal owns was released. Ownership, not key
            //   focus, is what keeps a widget behind the modal from acting on the press.
            // * If this modal owns a click of the mouse's back button, the desktop
            //   equivalent of that gesture.
            // * If there was a click/tap in the background area, outside of the inner `content` view.
            let should_close = back_pressed
                || match bg_area_hit {
                    // A press taken away dismisses nothing.
                    Hit::FingerUp(fe) => !fe.cancelled && !content.area().rect(cx).contains(fe.abs),
                    _ => false,
                }
                || (owns_cancel && (
                    matches!(event, Event::KeyUp(key) if key.key_code == KeyCode::Escape)
                    || matches!(event, Event::MouseUp(e) if e.button.is_back())
                ));
            if should_close {
                // Tagged with the MODAL's uid: `ModalRef::dismissed` looks the
                // action up by `self.widget_uid()`, so the content view's uid
                // never matched and every caller's dismiss branch was dead.
                let uid = self.widget_uid();
                cx.widget_action(uid, ModalAction::Dismissed);
                self.close(cx);
            }
        }
        self.restore_lock(cx, lifted);
    }

    /// The incoming `walk` is deliberately ignored: a modal is not laid out by
    /// its parent at all. It paints over the whole pass, on a root turtle
    /// sized by the pass, so its geometry comes from `Walk::fill()` against
    /// that root — never from the slot a parent thought it was handing over.
    fn draw_walk(&mut self, cx: &mut Cx2d, scope: &mut Scope, _walk: Walk) -> DrawStep {
        let draw_list = self.draw_list.as_mut().unwrap();
        // Tab stays inside an open modal.
        CxDraw::set_nav_trap(cx, draw_list.id(), self.is_open);
        draw_list.begin_popup_overlay(cx);
        cx.begin_root_turtle_for_pass(self.view.layout);

        // Even an invisible `draw_bg` costs the GPU a full-window pass every frame,
        // so a closed modal leaves its overlay empty.
        if self.is_open || self.closing {
            // Our overlay doesn't move with the window body when it pans up to keep a focused
            // text input above the soft keyboard, so we pan our content up by the same amount.
            let layout = self.view.layout.with_scroll(dvec2(0.0, cx.keyboard_shift));
            self.draw_bg.begin(cx, Walk::fill(), layout);
            let bg_view = self.view.widget(cx, ids!(bg_view));
            // the fade: a scrim's alpha, or a glass backdrop's opacity
            let fade = self.fade;
            if let Some(mut v) = bg_view.borrow_mut::<View>() {
                v.draw_bg.draw_vars.set_dyn_instance(cx, id!(fade), &[fade]);
                v.draw_bg.draw_vars.set_dyn_instance(cx, id!(layer_opacity), &[fade]);
            }
            let _ = bg_view.draw_walk(
                cx,
                scope,
                Walk::fill().with_abs_pos(Vec2d { x: 0., y: 0. }),
            );

            // We aren't laid out inside any KeyboardView around us, so our text inputs go to the outermost one,
            // which is the one we pan along with.
            let ime_scope = std::mem::take(&mut cx.ime_scope);
            let content = self.view.widget(cx, ids!(content));
            let focus_before = cx.next_key_focus();
            let _ = content.draw_all(cx, scope);
            // The keyboard is already inside the content when a widget there took it as it
            // was drawn, or held it and was given a new handle: the content view leaves it
            // there. A draw that only cleared the focus placed it nowhere.
            let focus = cx.next_key_focus();
            if !focus.is_empty() && focus != focus_before {
                self.wants_focus = false;
            }
            cx.ime_scope = ime_scope;
            self.draw_bg.end(cx);
        }

        cx.end_pass_sized_turtle();
        self.draw_list.as_mut().unwrap().end(cx);

        // We must re-set the blocked scrolling area, as it might've changed after each draw.
        if self.is_open {
            let content_area = self.view.widget(cx, ids!(content)).area();
            // Move the key focus along with the area, or the keyboard stops
            // reaching a modal that has merely repainted.
            self.content_area = cx.update_area_refs(self.content_area, content_area);
            if self.wants_focus && !self.content_area.is_empty() {
                self.wants_focus = false;
                cx.set_key_focus(self.content_area);
            }
            cx.block_scrolling_except_within(content_area);
            // A closed modal draws no `draw_bg`, so `open()` usually had no area to lock with.
            self.take_lock(cx);
        }
        DrawStep::done()
    }
}

impl Drop for Modal {
    fn drop(&mut self) {
        if !self.is_open {
            return;
        }
        if self.locked {
            orphan_sweep_locks(&[self.draw_bg.area()]);
        }
        if !self.content_area.is_empty() {
            orphan_scroll_blocks(&[self.content_area]);
        }
    }
}

impl Modal {
    fn start_fade_frame(&mut self, cx: &mut Cx) {
        if self.fade_frame.is_none() {
            self.fade_last = None;
            self.fade_frame = Some(cx.new_next_frame());
        }
    }

    /// One step of the backdrop fade on its frame; the next frame is asked for while it moves.
    fn tick_fade(&mut self, cx: &mut Cx, event: &Event) {
        let Some(frame) = self.fade_frame else { return };
        let Some(ne) = frame.is_event(event) else { return };
        self.fade_frame = None;
        let dt = match self.fade_last {
            Some(t) => (ne.time - t).clamp(0.0, 0.1),
            None => 1.0 / 60.0,
        };
        self.fade_last = Some(ne.time);
        let step = (dt * 1000.0 / self.fade_ms.max(1.0)) as f32;
        self.fade = (self.fade + self.fade_dir as f32 * step).clamp(0.0, 1.0);
        if (self.fade_dir > 0 && self.fade >= 1.0) || (self.fade_dir < 0 && self.fade <= 0.0) {
            self.fade_dir = 0;
            self.closing = false;
        } else {
            self.fade_frame = Some(cx.new_next_frame());
        }
        if let Some(draw_list) = &self.draw_list {
            draw_list.redraw(cx);
        }
        self.draw_bg.redraw(cx);
    }

    /// Whether the modal is showing. A widget built on one needs this as
    /// much as a caller holding a reference does.
    pub fn is_open(&self) -> bool {
        self.is_open
    }

    /// The scrim's area: what this modal holds the pointer with, and what a
    /// press on the scrim captures.
    ///
    /// A widget built on a modal needs it to tell its OWN pointer from
    /// another control's. While a control holds the mouse the interaction is
    /// locked to that control, so a raw gesture on the panel — a sheet's
    /// grabber, a press read straight off the event — must stand down; but a
    /// press on the scrim is captured by this area and is the panel's own,
    /// not somebody else's. See `Fingers::is_mouse_held_outside`.
    pub fn scrim_area(&self) -> Area {
        self.draw_bg.area()
    }

    pub fn open(&mut self, cx: &mut Cx) {
        if !self.is_open {
            // Before this modal moves the keyboard into its content.
            self.restore_focus = cx.save_key_focus();
        }
        self.is_open = true;
        self.closing = false;
        if self.fade_ms > 0.0 {
            self.fade_dir = 1;
            self.start_fade_frame(cx);
        } else {
            self.fade = 1.0;
            self.fade_dir = 0;
        }
        // Assigning drops any previous scope, which matters because `open()` has no
        // already-open guard and callers re-open freely.
        self.cancel_scope = Some(self.begin_cancel_scope(cx));
        // Redraw the overlay draw_list directly so the first open is visible
        // even before the overlay content has refreshed its draw area.
        if let Some(draw_list) = &self.draw_list {
            draw_list.redraw(cx);
        }
        self.draw_bg.redraw(cx);
        // A glass backdrop shows the page as it is at the open: the frame it first paints in
        // captures the scene, also for a still backdrop that holds an earlier one.
        if self.view.widget(cx, ids!(bg_view)).borrow::<crate::gauss_view::GaussRoundedView>().is_some() {
            crate::gauss_view::arm_gauss_capture(cx);
        }
        let content = self.view.widget(cx, ids!(content));
        // NOT the key focus here: at this point the content has never been
        // drawn and its area is Empty, so the focus went to nothing at all.
        // It is taken in `draw_walk`, where the content has an area to take
        // it with.
        self.wants_focus = true;
        content.set_scroll_pos(cx, Vec2d { x: 0.0, y: 0.0 });
        self.take_lock(cx);
    }

    /// Take the sweep lock, once there is an area to take it with, and again
    /// on every draw: a lock let go while the modal was not drawn (its page
    /// hidden) comes back with it. Taking it again keeps its one entry.
    fn take_lock(&mut self, cx: &mut Cx) {
        let area = self.draw_bg.area();
        if self.is_open && area.is_valid(cx) {
            cx.sweep_lock(area);
            self.locked = true;
        }
    }

    /// Clear the way for one event's dispatch to the content and the scrim:
    /// this modal's lock and every lock beneath it leave the stack, and the
    /// locks above it stay. Answers what left, innermost first, for
    /// `restore_lock`.
    ///
    /// Beneath is only what this modal lies over, so none of it may turn
    /// the content away: a modal opened over another one, beside it in the
    /// tree, would otherwise find its own buttons dead under the first
    /// one's lock. Above is an overlay opened over this modal. One opened
    /// over it from elsewhere still turns the content away, and one opened
    /// inside the content lifts its own lock around its own content and so
    /// finds nothing left in its way. With nothing above, the content hits
    /// exactly as it would with no lock at all.
    fn lift_lock(&mut self, cx: &mut Cx) -> Option<Vec<Area>> {
        if !self.locked {
            return None;
        }
        let ours = self.draw_bg.area();
        let mut above = Vec::new();
        let mut found = false;
        while let Some(top) = cx.sweep_lock_area() {
            if same_slot(top, ours) {
                found = true;
                break;
            }
            cx.sweep_unlock(top);
            above.push(top);
        }
        let mut lifted = Vec::new();
        if found {
            while let Some(top) = cx.sweep_lock_area() {
                cx.sweep_unlock(top);
                lifted.push(top);
            }
        } else {
            // Released by something else: taken again on the next draw.
            self.locked = false;
        }
        for area in above.into_iter().rev() {
            cx.sweep_lock(area);
        }
        found.then_some(lifted)
    }

    /// Put back what `lift_lock` took out, under whatever holds the pointer
    /// now: an overlay opened inside the content while the way was clear
    /// keeps the pointer over this modal. A modal closed meanwhile does not
    /// take its lock back.
    fn restore_lock(&mut self, cx: &mut Cx, lifted: Option<Vec<Area>>) {
        let Some(lifted) = lifted else {
            return;
        };
        let mut now = Vec::new();
        while let Some(top) = cx.sweep_lock_area() {
            cx.sweep_unlock(top);
            now.push(top);
        }
        let ours = self.draw_bg.area();
        for area in lifted.into_iter().rev() {
            if !self.is_open && same_slot(area, ours) {
                continue;
            }
            cx.sweep_lock(area);
        }
        for area in now.into_iter().rev() {
            cx.sweep_lock(area);
        }
    }

    pub fn close(&mut self, cx: &mut Cx) {
        // Closing an already-closed modal must be a no-op. App code routinely
        // calls `close()` defensively (handlers that dismiss a modal whether
        // or not it happens to be open). Without this guard the focus
        // hand-back below would still run and yank key focus away
        // from an unrelated widget — e.g. a text field the user just tapped,
        // which on mobile then dismisses the soft keyboard.
        if !self.is_open {
            return;
        }
        if let Some(scope) = self.cancel_scope.take() {
            cx.end_cancel_scope(scope);
        }
        // Inform the inner modal content that its modal is being dismissed.
        let content = self.view.widget(cx, ids!(content));
        content.handle_event(
            cx,
            &Event::Actions(vec![Box::new(ModalAction::Dismissed)]),
            &mut Scope::empty(),
        );
        self.is_open = false;
        if self.fade_ms > 0.0 && self.fade > 0.0 {
            // drawn on, without taking events, until the backdrop has faded out
            self.closing = true;
            self.fade_dir = -1;
            self.start_fade_frame(cx);
        }
        if let Some(draw_list) = &self.draw_list {
            CxDraw::set_nav_trap(cx, draw_list.id(), false);
        }
        // Overlay widgets need their dedicated draw_list invalidated explicitly;
        // a background redraw alone can leave the previous frame visible too long.
        if let Some(draw_list) = &self.draw_list {
            draw_list.redraw(cx);
        }
        self.draw_bg.redraw(cx);
        if std::mem::take(&mut self.locked) {
            cx.sweep_unlock(self.draw_bg.area());
        }
        // Back to the widget that had it when the modal opened, or to none
        // when that is no longer drawn. Not the platform's previous focus:
        // that is the content itself as soon as anything inside it took the
        // keyboard.
        let (back, is_from_user) = std::mem::take(&mut self.restore_focus).get(cx);
        cx.restore_key_focus(back, is_from_user);
        // Release only this modal's block. A modal closed under another one
        // (the platform nests these) must leave the other's block in place;
        // the plain `unblock_scrolling` pops whichever block is innermost.
        cx.unblock_scrolling_within_area(content.area());
    }

    pub fn dismissed(&self, actions: &Actions) -> bool {
        matches!(
            actions.find_widget_action(self.widget_uid()).cast(),
            ModalAction::Dismissed
        )
    }
}

impl ModalRef {
    /// Returns whether the modal is currently open (displayed).
    pub fn is_open(&self) -> bool {
        if let Some(inner) = self.borrow() {
            inner.is_open
        } else {
            false
        }
    }

    /// Opens (displays) the model.
    #[doc(alias = "show")]
    pub fn open(&self, cx: &mut Cx) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.open(cx);
        }
    }

    /// Closes (hides) the modal.
    #[doc(alias = "hide")]
    pub fn close(&self, cx: &mut Cx) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.close(cx);
        }
    }

    /// If this modal is open, it takes back the Escape key and back gesture,
    /// e.g., from a view beneath it that was shown after this modal was opened.
    pub fn renew_cancel_scope(&self, cx: &mut Cx) {
        if let Some(mut inner) = self.borrow_mut() {
            if inner.is_open {
                inner.cancel_scope = Some(inner.begin_cancel_scope(cx));
            }
        }
    }

    /// Returns `true` if this modal was dismissed by the given `actions`.
    pub fn dismissed(&self, actions: &Actions) -> bool {
        if let Some(inner) = self.borrow() {
            inner.dismissed(actions)
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::button::ButtonAction;
    use crate::makepad_draw::cx_draw::CxDraw;
    use crate::popover::PopoverWidgetRefExt;
    use crate::popup_notification::PopupNotificationWidgetRefExt;
    use std::cell::Cell;

    fn cx() -> crate::PooledCx {
        crate::checkout_test_cx()
    }

    const SIZE: DVec2 = DVec2 { x: 800.0, y: 600.0 };

    /// A window-less pass with the overlay a window keeps, which the modal's
    /// own list hangs off.
    struct Target {
        pass: DrawPass,
        draw_list: DrawList2d,
        overlay: Overlay,
    }

    impl Target {
        fn new(cx: &mut Cx) -> Self {
            let overlay = cx.with_vm(|vm| Overlay::script_new(vm));
            Target { pass: DrawPass::new(cx), draw_list: DrawList2d::new(cx), overlay }
        }

        fn draw(&mut self, cx: &mut Cx, root: &WidgetRef) {
            self.pass.set_size(cx, SIZE);
            let event = DrawEvent::default();
            let mut draw = CxDraw::new(cx, &event);
            let mut cx2d = Cx2d::new(&mut draw);
            cx2d.begin_pass(&self.pass, None);
            self.draw_list.begin_always(&mut cx2d);
            self.overlay.begin(&mut cx2d);
            cx2d.begin_root_turtle(SIZE, Layout::flow_down());
            root.draw_all(&mut cx2d, &mut Scope::empty());
            cx2d.end_pass_sized_turtle();
            self.overlay.end(&mut cx2d);
            self.draw_list.end(&mut cx2d);
            cx2d.end_pass(&self.pass);
        }
    }

    /// A page filled by one button, a modal over it with a button in its
    /// content, and a popover in the content as well.
    fn page(cx: &mut Cx) -> WidgetRef {
        cx.with_vm(|vm| {
            let value = crate::script_eval!(vm, {
                use mod.prelude.widgets.*
                use mod.widgets.*
                View{
                    width: Fill
                    height: Fill
                    flow: Overlay
                    under := Button{width: Fill height: Fill text: "under"}
                    modal := Modal{
                        content := View{
                            width: 300.
                            height: 200.
                            flow: Down
                            inner := Button{width: Fill height: 60. text: "inner"}
                            pop := PopoverToggle{
                                opener := Button{width: 120. height: 40. text: "more"}
                                content := View{
                                    width: 160.
                                    height: 40.
                                    choice := Button{width: Fill height: Fill text: "choice"}
                                }
                            }
                        }
                    }
                }
            });
            WidgetRef::script_from_value(vm, value)
        })
    }

    fn press(abs: DVec2) -> Event {
        Event::MouseDown(MouseDownEvent {
            abs,
            button: MouseButton::PRIMARY,
            window_id: WindowId(1, 1),
            modifiers: KeyModifiers::default(),
            handled: Cell::new(Area::Empty),
            time: 0.0,
        })
    }

    fn release(abs: DVec2) -> Event {
        Event::MouseUp(MouseUpEvent {
            abs,
            button: MouseButton::PRIMARY,
            window_id: WindowId(1, 1),
            modifiers: KeyModifiers::default(),
            time: 0.0,
        })
    }

    fn settle_focus(cx: &mut Cx) {
        cx.action(());
        cx.handle_actions();
    }

    /// The event walked the way a shell walks a side bar before the page
    /// that holds the modal: the widget under the scrim first.
    fn walk(cx: &mut Cx, root: &WidgetRef, event: &Event) -> ActionsBuf {
        let under = root.widget(cx, ids!(under));
        let modal = root.widget(cx, ids!(modal));
        cx.capture_actions(|cx| {
            under.handle_event(cx, event, &mut Scope::empty());
            modal.handle_event(cx, event, &mut Scope::empty());
        })
    }

    fn pressed(actions: &Actions, button: &WidgetRef) -> bool {
        actions
            .iter()
            .filter_map(|action| action.as_widget_action())
            .any(|action| action.widget_uid == button.widget_uid() && matches!(action.cast::<ButtonAction>(), ButtonAction::Pressed(_)))
    }

    fn middle(cx: &Cx, widget: &WidgetRef) -> DVec2 {
        let rect = widget.area().rect(cx);
        assert!(rect.size.x > 0.0, "not drawn");
        rect.pos + rect.size * 0.5
    }

    /// A press lands on the content or on the scrim, never on the page under
    /// them, even when the page is walked first; a press on the scrim sends
    /// the modal away and gives the pointer back.
    #[test]
    fn nothing_walked_before_the_modal_hears_a_press_through_it() {
        crate::on_test_cx(|| {
        let mut cx = cx();
        let root = page(&mut cx);
        let mut target = Target::new(&mut cx);
        target.draw(&mut cx, &root);
        let modal = root.widget(&cx, ids!(modal));
        let under = root.widget(&cx, ids!(under));
        let inner = root.widget(&cx, ids!(inner));
        modal.as_modal().open(&mut cx);
        target.draw(&mut cx, &root);

        let on_inner = middle(&cx, &inner);
        let actions = walk(&mut cx, &root, &press(on_inner));
        assert!(!pressed(&actions, &under), "the page under the content took the press");
        assert!(pressed(&actions, &inner), "the content's button did not");
        walk(&mut cx, &root, &release(on_inner));
        assert!(modal.as_modal().is_open(), "a press on the content keeps the modal");

        let on_scrim = dvec2(20.0, 20.0);
        let actions = walk(&mut cx, &root, &press(on_scrim));
        assert!(!pressed(&actions, &under), "the page under the scrim took the press");
        assert!(modal.as_modal().is_open());
        walk(&mut cx, &root, &release(on_scrim));
        assert!(!modal.as_modal().is_open(), "a press on the scrim dismisses");
        assert_eq!(cx.sweep_lock_area(), None, "and gives the pointer back");
        });
    }

    /// A popover opened inside the content keeps the pointer over the modal
    /// that holds it: its choice hears the press, the modal stays open.
    #[test]
    fn an_overlay_opened_inside_the_content_stays_above_the_modal() {
        crate::on_test_cx(|| {
        let mut cx = cx();
        let root = page(&mut cx);
        let mut target = Target::new(&mut cx);
        target.draw(&mut cx, &root);
        let modal = root.widget(&cx, ids!(modal));
        modal.as_modal().open(&mut cx);
        target.draw(&mut cx, &root);
        let held = cx.sweep_lock_area().expect("an open modal holds the pointer");

        let opener = middle(&cx, &root.widget(&cx, ids!(opener)));
        walk(&mut cx, &root, &press(opener));
        walk(&mut cx, &root, &release(opener));
        let pop = root.widget(&cx, ids!(pop));
        assert!(pop.as_popover().is_open(), "the popover in the content opened");
        target.draw(&mut cx, &root);
        assert_ne!(cx.sweep_lock_area(), Some(held), "the popover's lock is on top");
        // Walked again, which lifts and takes the modal's lock again.
        walk(&mut cx, &root, &Event::Actions(Vec::new()));
        assert_ne!(cx.sweep_lock_area(), Some(held), "still on top after the modal took its lock back");

        let choice = root.widget(&cx, ids!(choice));
        let on_choice = middle(&cx, &choice);
        let actions = walk(&mut cx, &root, &press(on_choice));
        assert!(pressed(&actions, &choice), "the popover's choice did not hear its press");
        assert!(modal.as_modal().is_open());
        });
    }

    /// A popover on the page under the scrim is as deaf as a button there:
    /// a press on its anchor opens nothing while the modal is up, in either
    /// walk order, and the release of it is the scrim's, which dismisses.
    /// With the modal gone the same press opens the popover.
    #[test]
    fn a_popover_under_the_scrim_does_not_open() {
        crate::on_test_cx(|| {
        let mut cx = cx();
        let root = cx.with_vm(|vm| {
            let value = crate::script_eval!(vm, {
                use mod.prelude.widgets.*
                use mod.widgets.*
                View{
                    width: Fill
                    height: Fill
                    flow: Overlay
                    page_pop := PopoverToggle{
                        page_opener := Button{width: 200. height: 40. text: "menu"}
                        content := View{
                            width: 160.
                            height: 40.
                            page_choice := Button{width: Fill height: Fill text: "choice"}
                        }
                    }
                    modal := Modal{
                        content := View{
                            width: 300.
                            height: 200.
                            inner := Button{width: Fill height: Fill text: "inner"}
                        }
                    }
                }
            });
            WidgetRef::script_from_value(vm, value)
        });
        let mut target = Target::new(&mut cx);
        target.draw(&mut cx, &root);
        let pop = root.widget(&cx, ids!(page_pop));
        let modal = root.widget(&cx, ids!(modal));
        let on_anchor = middle(&cx, &root.widget(&cx, ids!(page_opener)));

        for pop_first in [true, false] {
            modal.as_modal().open(&mut cx);
            target.draw(&mut cx, &root);
            assert!(
                !root.widget(&cx, ids!(inner)).area().rect(&cx).contains(on_anchor),
                "the anchor lies under the scrim, not the content"
            );
            let order = if pop_first { [&pop, &modal] } else { [&modal, &pop] };
            for event in [press(on_anchor), release(on_anchor)] {
                cx.capture_actions(|cx| {
                    for widget in order {
                        widget.handle_event(cx, &event, &mut Scope::empty());
                    }
                });
                assert!(!pop.as_popover().is_open(), "the popover under the scrim opened (popover walked first: {pop_first})");
            }
            assert!(!modal.as_modal().is_open(), "the press was the scrim's, and dismissed");
            assert_eq!(cx.sweep_lock_area(), None);
            target.draw(&mut cx, &root);
        }

        for event in [press(on_anchor), release(on_anchor)] {
            cx.capture_actions(|cx| {
                pop.handle_event(cx, &event, &mut Scope::empty());
                modal.handle_event(cx, &event, &mut Scope::empty());
            });
        }
        assert!(pop.as_popover().is_open(), "with the modal gone the press opens it");
        });
    }

    /// A modal opened over another one beside it in the tree hears its own
    /// content in whichever order the two are walked, and the one under it
    /// hears nothing; closed, it gives the pointer back to the first.
    #[test]
    fn a_modal_opened_over_another_hears_its_own_content() {
        crate::on_test_cx(|| {
        let mut cx = cx();
        let root = cx.with_vm(|vm| {
            let value = crate::script_eval!(vm, {
                use mod.prelude.widgets.*
                use mod.widgets.*
                View{
                    width: Fill
                    height: Fill
                    flow: Overlay
                    first := Modal{
                        content := View{
                            width: 400.
                            height: 300.
                            first_button := Button{width: Fill height: Fill text: "first"}
                        }
                    }
                    second := Modal{
                        content := View{
                            width: 200.
                            height: 100.
                            second_button := Button{width: Fill height: Fill text: "second"}
                        }
                    }
                }
            });
            WidgetRef::script_from_value(vm, value)
        });
        let mut target = Target::new(&mut cx);
        target.draw(&mut cx, &root);
        let first = root.widget(&cx, ids!(first));
        let second = root.widget(&cx, ids!(second));
        first.as_modal().open(&mut cx);
        target.draw(&mut cx, &root);
        let held = cx.sweep_lock_area();
        second.as_modal().open(&mut cx);
        target.draw(&mut cx, &root);

        let first_button = root.widget(&cx, ids!(first_button));
        let second_button = root.widget(&cx, ids!(second_button));
        let on_second = middle(&cx, &second_button);
        assert!(first_button.area().rect(&cx).contains(on_second), "the second lies over the first");
        for order in [[&first, &second], [&second, &first]] {
            let actions = cx.capture_actions(|cx| {
                for modal in order {
                    modal.handle_event(cx, &press(on_second), &mut Scope::empty());
                }
            });
            assert!(pressed(&actions, &second_button), "the modal on top did not hear its own button");
            assert!(!pressed(&actions, &first_button), "the modal underneath heard a press through the one on top");
            cx.capture_actions(|cx| {
                for modal in order {
                    modal.handle_event(cx, &release(on_second), &mut Scope::empty());
                }
            });
            assert!(first.as_modal().is_open() && second.as_modal().is_open());
        }
        second.as_modal().close(&mut cx);
        let now = cx.sweep_lock_area().expect("the first modal still holds the pointer");
        assert!(same_slot(now, held.unwrap()), "the first modal has the pointer again, not {now:?}");
        });
    }

    /// The keyboard goes back to what had it when the modal opened, though
    /// the page has been drawn again meanwhile and a widget inside the
    /// content took the keyboard.
    #[test]
    fn closing_gives_the_keyboard_back_after_the_page_has_been_drawn_again() {
        crate::on_test_cx(|| {
        let mut cx = cx();
        let root = page(&mut cx);
        let mut target = Target::new(&mut cx);
        target.draw(&mut cx, &root);
        let modal = root.widget(&cx, ids!(modal));
        let under = root.widget(&cx, ids!(under));
        cx.set_key_focus(under.area());
        settle_focus(&mut cx);
        let before = under.area();

        modal.as_modal().open(&mut cx);
        target.draw(&mut cx, &root);
        settle_focus(&mut cx);
        let inner = root.widget(&cx, ids!(inner)).area();
        cx.set_key_focus(inner);
        settle_focus(&mut cx);
        root.redraw(&mut cx);
        target.draw(&mut cx, &root);
        assert_ne!(under.area(), before, "the page was drawn again, so the handle moved");

        modal.as_modal().close(&mut cx);
        settle_focus(&mut cx);
        assert!(cx.has_key_focus(under.area()), "the keyboard went to {:?}, not back to {:?}", cx.key_focus(), under.area());
        });
    }

    /// Content that places the keyboard while it is drawn: on itself, or nowhere.
    #[derive(Script, ScriptHook, Widget)]
    struct FocusProbe {
        #[deref]
        view: View,
        #[live]
        claims: bool,
    }

    impl Widget for FocusProbe {
        fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
            self.view.handle_event(cx, event, scope);
        }

        fn draw_walk(&mut self, cx: &mut Cx2d, scope: &mut Scope, walk: Walk) -> DrawStep {
            let step = self.view.draw_walk(cx, scope, walk);
            cx.set_key_focus(if self.claims { self.view.area() } else { Area::Empty });
            step
        }
    }

    /// A widget in the content that takes the keyboard as it is drawn keeps it when the
    /// modal opens; content that takes nothing leaves it to the content view.
    #[test]
    fn opening_leaves_the_keyboard_with_the_content_widget_that_took_it() {
        crate::on_test_cx(|| {
        for claims in [true, false] {
            let mut cx = cx();
            let root = cx.with_vm(|vm| {
                let base = FocusProbe::register_widget(vm);
                let value = crate::script_eval!(vm, {
                    use mod.prelude.widgets.*
                    use mod.widgets.*
                    let Probe = #(base)
                    View{
                        width: Fill
                        height: Fill
                        flow: Overlay
                        under := Button{width: Fill height: Fill text: "under"}
                        modal := Modal{
                            content := View{
                                width: 300.
                                height: 200.
                                show_bg: true
                                field := Probe{claims: #(claims) width: Fill height: 60. show_bg: true}
                            }
                        }
                    }
                });
                WidgetRef::script_from_value(vm, value)
            });
            let mut target = Target::new(&mut cx);
            target.draw(&mut cx, &root);
            let under = root.widget(&cx, ids!(under)).area();
            cx.set_key_focus(under);
            settle_focus(&mut cx);

            root.widget(&cx, ids!(modal)).as_modal().open(&mut cx);
            target.draw(&mut cx, &root);
            settle_focus(&mut cx);
            let field = root.widget(&cx, ids!(field)).area();
            let content = root.widget(&cx, ids!(modal.content)).area();
            assert!(!field.is_empty() && !content.is_empty() && field != content);
            let expected = if claims { field } else { content };
            assert_eq!(cx.key_focus(), expected, "the keyboard is in the wrong place (field claims it: {claims})");
        }
        });
    }

    /// A page rebuilt under an open modal takes the modal with it; the next
    /// event gives the pointer and the wheel back.
    #[test]
    fn a_modal_dropped_while_open_lets_go_of_the_pointer_and_the_wheel() {
        crate::on_test_cx(|| {
        let mut cx = cx();
        let mut target = Target::new(&mut cx);
        let old = page(&mut cx);
        target.draw(&mut cx, &old);
        old.widget(&cx, ids!(modal)).as_modal().open(&mut cx);
        target.draw(&mut cx, &old);
        assert!(cx.sweep_lock_area().is_some(), "an open modal holds the pointer");
        drop(old);

        let new = page(&mut cx);
        target.draw(&mut cx, &new);
        crate::overlay_place::release_orphaned_sweep_locks(&mut cx);
        release_orphaned_scroll_blocks(&mut cx);
        assert_eq!(cx.sweep_lock_area(), None, "the dropped modal still holds the pointer");
        let area = new.widget(&cx, ids!(under)).area();
        assert!(cx.is_scrolling_allowed_within(&area), "the dropped modal still blocks the wheel");
        });
    }

    /// The keyboard goes back to the widget that had it, also when what is drawn before it comes
    /// or goes under the modal, and to nothing when that widget itself is gone.
    #[test]
    fn closing_finds_the_widget_at_its_new_place_in_the_list() {
        crate::on_test_cx(|| {
        for (hidden, returns) in [(id!(first), true), (id!(second), false)] {
            let mut cx = cx();
            let root = cx.with_vm(|vm| {
                let value = crate::script_eval!(vm, {
                    use mod.prelude.widgets.*
                    use mod.widgets.*
                    View{
                        width: Fill
                        height: Fill
                        flow: Overlay
                        first := Button{width: Fill height: 40. text: "first"}
                        second := Button{width: Fill height: 40. text: "second"}
                        third := Button{width: Fill height: 40. text: "third"}
                        modal := Modal{content := View{width: 300. height: 200.}}
                    }
                });
                WidgetRef::script_from_value(vm, value)
            });
            let mut target = Target::new(&mut cx);
            target.draw(&mut cx, &root);
            let modal = root.widget(&cx, ids!(modal));
            let second = root.widget(&cx, ids!(second));
            cx.set_key_focus(second.area());
            settle_focus(&mut cx);
            modal.as_modal().open(&mut cx);
            target.draw(&mut cx, &root);
            settle_focus(&mut cx);
            assert!(!cx.has_key_focus(second.area()), "the modal took the keyboard");

            root.widget(&cx, &[hidden]).set_visible(&mut cx, false);
            target.draw(&mut cx, &root);
            modal.as_modal().close(&mut cx);
            settle_focus(&mut cx);
            let expected = if returns { second.area() } else { Area::Empty };
            assert_eq!(cx.key_focus(), expected, "{hidden} hidden");
        }
        });
    }

    /// A notification that paints over the scrim hears its presses through the modal's lock;
    /// one that paints under the scrim is as deaf as the page, and a press there is the
    /// scrim's, which dismisses.
    #[test]
    fn a_notification_painted_over_the_scrim_hears_its_press() {
        crate::on_test_cx(|| {
        let mut cx = cx();
        let root = cx.with_vm(|vm| {
            let value = crate::script_eval!(vm, {
                use mod.prelude.widgets.*
                use mod.widgets.*
                View{
                    width: Fill
                    height: Fill
                    flow: Overlay
                    earlier := PopupNotification{
                        align: Align{x: 0.0 y: 0.0}
                        content := View{width: 180. height: 50. low := Button{width: Fill height: Fill text: "low"}}
                    }
                    modal := Modal{
                        content := View{width: 300. height: 200. inner := Button{width: Fill height: Fill text: "inner"}}
                    }
                    later := PopupNotification{
                        align: Align{x: 1.0 y: 0.0}
                        content := View{width: 180. height: 50. high := Button{width: Fill height: Fill text: "high"}}
                    }
                }
            });
            WidgetRef::script_from_value(vm, value)
        });
        let mut target = Target::new(&mut cx);
        target.draw(&mut cx, &root);
        root.widget(&cx, ids!(earlier)).as_popup_notification().open(&mut cx);
        root.widget(&cx, ids!(later)).as_popup_notification().open(&mut cx);
        let modal = root.widget(&cx, ids!(modal));
        modal.as_modal().open(&mut cx);
        target.draw(&mut cx, &root);
        let send = |cx: &mut Cx, event: &Event| cx.capture_actions(|cx| root.handle_event(cx, event, &mut Scope::empty()));

        let high = root.widget(&cx, ids!(high));
        let on_high = middle(&cx, &high);
        assert!(pressed(&send(&mut cx, &press(on_high)), &high), "the notification over the scrim stayed deaf");
        send(&mut cx, &release(on_high));
        assert!(modal.as_modal().is_open(), "a press on it is no press on the scrim");

        let low = root.widget(&cx, ids!(low));
        let on_low = middle(&cx, &low);
        assert!(!pressed(&send(&mut cx, &press(on_low)), &low), "the notification under the scrim heard a press");
        send(&mut cx, &release(on_low));
        assert!(!modal.as_modal().is_open(), "the press under the scrim was the scrim's");
        });
    }

    /// A modal left open on a page that is hidden stops holding the pointer and the wheel
    /// from the next event, and holds both again once the page is shown and drawn.
    #[test]
    fn a_modal_on_a_hidden_page_lets_go_until_the_page_is_shown() {
        crate::on_test_cx(|| {
        let mut cx = cx();
        let root = cx.with_vm(|vm| {
            let value = crate::script_eval!(vm, {
                use mod.prelude.widgets.*
                use mod.widgets.*
                View{
                    width: Fill
                    height: Fill
                    flow: Overlay
                    beside := View{
                        width: Fill
                        height: Fill
                        flow: Down
                        first := Button{width: Fill height: 100. text: "first"}
                        second := Button{width: Fill height: 100. text: "second"}
                    }
                    page := View{
                        width: Fill
                        height: Fill
                        modal := Modal{
                            content := View{width: 300. height: 200. inner := Button{width: Fill height: Fill text: "inner"}}
                        }
                    }
                }
            });
            WidgetRef::script_from_value(vm, value)
        });
        let mut target = Target::new(&mut cx);
        // What the window does as each event reaches it.
        let next_event = |cx: &mut Cx| {
            crate::overlay_place::release_orphaned_sweep_locks(cx);
            release_orphaned_scroll_blocks(cx);
        };
        target.draw(&mut cx, &root);
        let modal = root.widget(&cx, ids!(modal));
        let page = root.widget(&cx, ids!(page));
        let first = root.widget(&cx, ids!(first));
        let send = |cx: &mut Cx, event: &Event| cx.capture_actions(|cx| root.handle_event(cx, event, &mut Scope::empty()));
        modal.as_modal().open(&mut cx);

        for shown in [true, false, true] {
            page.set_visible(&mut cx, shown);
            target.draw(&mut cx, &root);
            next_event(&mut cx);
            assert!(modal.as_modal().is_open(), "hiding the page leaves the modal open");
            assert_eq!(cx.sweep_lock_area().is_some(), shown, "the lock follows the page (shown: {shown})");
            assert_eq!(cx.is_scrolling_allowed_within(&first.area()), !shown, "the wheel follows the page (shown: {shown})");
            if !shown {
                let on_first = middle(&cx, &first);
                assert!(pressed(&send(&mut cx, &press(on_first)), &first), "the view beside the hidden page stayed deaf");
                send(&mut cx, &release(on_first));
            }
        }
        // Shown again, the view beside it is under the scrim once more. (Another button:
        // without an event loop the first one keeps the capture its press took.)
        let second = root.widget(&cx, ids!(second));
        let on_second = middle(&cx, &second);
        assert!(!pressed(&send(&mut cx, &press(on_second)), &second), "the scrim let a press through");
        });
    }
}
