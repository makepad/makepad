use crate::{
    makepad_derive_widget::*, makepad_draw::event::Ease, makepad_draw::*, view::*, widget::*,
};

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.View

    mod.widgets.KeyboardViewBase = #(KeyboardView::register_widget(vm))
    mod.widgets.KeyboardView = set_type_default() do mod.widgets.KeyboardViewBase{
        width: Fill height: Fill
        keyboard_min_shift: 30.
    }
}

const KEYBOARD_SHIFT_EPSILON: f64 = 0.5;
const KEYBOARD_RECONCILE_DURATION: f64 = 0.10;
const KEYBOARD_RECONCILE_EASE: Ease = Ease::OutCubic;

/// Moves its content out from under the soft keyboard, by panning it up or by shrinking it.
/// KeyboardViews can nest, and only the innermost one around the focused text input moves anything.
/// If that text input is in a `Modal`, the outermost one moves that modal instead of its own content.
#[derive(Script, ScriptHook, Widget)]
pub struct KeyboardView {
    #[source]
    source: ScriptObjectRef,
    #[deref]
    view: View,
    /// The outer turtle's area (set by `end`). Deliberately NOT marked
    /// `#[redraw]`: the derive gives a `#[redraw]` field priority over the
    /// deref when it generates `WidgetNode::redraw`, and `area.redraw(cx)`
    /// only marks the draw list this widget is encoded in — it never recurses
    /// into `view`'s children. Since KeyboardView is the window's `body`,
    /// that severed every app-level `ui.redraw()` from the whole widget tree:
    /// retained draw lists below (dock tab contents, viewports) were never
    /// marked and kept presenting stale pixels until something else marked
    /// them (e.g. a hover calling `redraw_all`). Without the attribute the
    /// derive falls back to `self.view.redraw(cx)` = `View::redraw`, which
    /// marks the view and recurses the subtree — the documented redraw
    /// contract (a widget redraws everything it shows). `WidgetNode::area()`
    /// is unaffected: the derive already preferred the deref view for it.
    #[rust]
    area: Area,
    #[live]
    outer_layout: Layout,
    #[live]
    outer_walk: Walk,
    #[live]
    keyboard_walk: Walk,
    /// Minimum gap (in Makepad layout points) preserved between the focused IME field's
    /// bottom edge and the top of the on-screen keyboard. Acts as breathing room
    /// so the cursor isn't pressed flush against the keyboard.
    /// It's also the gap below a dialog, and above its focused IME field, if there's enough room for both.
    #[live]
    keyboard_min_shift: f64,
    /// Reflow content into the space above the keyboard instead of panning
    /// the focused field. Useful for terminals and other full-window editors.
    #[live]
    keyboard_resize: bool,
    #[rust]
    next_frame: NextFrame,
    /// The `cx.ime_scope` around us, which we put back once our content is drawn.
    /// It's 0 if we're the outermost KeyboardView.
    #[rust]
    outer_ime_scope: u64,
    /// The `cx.ime_area_scope()` that our last draw saw, which only the outermost KeyboardView tracks.
    #[rust]
    last_ime_area_scope: u64,

    /// Current vertical scroll offset applied to the inner content (Makepad layout points).
    #[rust]
    keyboard_shift: f64,
    /// Whether `keyboard_shift` is for the dialog around the focused text input, while our content stays put.
    #[rust]
    is_shift_for_dialog: bool,
    /// The shift our content, or that dialog, was last drawn with, which the focused text input's rect includes.
    /// It's 0 when we shrink instead of panning.
    #[rust]
    drawn_shift: f64,
    /// Last known on-screen keyboard height in Makepad layout points. Stored so the
    /// shift can be recomputed when the focused IME area moves due to a layout
    /// reflow that happens while the keyboard stays open.
    #[rust]
    keyboard_height: f64,
    /// The `keyboard_height` observed by the previous post-draw reconcile. Lets
    /// the reconcile distinguish a live keyboard-animation frame (height still
    /// changing) from a settle-time correction (height stable, only the
    /// focused field's measured rect moved).
    #[rust]
    last_reconciled_keyboard_height: f64,
    #[rust(AnimState::Closed)]
    anim_state: AnimState,
    #[rust]
    draw_state: DrawStateWrap<Walk>,
}

#[derive(Clone, Copy)]
enum AnimState {
    Closed,
    Opening {
        duration: f64,
        start_time: f64,
        ease: Ease,
        from_shift: f64,
        to_shift: f64,
    },
    Open,
    Closing {
        duration: f64,
        start_time: f64,
        ease: Ease,
        from_shift: f64,
    },
}

impl KeyboardView {
    /// Reserve `left` px on this view's left: its walk margin, read by the
    /// parent on every draw. The Window's AI slot pushes the body in with
    /// it (decision 17) — the chat sits beside the body, never over it.
    pub fn set_left_inset(&mut self, left: f64) {
        self.view.walk.margin.left = left;
    }

    /// Compute the vertical scroll required to keep the focused IME field above
    /// an on-screen keyboard of `keyboard_height` Makepad layout points.
    ///
    /// The keyboard is a window-level obstruction occupying the bottom strip of
    /// the active window, so the calculation is anchored to the window's inner
    /// size, not to `self.area`. That keeps the result correct when this widget
    /// is nested under padding/scrollers, when the platform has already shrunk
    /// the surface to make room for the IME, or when there is no settled rect
    /// yet for `self.area`.
    ///
    /// With `keyboard_resize`, it's how much we shrink instead.
    fn compute_target_shift(&self, keyboard_height: f64, cx: &Cx) -> f64 {
        if keyboard_height <= 0.0 || !self.owns_ime(cx) {
            return 0.0;
        }
        let window_geom = &cx.windows[CxWindowPool::id_zero()].window_geom;
        let window_inner_size = window_geom.inner_size;
        if self.keyboard_resize {
            // We only shrink by how far the keyboard reaches up past our bottom edge,
            // so whatever is below us (like a safe area inset) just goes behind it.
            let rect = self.area.rect(cx);
            if rect.size.y <= 0.0 || window_inner_size.y <= 0.0 {
                return keyboard_height;
            }
            let keyboard_top = window_inner_size.y - keyboard_height.min(window_inner_size.y);
            return (rect.pos.y + rect.size.y - keyboard_top).clamp(0.0, keyboard_height);
        }
        let ime_rect = cx.get_ime_area_rect();
        // Without a registered IME area there is no field to keep visible.
        if ime_rect.size.y <= 0.0 {
            return 0.0;
        }
        if window_inner_size.y <= 0.0 {
            return 0.0;
        }
        // `ime_rect` comes from `Area::rect`, which reads the GPU-side draw
        // position, i.e. the IME rect's y AFTER our own `with_scroll` has
        // been applied. We need its NATURAL (unshifted) y to compute an
        // absolute target shift. Without re-adding the drawn shift the
        // formula oscillates: each applied shift moves the IME up, the next
        // call sees it unobstructed and returns 0, the shift snaps back to
        // 0, the IME returns to its original position, the next call sees
        // it obstructed again, ... and we ping-pong forever, redrawing on
        // every frame.
        let keyboard_height = keyboard_height.min(window_inner_size.y).max(0.0);
        let keyboard_top = window_inner_size.y - keyboard_height;
        let ime_natural_bottom = ime_rect.pos.y + ime_rect.size.y + self.drawn_shift;
        let mut needed = ime_natural_bottom + self.keyboard_min_shift - keyboard_top;
        // The dialog around the IME field stays above the keyboard too, along with the buttons at its bottom,
        // unless that would push the IME field off the top of the screen.
        if let Some(dialog) = cx.ime_dialog.filter(|_| self.is_shift_for_dialog) {
            // Shrinking the dialog doesn't bring the IME field any closer to the top.
            let mut max_shift = ime_rect.pos.y + self.drawn_shift.max(dialog.shrinkable_height)
                - window_geom.safe_area_insets.top - self.keyboard_min_shift;
            let full_keyboard_top = window_inner_size.y - cx.keyboard.full_virtual_keyboard_height();
            let mut needed_bottom = dialog.needed_bottom + self.keyboard_min_shift;
            // A dialog that can shrink may get too short for its content,
            // so there it's enough if the dialog itself fits.
            if dialog.shrinkable_height > 0.0 {
                needed_bottom = needed_bottom.min(dialog.bottom);
            }
            // The 0.01 is for rounding errors, so that an exact fit doesn't move it back and forth.
            if needed_bottom - full_keyboard_top > max_shift + 0.01 {
                max_shift = 0.0;
            }
            let dialog_shift = dialog.bottom + self.keyboard_min_shift - keyboard_top;
            needed = needed.max(dialog_shift.min(max_shift.max(dialog.shrinkable_height)));
        }
        needed.max(0.0).min(keyboard_height)
    }

    /// Like `compute_target_shift()`, but first notes whether that shift is for a dialog or for our own content.
    fn update_target_shift(&mut self, cx: &mut Cx, keyboard_height: f64) -> f64 {
        let is_for_dialog = cx.ime_dialog.is_some() && self.outer_ime_scope == 0 && !self.keyboard_resize;
        if is_for_dialog != self.is_shift_for_dialog {
            self.is_shift_for_dialog = is_for_dialog;
            // Our content hasn't moved along with the dialog, so it starts from 0.
            if !is_for_dialog {
                self.set_keyboard_shift(cx, 0.0);
                self.drawn_shift = 0.0;
            }
            self.redraw(cx);
        }
        self.compute_target_shift(keyboard_height, cx)
    }

    /// Whether the focused text input is inside us, but not inside another KeyboardView inside us.
    fn owns_ime(&self, cx: &Cx) -> bool {
        match cx.ime_area_scope() {
            // E.g., a modal's text input, which isn't laid out inside any of us.
            0 => self.outer_ime_scope == 0,
            scope => scope == self.widget_uid().0,
        }
    }

    fn set_keyboard_shift(&mut self, cx: &mut Cx, shift: f64) {
        let shift = shift.max(0.0);
        // Unlike `redraw()`, this also works mid-draw, e.g., when the post-draw reconcile snaps us to a new shift.
        if shift != self.keyboard_shift {
            cx.redraw_area_in_draw(self.area);
        }
        self.keyboard_shift = shift;
        // Overlays like modals aren't inside any of us, so the outermost one tells them how far to pan.
        if !self.keyboard_resize && self.outer_ime_scope == 0 {
            cx.keyboard_shift = self.keyboard_shift;
        }
    }

    fn animate_to_shift(
        &mut self,
        cx: &mut Cx,
        start_time: f64,
        target_shift: f64,
        duration: f64,
        ease: Ease,
    ) {
        let target_shift = target_shift.max(0.0).min(self.keyboard_height.max(0.0));
        if duration <= 0.0 || (target_shift - self.keyboard_shift).abs() <= KEYBOARD_SHIFT_EPSILON {
            self.set_keyboard_shift(cx, target_shift);
            self.anim_state = AnimState::Open;
        } else {
            self.anim_state = AnimState::Opening {
                duration,
                start_time,
                ease,
                from_shift: self.keyboard_shift,
                to_shift: target_shift,
            };
            self.next_frame = cx.new_next_frame();
        }
        self.redraw(cx);
    }

    fn animate_to_zero(&mut self, cx: &mut Cx, start_time: f64, duration: f64, ease: Ease) {
        if duration <= 0.0 || self.keyboard_shift <= KEYBOARD_SHIFT_EPSILON {
            self.set_keyboard_shift(cx, 0.0);
            self.anim_state = AnimState::Closed;
            self.keyboard_height = 0.0;
        } else {
            self.anim_state = AnimState::Closing {
                from_shift: self.keyboard_shift,
                duration,
                start_time,
                ease,
            };
            self.next_frame = cx.new_next_frame();
        }
        self.redraw(cx);
    }

    fn begin(&mut self, cx: &mut Cx2d, walk: Walk) {
        // A text input that shows the IME while we're drawing notes that it's ours (see `owns_ime`).
        self.outer_ime_scope = std::mem::replace(&mut cx.ime_scope, self.widget_uid().0);
        self.drawn_shift = if self.keyboard_resize { 0.0 } else { self.keyboard_shift };
        cx.begin_turtle(
            walk,
            self.outer_layout
                .with_scroll(dvec2(0., if self.is_shift_for_dialog { 0.0 } else { self.drawn_shift })),
        );
    }

    fn end(&mut self, cx: &mut Cx2d) {
        cx.end_turtle_with_area(&mut self.area);
        cx.ime_scope = self.outer_ime_scope;
    }
}

impl Widget for KeyboardView {
    fn semantics(&self, cx: &Cx, node: &mut a11y_tree::Node) {
        let _ = cx;
        node.role = a11y_tree::Role::Generic;
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        if let Some(e) = self.next_frame.is_event(event) {
            match self.anim_state {
                AnimState::Opening {
                    duration,
                    start_time,
                    ease,
                    from_shift,
                    to_shift,
                } => {
                    let dt = e.time - start_time;
                    if dt < duration && duration > 0.0 {
                        let t = ease.map(dt / duration);
                        self.set_keyboard_shift(cx, from_shift + (to_shift - from_shift) * t);
                        self.next_frame = cx.new_next_frame();
                    } else {
                        self.set_keyboard_shift(cx, to_shift);
                        self.anim_state = AnimState::Open;
                    }
                    self.redraw(cx);
                }
                AnimState::Closing {
                    duration,
                    start_time,
                    ease,
                    from_shift,
                } => {
                    let dt = e.time - start_time;
                    if dt < duration && duration > 0.0 {
                        let t = ease.map(dt / duration);
                        self.set_keyboard_shift(cx, from_shift * (1.0 - t));
                        self.next_frame = cx.new_next_frame();
                    } else {
                        self.set_keyboard_shift(cx, 0.0);
                        self.anim_state = AnimState::Closed;
                        self.keyboard_height = 0.0;
                    }
                    self.redraw(cx);
                }
                _ => (),
            }
        }
        if let Event::VirtualKeyboard(vk) = event {
            match vk {
                VirtualKeyboardEvent::WillShow {
                    time,
                    height,
                    ease,
                    duration,
                } => {
                    // "Animate to a keyboard of `height` pts." Used for both
                    // initial show and any mid-flight height change: keyboard
                    // language switch, predictive bar toggle, or rotation while
                    // the keyboard is up. The platform layer can re-fire
                    // WillShow with the new height instead of needing a separate
                    // event variant.
                    self.keyboard_height = *height;
                    let target = self.update_target_shift(cx, *height);
                    self.animate_to_shift(cx, *time, target, *duration, *ease);
                }
                VirtualKeyboardEvent::WillHide {
                    time,
                    height: _,
                    ease,
                    duration,
                } => {
                    self.animate_to_zero(cx, *time, *duration, *ease);
                }
                VirtualKeyboardEvent::DidShow { time, height } => {
                    if *height <= 0.0 {
                        self.keyboard_height = 0.0;
                        self.animate_to_shift(
                            cx,
                            *time,
                            0.0,
                            KEYBOARD_RECONCILE_DURATION,
                            KEYBOARD_RECONCILE_EASE,
                        );
                        self.view.handle_event(cx, event, scope);
                        return;
                    }
                    self.keyboard_height = *height;
                    self.anim_state = AnimState::Open;
                    // Apply the content shift here, at event time, *before*
                    // the draw this redraw schedules. The focused field's IME
                    // `Area` is still valid right now (the upcoming draw has
                    // not yet bumped `redraw_id`), so `compute_target_shift`
                    // reads a real rect. Applying it now means that draw
                    // paints the content at the correct offset with no
                    // one-frame lag — and, crucially, no late catch-up jump
                    // when the keyboard's final per-frame height arrives and
                    // the next draw is delayed (Android can stall redraws for
                    // >200ms once the IME event stream goes quiet). If the IME
                    // area is not valid yet, fall back to the post-draw
                    // reconcile below. Shrinking doesn't need that rect.
                    if self.keyboard_resize || cx.get_ime_area_rect().size.y > 0.0 {
                        let target = self.update_target_shift(cx, *height);
                        self.set_keyboard_shift(cx, target);
                    } else if !cx.text_input_has_focus() {
                        // A field that lost the key focus and isn't drawn has no rect, so we only keep
                        // the page from sitting above the keyboard and let the reconcile take it to 0.
                        self.set_keyboard_shift(cx, self.keyboard_shift.min(*height));
                    }
                    self.redraw(cx);
                }
                VirtualKeyboardEvent::DidHide { time } => {
                    self.animate_to_zero(
                        cx,
                        *time,
                        KEYBOARD_RECONCILE_DURATION,
                        KEYBOARD_RECONCILE_EASE,
                    );
                }
            }
        }
        self.view.handle_event(cx, event, scope);
    }

    fn draw_walk(&mut self, cx: &mut Cx2d, scope: &mut Scope, walk: Walk) -> DrawStep {
        if self.draw_state.begin_with(cx, &(), |cx, _| {
            // The parent already placed this widget with its full walk —
            // margin included — through the outer turtle in `begin`. The
            // inner view re-uses its own walk for the content, so its
            // margin must be stripped here or any margin on a KeyboardView
            // is applied twice. The walk the parent passed can carry more
            // than the view's own margin: the room a window keeps back for
            // a docked design panel (`View::set_child_reserve`) and the AI
            // slot's left inset both arrive in it, and both would vacate
            // twice their width without the strip.
            let mut walk = self.view.walk(cx);
            walk.margin = Inset::default();
            walk
        }) {
            // We can miss keyboard events, e.g., while a hidden ancestor isn't passing them along,
            // so we catch up with wherever the keyboard is now.
            let time = cx.time();
            match self.anim_state {
                AnimState::Opening { duration, start_time, to_shift, .. } if time >= start_time + duration => {
                    self.set_keyboard_shift(cx, to_shift);
                    self.anim_state = AnimState::Open;
                }
                AnimState::Closing { duration, start_time, .. } if time >= start_time + duration => {
                    self.set_keyboard_shift(cx, 0.0);
                    self.anim_state = AnimState::Closed;
                    self.keyboard_height = 0.0;
                }
                AnimState::Open | AnimState::Closed => {
                    let keyboard_height = cx.keyboard.virtual_keyboard_height();
                    if (keyboard_height - self.keyboard_height).abs() > KEYBOARD_SHIFT_EPSILON {
                        if keyboard_height > 0.0 {
                            // The post-draw reconcile below moves us to wherever this keyboard needs us.
                            self.keyboard_height = keyboard_height;
                            self.anim_state = AnimState::Open;
                        } else {
                            self.set_keyboard_shift(cx, 0.0);
                            self.anim_state = AnimState::Closed;
                            self.keyboard_height = 0.0;
                        }
                    }
                }
                _ => {}
            }
            self.begin(cx, walk);
        }
        if let Some(mut walk) = self.draw_state.get() {
            if self.keyboard_resize {
                walk.height = Size::Fixed((cx.turtle().rect().size.y - self.keyboard_shift).max(1.0));
            }
            self.view.draw_walk(cx, scope, walk)?;
        }
        self.end(cx);

        // Post-children reconciliation. This is the SOLE place the shift
        // is computed during steady-state. We deliberately do NOT do a
        // pre-draw reconcile, because at that point the IME area's
        // `redraw_id` stored from the previous frame no longer matches
        // the current draw list's `redraw_id` (the redraw we scheduled
        // last frame just incremented it), so `Area::rect` returns
        // `Rect::default()` and the formula collapses to 0. A pre-draw
        // recompute against that stale rect would either skip the update
        // (if shift was already 0) or worse, *reset* a settled non-zero
        // shift to 0 each frame, oscillating forever.
        //
        // Sequence after `DidShow` arrives without a preceding useful
        // `WillShow` target (Android, or an iOS frame change where the IME
        // area was stale):
        //   Frame N: handler sets state=Open, height=H, schedules redraw.
        //   Frame N draw: shift is still 0; children draw at natural
        //     positions; the focused TextInput registers its IME area
        //     with the *current* redraw_id, which makes `ime_rect` valid
        //     here at post-draw. We compute the correct target and animate
        //     toward it instead of snapping.
        //
        // Cost: one frame (~16 ms) of unshifted content on first show.
        // Acceptable, and matches what users tolerate elsewhere.
        if matches!(self.anim_state, AnimState::Open) && self.keyboard_height > 0.0 {
            // Only reconcile on frames where the focused IME field actually
            // redrew. If it did not, `cx.get_ime_area_rect()` reads a stale
            // `Area` whose `rect()` is a zero rect; `compute_target_shift`
            // would then collapse to 0 and the reconcile would briefly
            // un-shift the already-settled content — a visible jump a fraction
            // of a second after the keyboard is fully up (e.g. when a cursor
            // blink redraws the KeyboardView but not the field). A genuine
            // field move always redraws the field, so this never misses one.
            // Shrinking, or letting go of a field that isn't ours anymore, doesn't need that rect.
            // Neither does going back down once the field lost the key focus and isn't drawn anymore.
            if self.keyboard_resize
                || !self.owns_ime(cx)
                || cx.get_ime_area_rect().size.y > 0.0
                || !cx.text_input_has_focus()
            {
                let height_changed = (self.keyboard_height
                    - self.last_reconciled_keyboard_height)
                    .abs()
                    > KEYBOARD_SHIFT_EPSILON;
                self.last_reconciled_keyboard_height = self.keyboard_height;
                let new_target = self.update_target_shift(cx, self.keyboard_height);
                if (new_target - self.keyboard_shift).abs() > KEYBOARD_SHIFT_EPSILON {
                    let time = cx.time();
                    // While the keyboard height is still arriving frame-by-frame
                    // (Android streams one `DidShow` per animation frame), snap
                    // so the content tracks the keyboard exactly — easing on top
                    // of that per-frame stream only makes the shift lag behind.
                    // Once the height has settled, a later target change is a
                    // one-off correction (the focused field's measured rect
                    // settling a beat later); ease that so it is not jarring.
                    let duration = if height_changed {
                        0.0
                    } else {
                        KEYBOARD_RECONCILE_DURATION
                    };
                    self.animate_to_shift(cx, time, new_target, duration, KEYBOARD_RECONCILE_EASE);
                }
            }
        }
        // A KeyboardView inside us can lose the focused text input to one drawn after it,
        // which it won't notice until it draws again, so we redraw everything.
        if self.outer_ime_scope == 0 {
            let ime_area_scope = cx.ime_area_scope();
            let last_ime_area_scope = std::mem::replace(&mut self.last_ime_area_scope, ime_area_scope);
            if last_ime_area_scope != ime_area_scope && self.keyboard_height > 0.0 {
                cx.redraw_all();
            }
        }
        DrawStep::done()
    }
}
