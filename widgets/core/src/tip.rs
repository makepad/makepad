//! The system HOVER-TOOLTIP facility: `Tip` + `TipLayer`.
//!
//! Declaring a tooltip is one wrapper in the DSL — no bespoke code at the
//! call site:
//!
//! ```text
//! Tip{ text: "MIDI learn"
//!     learn_btn := IconButton{ ... }
//! }
//! ```
//!
//! `Tip` is a transparent wrapper: around one control it has no layout of
//! its own. Its parent lays out the control's walk, read fresh each time it
//! is asked, and the control draws with that walk straight into the parent's
//! turtle, so a tipped control sits exactly where the bare control would —
//! bounded and basis Fills, margins, and walks a host changes at runtime
//! included. The `Tip`'s own walk and layout (size, margin, padding, flow,
//! spacing, align, background) count only when it wraps none or several
//! children. The wrapper only REPORTS hover with its text and the child's
//! FINAL screen rect.
//!
//! One `TipLayer` per window — the last child of the window's
//! overlay stack — owns the whole state machine: the ~0.5 s reveal delay
//! (so nothing flickers mid-performance), the instant-follow grace when
//! sliding between adjacent tipped controls, positioning that never covers
//! the hovered control (below it, above when there is no room), clamping
//! to the window, and the themed chrome. The layer draws on its own
//! overlay draw list, so a tip floats over every panel and splitter
//! regardless of where the control sits.
//!
//! Positioning uses the hovered widget's final rect carried in the report
//! — never mid-pass turtle state — per the overlay-layer law (deferred
//! turtle alignment drifts; final rects do not).
//!
//! The pointer is not the only way to a tip. Reaching a control by keyboard
//! raises its tip, until the control is typed into or activated. A finger
//! has no hover, so touch raises a tip by a long press, and only for as
//! long as the finger is held.

use crate::{
    badge::{BadgeIntent, BadgePalette},
    makepad_derive_widget::*,
    makepad_draw::{event::TouchState, *},
    overlay_place::{
        place_overlay, pointer_on_edge, slide_for_pointer, PlaceAlign, PlaceRequest, Placed, Placement, Pointer, Side,
    },
    view::*,
    widget::*,
};

/// Where a tip hangs, as one of the twelve places a popup can take.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Script, ScriptHook)]
#[repr(u32)]
pub enum TipPlace {
    /// Below the control, centred: the default a tooltip has always had.
    #[pick]
    Bottom = 0,
    BottomStart = 1,
    BottomEnd = 2,
    Top = 3,
    TopStart = 4,
    TopEnd = 5,
    Left = 6,
    LeftStart = 7,
    LeftEnd = 8,
    Right = 9,
    RightStart = 10,
    RightEnd = 11,
}

impl TipPlace {
    fn placement(self) -> Placement {
        let (side, align) = match self {
            TipPlace::Bottom => (Side::Bottom, PlaceAlign::Center),
            TipPlace::BottomStart => (Side::Bottom, PlaceAlign::Start),
            TipPlace::BottomEnd => (Side::Bottom, PlaceAlign::End),
            TipPlace::Top => (Side::Top, PlaceAlign::Center),
            TipPlace::TopStart => (Side::Top, PlaceAlign::Start),
            TipPlace::TopEnd => (Side::Top, PlaceAlign::End),
            TipPlace::Left => (Side::Left, PlaceAlign::Center),
            TipPlace::LeftStart => (Side::Left, PlaceAlign::Start),
            TipPlace::LeftEnd => (Side::Left, PlaceAlign::End),
            TipPlace::Right => (Side::Right, PlaceAlign::Center),
            TipPlace::RightStart => (Side::Right, PlaceAlign::Start),
            TipPlace::RightEnd => (Side::Right, PlaceAlign::End),
        };
        Placement::new(side, align)
    }
}

/// Everything a tip needs to draw itself, carried from the wrapper to the
/// layer so the layer holds no per-control settings of its own.
#[derive(Clone, Debug, PartialEq)]
pub struct TipRequest {
    pub text: String,
    /// The control's FINAL screen rect.
    pub anchor: Rect,
    pub place: TipPlace,
    /// Draw a pointer on the bubble's anchor-facing edge.
    pub arrow: bool,
    /// Wrap the text at this width; zero keeps it on one line.
    pub wrap_width: f64,
    /// Dwell before this tip reveals; negative takes the layer's own.
    pub delay_secs: f64,
    /// The role the bubble is drawn in.
    pub intent: BadgeIntent,
}

impl TipRequest {
    /// A plain tip, the way the wrapper has always asked for one.
    pub fn plain(text: String, anchor: Rect) -> Self {
        TipRequest {
            text,
            anchor,
            place: TipPlace::Bottom,
            arrow: false,
            wrap_width: 0.0,
            delay_secs: -1.0,
            intent: BadgeIntent::Neutral,
        }
    }
}

/// Hover reports from `Tip` wrappers to the window's `TipLayer`.
#[derive(Clone, Debug, PartialEq, Default)]
pub enum TipAction {
    /// The pointer entered a tipped control: its text + final screen rect.
    /// The short form, kept because hosts outside this crate raise it.
    HoverIn(String, Rect),
    /// The pointer entered a tipped control that has more to say about how
    /// its tip should look.
    HoverInWith(TipRequest),
    /// The pointer left the tipped control.
    HoverOut,
    #[default]
    None,
}

script_mod! {
    use mod.prelude.widgets_internal.*

    // Registered before the `use` below: a block's `use` is a snapshot of
    // what exists when it runs.
    mod.widgets.TipPlace = set_type_default() do #(TipPlace::script_api(vm))
    mod.widgets.splat(mod.widgets.TipPlace)

    use mod.widgets.*

    mod.widgets.DrawTipBgBase = #(DrawTipBg::script_component(vm))
    set_type_default() do #(DrawTipBg::script_shader(vm)){
        ..mod.draw.DrawQuad
    }

    mod.widgets.TipBase = #(Tip::register_widget(vm))
    mod.widgets.Tip = set_type_default() do mod.widgets.TipBase{
        width: Fit
        height: Fit
        /** where the bubble hangs: Bottom BottomStart Top Left Right and their ends */
        place: Bottom
        /** draw a pointer on the bubble's edge, aimed at the control */
        arrow: false
        /** wrap the text at this width; 0 keeps it on one line 0..600 step 10 */
        wrap_width: 0.
        /** dwell before this tip reveals; -1 takes the layer's own -1..3 step 0.05 */
        delay_secs: -1.
        /** the role the bubble is drawn in: Neutral Primary Error Warning Success Info */
        intent: Neutral
    }

    /** A tip that says something went wrong, in the error role. */
    mod.widgets.TipError = mod.widgets.Tip{
        intent: Error
    }

    /** A tip that warns, in the warning role. */
    mod.widgets.TipWarning = mod.widgets.Tip{
        intent: Warning
    }

    /** A tip with room for a sentence rather than a phrase. */
    mod.widgets.TipRich = mod.widgets.Tip{
        wrap_width: 240.
        arrow: true
    }

    mod.widgets.TipLayerBase = #(TipLayer::register_widget(vm))
    mod.widgets.TipLayer = set_type_default() do mod.widgets.TipLayerBase{
        width: Fill
        height: Fill
        /** The bubble and its pointer, drawn as ONE shape and filled once,
         * so nothing shows where the pointer meets the bubble. */
        draw_bg +: {
            color: #x10141bf2
            quad_shift: varying(vec2(0))
            quad_size: varying(vec2(0))
            vertex: fn() {
                // The bubble's rect, grown by the pointer past the edge it
                // stands out of, and by a point all round for the edge
                // smoothing that falls past the pointer's point.
                let room = vec2(1.0)
                let lead = room + max(-self.arrow_tip, vec2(0))
                let trail = room + max(self.arrow_tip - self.rect_size, vec2(0))
                self.quad_shift = -lead
                self.quad_size = self.rect_size + lead + trail
                return self.clip_and_transform_vertex(self.rect_pos - lead, self.quad_size)
            }
            pixel: fn() {
                // In the bubble's own points, where the layer put the pointer.
                let p = self.pos * self.quad_size + self.quad_shift
                let sdf = Sdf2d.viewport(p)
                sdf.box(0.5, 0.5, self.rect_size.x - 1.0, self.rect_size.y - 1.0, 4.0)
                sdf.pointer(self.arrow_base.x, self.arrow_base.y, self.arrow_tip.x, self.arrow_tip.y)
                // A fill and no outline, the way a tip bubble has always looked.
                sdf.fill(self.color)
                return sdf.result
            }
        }
        draw_text +: {
            color: #xdfe6ec
            text_style: theme.font_regular{font_size: 9}
        }
    }
}

/// The tooltip bubble and its pointer, one shape: a quad that carries the
/// colours the layer swaps per role and where the pointer stands.
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawTipBg {
    #[deref]
    draw_super: DrawQuad,
    #[live]
    color: Vec4f,
    /// The middle of the pointer's base, in the bubble's own points.
    #[live]
    arrow_base: Vec2f,
    /// The pointer's point, in the bubble's own points; the same as the base
    /// when the tip has no pointer.
    #[live]
    arrow_tip: Vec2f,
}

/// Hover dwell before a tip reveals.
const TIP_DELAY_SECS: f64 = 0.5;
/// Moving between tipped controls within this window keeps tips INSTANT
/// (the standard grace behavior).
const TIP_GRACE_SECS: f64 = 0.35;
/// Gap between the control and its tip.
const TIP_GAP: f64 = 6.0;
/// How far the system pointer reaches below and to the right of its hot
/// spot, in points (the arrow and the hand are about 22 tall, 16 wide at
/// 1x): a tip raised by hovering keeps out of that box, so the cursor never
/// sits on top of the text it is asking for.
const TIP_CURSOR_BELOW: f64 = 22.0;
const TIP_CURSOR_RIGHT: f64 = 16.0;
const TIP_PAD_X: f64 = 8.0;
const TIP_PAD_Y: f64 = 5.0;
/// Half the width of the pointer on a tip that asks for one, and how far it
/// stands out.
const TIP_ARROW: f64 = 5.0;
/// The bubble's visual corner radius. `sdf.box` draws twice the radius it
/// is given, and the bubble asks for 4, so its corners eat 8 points off
/// each end of every edge. A pointer has to stay clear of them.
const TIP_BUBBLE_R: f64 = 8.0;
/// Room kept past a pointer's point on the overlay for the edge smoothing
/// that falls beyond it.
const TIP_ROOM: f64 = 1.0;

/// How far a rounded corner of a bubble of `size` reaches along its edges
/// from each end, on the shape the bubble shader draws: a box half a point
/// in, with corners [`TIP_BUBBLE_R`] long unless the bubble is too small to
/// hold them.
fn bubble_corner(size: DVec2) -> f64 {
    0.5 + TIP_BUBBLE_R.min((size.x.min(size.y) - 1.0) * 0.5).max(0.0)
}

/// Hang a bubble of `size` off `anchor` in a pass of `pass`: where it goes,
/// and the pointer it draws when `arrow` asks for one, in its own points.
///
/// The placement comes first, then the slide off a control too small for
/// the pointer to reach its middle from where the bubble lines up, then the
/// pointer, on the straight part of the edge that faces the control. The
/// layer draws through here, and so do the tests.
fn hang_bubble(anchor: Rect, size: DVec2, pass: DVec2, place: TipPlace, arrow: bool) -> (Placed, Option<Pointer>) {
    // The room is the WHOLE PASS, which is what a tooltip may cover, and it
    // is the space the anchor rects are measured in.
    let bounds = Rect {
        pos: dvec2(2.0, 2.0),
        size: dvec2(pass.x - 4.0, pass.y - 4.0),
    };
    let placed = place_overlay(&PlaceRequest {
        anchor,
        size,
        bounds,
        gap: TIP_GAP,
        placement: place.placement(),
        match_anchor_width: false,
    });
    if !arrow {
        return (placed, None);
    }
    let corner = bubble_corner(size);
    let placed = slide_for_pointer(placed, anchor, bounds, corner + TIP_ARROW);
    // The helper only clamps the point to the bubble's extent, and on a
    // control wider than its tip that is a rounded corner, where the base
    // would leave a notch as the curve falls away under it: the pointer
    // keeps to the straight part.
    let pointer = pointer_on_edge(placed.side, size, placed.arrow_at - placed.rect.pos, TIP_ARROW, 0.5, corner);
    (placed, Some(pointer))
}

/// The anchor a hover tip hangs off, grown to take in the box the mouse
/// cursor covers when the pointer is over the control: a tip below (or to
/// the right of) a control the pointer is resting on would otherwise start
/// under the cursor. A pointer elsewhere (a tip raised by the keyboard)
/// leaves the anchor as it is.
fn clear_of_cursor(anchor: Rect, pointer: Option<DVec2>, place: TipPlace) -> Rect {
    let below = matches!(place, TipPlace::Bottom | TipPlace::BottomStart | TipPlace::BottomEnd);
    let right = matches!(place, TipPlace::Right | TipPlace::RightStart | TipPlace::RightEnd);
    rect_clear_of_cursor(anchor, pointer, below, right)
}

/// `anchor` grown by the box the cursor covers below (`below`) or to the
/// right of (`right`) the pointer, when the pointer is over it. Shared by
/// every hover tooltip.
pub(crate) fn rect_clear_of_cursor(anchor: Rect, pointer: Option<DVec2>, below: bool, right: bool) -> Rect {
    let Some(p) = pointer else { return anchor };
    let over = p.x >= anchor.pos.x - 1.0
        && p.x <= anchor.pos.x + anchor.size.x + 1.0
        && p.y >= anchor.pos.y - 1.0
        && p.y <= anchor.pos.y + anchor.size.y + 1.0;
    if !over {
        return anchor;
    }
    let mut rect = anchor;
    if below {
        let bottom = (p.y + TIP_CURSOR_BELOW - TIP_GAP).max(anchor.pos.y + anchor.size.y);
        rect.size.y = bottom - anchor.pos.y;
    }
    if right {
        let right = (p.x + TIP_CURSOR_RIGHT - TIP_GAP).max(anchor.pos.x + anchor.size.x);
        rect.size.x = right - anchor.pos.x;
    }
    rect
}

/// Transparent tooltip DECLARATION wrapper: lays its one child out as if
/// the wrapper were not there, reports hover to the window's [`TipLayer`].
///
/// `WidgetNode` is written out below rather than derived, for the methods
/// that make it transparent: `walk`, `area`, `visible` and `set_visible`.
#[derive(Script, ScriptHook, WidgetRef, WidgetSet, WidgetRegister)]
pub struct Tip {
    #[source]
    source: ScriptObjectRef,
    #[deref]
    view: View,
    /// The tip text. State-aware hosts update it with `set_text`.
    #[live]
    pub text: String,
    #[live]
    pub place: TipPlace,
    #[live]
    pub arrow: bool,
    #[live]
    pub wrap_width: f64,
    #[live(-1.0)]
    pub delay_secs: f64,
    #[live]
    pub intent: BadgeIntent,
    /// Whether the pointer is over the wrapped child right now.
    #[rust]
    hovered: bool,
    /// Whether this wrapper currently has a raised focus tip (unsuppressed
    /// key focus arrived while non-empty and visible): a tip that only
    /// answers the pointer is invisible to someone working by keyboard.
    #[rust]
    focused: bool,
    /// A mouse press, finger press or accessibility activation reached the
    /// wrapped control. Suppress the tip for the focus that press hands over.
    #[rust]
    pressed: bool,
    /// The finger that came down on the wrapped child and is still down.
    #[rust]
    finger: Option<u64>,
    /// Whether a long press on `finger` currently has a raised tip.
    #[rust]
    long_pressed: bool,
    /// Whether a press took the tip down and the pointer has not left the child since.
    #[rust]
    spent: bool,
    /// The text changed while this tip was raised: the next finished draw
    /// reports it again, so the tip on screen follows its words.
    #[rust]
    refresh_request: bool,
}

impl WidgetNode for Tip {
    fn widget_uid(&self) -> WidgetUid {
        self.view.widget_uid()
    }
    /// A wrapper whose every child is hidden is hidden too. A parent asks
    /// this before it walks the child, and a Fill wrapper along the
    /// parent's flow is deferred there — spacing taken, Fill share booked —
    /// before `draw_walk` below could return early. So the answer has to
    /// come from here, or a hidden control leaves a hole for having a tip.
    fn visible(&self) -> bool {
        self.view.visible() && !self.children_all_hidden()
    }
    fn set_visible(&mut self, cx: &mut Cx, visible: bool) {
        if !visible && self.view.visible {
            // A hidden wrapper may receive no further pointer or focus events.
            self.reset_hidden(cx, self.widget_uid());
        }
        if self.sole_child().is_none() {
            return self.view.set_visible(cx, visible);
        }
        // A forwarding wrapper never draws a turtle of its own, so the
        // view's area stays empty and `View::set_visible` would take every
        // show for a first one and repaint the whole window. The child's
        // area is the wrapper's; only a child that has never drawn needs
        // the full repaint.
        if self.view.visible != visible {
            self.view.visible = visible;
            if visible && self.area().is_empty() && !cx.is_in_draw_walk {
                cx.redraw_all();
            } else {
                self.redraw(cx);
            }
        }
    }
    /// Around one control the wrapper's area is the control's: the rect a
    /// tip hangs from, and the area that holds the key focus.
    fn area(&self) -> Area {
        match self.sole_child() {
            Some(child) => child.area(),
            None => self.view.area(),
        }
    }
    /// Around one control this is the control's walk as it is NOW, not a
    /// copy taken when the tree was built: a host that resizes the control
    /// at runtime, or restyles it by id, moves the wrapper with it.
    fn walk(&mut self, cx: &mut Cx) -> Walk {
        match self.sole_child() {
            Some(child) => child.walk(cx),
            None => self.view.walk(cx),
        }
    }
    fn redraw(&mut self, cx: &mut Cx) {
        self.view.redraw(cx)
    }
    fn set_scroll_pos(&mut self, cx: &mut Cx, v: Vec2d) {
        self.view.set_scroll_pos(cx, v)
    }
    fn children(&self, visit: &mut dyn FnMut(LiveId, WidgetRef)) {
        self.view.children(visit)
    }
    fn search_scope(&self) -> bool {
        self.view.search_scope()
    }
    fn find_widgets_from_point(&self, cx: &Cx, point: DVec2, found: &mut dyn FnMut(&WidgetRef)) {
        self.view.find_widgets_from_point(cx, point, found)
    }
    fn selection_text_len(&self) -> usize {
        self.view.selection_text_len()
    }
    fn selection_point_to_char_index(&self, cx: &Cx, abs: DVec2) -> Option<usize> {
        self.view.selection_point_to_char_index(cx, abs)
    }
    fn selection_set(&mut self, anchor: usize, cursor: usize) {
        self.view.selection_set(anchor, cursor)
    }
    fn selection_clear(&mut self) {
        self.view.selection_clear()
    }
    fn selection_select_all(&mut self) {
        self.view.selection_select_all()
    }
    fn selection_get_text_for_range(&self, start: usize, end: usize) -> String {
        self.view.selection_get_text_for_range(start, end)
    }
    fn selection_get_full_text(&self) -> String {
        self.view.selection_get_full_text()
    }
}

impl Tip {
    /// Whether the wrapper holds children and every one of them is hidden.
    fn children_all_hidden(&self) -> bool {
        !self.view.children.is_empty() && self.view.children.iter().all(|(_, child)| !child.visible())
    }

    /// The control a wrapper forwards its layout to: its child, when it
    /// has exactly one. With none or several it lays out as the view it is.
    fn sole_child(&self) -> Option<&WidgetRef> {
        match &self.view.children[..] {
            [(_, child)] => Some(child),
            _ => None,
        }
    }

    /// Takes a raised tip down: a press on the control, or nothing left to say.
    fn drop_tip(&mut self, cx: &mut Cx, uid: WidgetUid) {
        if self.hovered || self.focused || self.long_pressed {
            self.hovered = false;
            self.focused = false;
            self.long_pressed = false;
            cx.widget_action(uid, TipAction::HoverOut);
        }
    }

    fn has_active_state(&self) -> bool {
        self.hovered
            || self.focused
            || self.long_pressed
            || self.finger.is_some()
            || self.pressed
            || self.spent
    }

    /// Clears all live interaction state when the wrapper or its control hides,
    /// dropping any raised tip once.
    fn reset_hidden(&mut self, cx: &mut Cx, uid: WidgetUid) {
        self.finger = None;
        self.drop_tip(cx, uid);
        self.spent = false;
        self.pressed = false;
        self.refresh_request = false;
    }

    /// The control holding the key focus was typed into, edited, or
    /// activated from the keyboard. A tip its focus raised has said what the
    /// control is by now, and goes rather than sit over what the typing is
    /// for. Only focus arriving raises one, so it stays gone until the focus
    /// moves again. A tip the pointer raised is the pointer's to take down,
    /// and the owner rule keeps one raised over another control up.
    fn typed(&mut self, cx: &mut Cx) {
        let area = self.area();
        if self.focused && !self.hovered && !area.is_empty() && cx.has_key_focus(area) {
            self.drop_tip(cx, self.widget_uid());
        }
    }

    /// Keys that edit the focused control or activate it, as against keys
    /// that move about in it or away from it. Text arrives as its own event.
    fn edits_or_activates(key: &KeyEvent) -> bool {
        match key.key_code {
            KeyCode::Backspace
            | KeyCode::Delete
            | KeyCode::ReturnKey
            | KeyCode::NumpadEnter
            | KeyCode::Space => true,
            // Undo and redo.
            KeyCode::KeyZ => key.modifiers.is_edit_primary(),
            _ => false,
        }
    }

    /// Accessibility actions that activate or edit a control, like a pointer press
    /// or keyboard activation/edit (as against `FOCUS`, `SCROLL_INTO_VIEW`, or
    /// `SET_TEXT_SELECTION`).
    fn a11y_activates(action: a11y_tree::Actions) -> bool {
        use a11y_tree::Actions as A;
        action.intersects(
            A::PRESS
                | A::TOGGLE
                | A::SELECT
                | A::EXPAND
                | A::COLLAPSE
                | A::SHOW_MENU
                | A::INCREMENT
                | A::DECREMENT
                | A::SET_VALUE
                | A::REPLACE_TEXT,
        )
    }

    /// Whether `node` (resolved to its owning widget uid) is this `Tip` or any
    /// widget inside its wrapped subtree.
    fn owns_a11y_node(&self, cx: &Cx, node: a11y_tree::NodeId) -> bool {
        let target = WidgetUid(cx.a11y.action_owner(node).uid());
        if target == WidgetUid(0) {
            return false;
        }
        if self.widget_uid() == target {
            return true;
        }
        fn walk(widget: &WidgetRef, target: WidgetUid) -> bool {
            if widget.try_widget_uid() == Some(target) {
                return true;
            }
            let mut found = false;
            widget.try_children(&mut |_, child| {
                if !found && walk(&child, target) {
                    found = true;
                }
            });
            found
        }
        self.view.children.iter().any(|(_, child)| walk(child, target))
    }

    /// Whether the wrapped control currently holds key focus or has a pending
    /// focus request queued during the current event.
    fn focus_pending_or_held(&self, cx: &Cx) -> bool {
        let area = self.area();
        !area.is_empty() && (cx.has_key_focus(area) || cx.next_key_focus() == area)
    }

    fn reports_tip(&self) -> bool {
        self.hovered || self.focused || self.long_pressed
    }

    fn request(&self, cx: &Cx) -> TipRequest {
        TipRequest {
            text: self.text.clone(),
            anchor: self.area().rect(cx),
            place: self.place,
            arrow: self.arrow,
            wrap_width: self.wrap_width,
            delay_secs: self.delay_secs,
            intent: self.intent,
        }
    }
}

impl Widget for Tip {
    fn is_interactive(&self) -> bool {
        self.sole_child().map_or(!self.view.children.is_empty(), WidgetRef::is_interactive)
    }

    fn lets_secondary_press_through(&self) -> bool {
        self.sole_child().map_or(self.view.children.is_empty(), WidgetRef::lets_secondary_press_through)
    }

    fn semantics(&self, cx: &Cx, node: &mut a11y_tree::Node) {
        let _ = cx;
        node.role = a11y_tree::Role::Tooltip;
        // the tip describes the control it wraps (its own `text`: the Widget trait's `text()`
        // is empty here); the control keeps its name
        makepad_platform::a11y::set_string(&mut node.description, &self.text);
    }

    /// State-aware tips ("Open output window" / "Close output window"). Only a raised tip has
    /// words on screen to draw again; the wrapper itself draws none.
    fn set_text(&mut self, cx: &mut Cx, text: &str) {
        if self.text != text {
            text.clone_into(&mut self.text);
            self.refresh_request = self.reports_tip();
            if self.refresh_request {
                self.area().redraw(cx);
            }
        }
    }

    fn draw_walk(&mut self, cx: &mut Cx2d, scope: &mut Scope, walk: Walk) -> DrawStep {
        // A hidden child leaves no walk behind, so neither does its
        // wrapper: an empty Fit box would still take the parent's spacing,
        // and a control that hides itself would then shift its row by one
        // gap for having a tip. Transparent means transparent when hidden.
        // A Fill wrapper along its parent's flow never gets here when
        // hidden: `visible` above already said so.
        if self.children_all_hidden() {
            return DrawStep::done();
        }
        if !self.view.visible {
            return DrawStep::done();
        }
        // `walk` is the child's own (see `walk` above), as the parent laid
        // it out: a Fill already given its share, a margin already counted
        // once. The child takes it into the parent's turtle directly. A
        // turtle of the wrapper's own in between would size and place the
        // child a second time, against a box that is not its parent. A
        // child that yields hands its step up unchanged and is resumed
        // through here with the same walk.
        let step = match self.sole_child() {
            Some(child) => child.draw_walk(cx, scope, walk),
            None => self.view.draw_walk(cx, scope, walk),
        };
        if self.refresh_request && step.is_done() {
            self.refresh_request = false;
            if self.reports_tip() {
                if self.text.is_empty() {
                    self.drop_tip(cx, self.widget_uid());
                } else {
                    let request = self.request(cx);
                    cx.widget_action(self.widget_uid(), TipAction::HoverInWith(request));
                }
            }
        }
        step
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        // The wrapper cannot hit-test for hover itself: the child it wraps
        // claims the pointer first, and `Event::hits` answers hover only to
        // the claiming area. So use the claim itself — snapshot it around the
        // subtree dispatch (the documented `pointer_claimed_area` idiom): a
        // claim that appeared across it is the child under the pointer. This
        // also keeps tips honest under a modal grab (an open menu's
        // `sweep_lock`): a locked-out child claims nothing, so no tip. A press
        // is read the same way, a mouse button's or a finger's.
        let claimed_before = match event {
            Event::MouseMove(_) | Event::MouseDown(_) | Event::TouchUpdate(_) => {
                event.pointer_claimed_area()
            }
            _ => Area::Empty,
        };
        self.view.handle_event(cx, event, scope);
        let uid = self.widget_uid();
        // A hidden wrapper accepts no focus, press, hover, or touch state.
        if !self.view.visible {
            self.reset_hidden(cx, uid);
            return;
        }
        // A control that went away takes its tip with it: the pointer may never move again over
        // it, and a key focus stays on an area nothing draws any more. So does one a hidden
        // ancestor took out of sight (a row removed with its own button): no pointer event
        // reaches it there, only actions, which say so.
        let active = self.has_active_state();
        if active && (self.children_all_hidden() || crate::held_events::in_hidden_subtree(cx)) {
            self.reset_hidden(cx, uid);
            return;
        }
        // A raised tip whose text went empty has nothing left to say, so take it down.
        // Keep press, spend and finger bookkeeping running below while text stays empty,
        // without setting `hovered`/`focused`/`long_pressed` or emitting any tip actions for an empty tip.
        let empty = self.text.is_empty();
        if empty {
            self.drop_tip(cx, uid);
        }
        let claimed = || {
            let claimed_after = event.pointer_claimed_area();
            claimed_after != claimed_before && !claimed_after.is_empty()
        };
        match event {
            Event::MouseMove(_) => {
                let over = claimed();
                if !over {
                    self.spent = false;
                } else if !active && self.children_all_hidden() {
                    return;
                }
                if empty {
                    return;
                }
                // A press spent the tip: it stays down until the pointer leaves and returns.
                let over = over && !self.spent;
                if over != self.hovered {
                    self.hovered = over;
                    if over {
                        // The FINAL rect, straight from the drawn area — the
                        // one positioning source the overlay law allows.
                        cx.widget_action(uid, TipAction::HoverInWith(self.request(cx)));
                    } else {
                        cx.widget_action(uid, TipAction::HoverOut);
                    }
                }
            }
            Event::MouseLeave(_) | Event::ClearHover => {
                self.spent = false;
                if self.hovered {
                    self.hovered = false;
                    cx.widget_action(uid, TipAction::HoverOut);
                }
            }
            // A pressed control drops its tip, and the tip stays down while the pointer stays.
            Event::MouseDown(_) => {
                if claimed() {
                    if !active && self.children_all_hidden() {
                        return;
                    }
                    self.pressed = true;
                    self.spent = true;
                    self.drop_tip(cx, uid);
                } else {
                    self.pressed = false;
                }
            }
            Event::MouseUp(_) => {
                if self.pressed && self.finger.is_none() && !self.focus_pending_or_held(cx) {
                    self.pressed = false;
                }
            }
            // A finger landing raises nothing, not even through the focus it
            // hands the control: with no hover there is nothing to take such
            // a tip down, and it would stand over every control tapped.
            Event::TouchUpdate(touch) => {
                if let Some(start) = touch.touches.iter().find(|t| t.state == TouchState::Start) {
                    if claimed() {
                        if !active && self.children_all_hidden() {
                            return;
                        }
                        self.pressed = true;
                        self.finger = Some(start.uid);
                        self.drop_tip(cx, uid);
                    } else if self.finger.is_none() {
                        self.pressed = false;
                    }
                }
                if let Some(finger) = self.finger {
                    if touch
                        .touches
                        .iter()
                        .any(|t| t.uid == finger && matches!(t.state, TouchState::Stop | TouchState::Cancel))
                    {
                        self.finger = None;
                        if std::mem::take(&mut self.long_pressed) && !self.hovered && !self.focused {
                            cx.widget_action(uid, TipAction::HoverOut);
                        }
                        if !self.focus_pending_or_held(cx) {
                            self.pressed = false;
                        }
                    }
                }
            }
            Event::FingerCancel(cancel) => {
                // Match touch cancels by `digit_id`, never `device`: `CxFingers::queue_cancel`
                // stamps `DigitDevice::Touch { uid: 0 }` on gesture-claim and row-recycle cancels.
                if self.finger.is_some_and(|f| cancel.digit_id == live_id_num!(touch, f).into()) {
                    self.finger = None;
                    if std::mem::take(&mut self.long_pressed) && !self.hovered && !self.focused {
                        cx.widget_action(uid, TipAction::HoverOut);
                    }
                    if !self.focus_pending_or_held(cx) {
                        self.pressed = false;
                    }
                } else if self.pressed && self.finger.is_none() && cancel.digit_id == id!(mouse).into() {
                    if !self.focus_pending_or_held(cx) {
                        self.pressed = false;
                    }
                }
            }
            // Holding a finger on the control is how touch asks what it is.
            // The hold was the dwell, so the tip shows at once, and lifting
            // the finger takes it down again.
            Event::LongPress(press) if !empty && self.finger == Some(press.uid) => {
                self.long_pressed = true;
                let mut request = self.request(cx);
                request.delay_secs = 0.0;
                cx.widget_action(uid, TipAction::HoverInWith(request));
            }
            // Reaching a control by keyboard shows its tip too: the pointer
            // is not the only way in, and a tip nobody can reach by Tab is
            // a tip half the users never see.
            Event::KeyFocus(_) | Event::KeyFocusLost(_) => {
                if empty && !self.pressed {
                    return;
                }
                // An area that was never drawn is empty, and so is the key
                // focus when nothing holds it: without the guard every such
                // wrapper would count itself focused the moment focus left.
                let area = self.area();
                let focused = !area.is_empty() && cx.has_key_focus(area);
                if focused && !active && self.children_all_hidden() {
                    return;
                }
                if !focused && self.finger.is_none() {
                    self.pressed = false;
                }
                if empty {
                    return;
                }
                let show_for_focus = focused && !self.pressed;
                if show_for_focus != self.focused {
                    self.focused = show_for_focus;
                    // Focus a press handed over came by the pointer or an a11y activation.
                    if show_for_focus && !self.hovered {
                        cx.widget_action(uid, TipAction::HoverInWith(self.request(cx)));
                    } else if !show_for_focus && !self.hovered && !self.long_pressed {
                        cx.widget_action(uid, TipAction::HoverOut);
                    }
                }
            }
            Event::KeyDown(key) => {
                // The keyboard is in use: the next focus to arrive is its.
                self.pressed = false;
                if Self::edits_or_activates(key) {
                    self.typed(cx);
                }
            }
            Event::TextInput(_) | Event::TextRangeReplace(_) | Event::TextCut(_) | Event::ImeAction(_) => {
                self.typed(cx)
            }
            Event::A11yAction(request) if Self::a11y_activates(request.action) => {
                let hit = self.owns_a11y_node(cx, request.node);
                if hit {
                    if !active && self.children_all_hidden() {
                        return;
                    }
                    self.spent |= self.hovered;
                    self.drop_tip(cx, uid);
                    self.pressed = self.focus_pending_or_held(cx);
                } else {
                    self.pressed = false;
                }
            }
            Event::A11yAction(request) if request.action == a11y_tree::Actions::FOCUS => {
                self.pressed = false;
            }
            _ => {}
        }
    }
}

/// The per-window tooltip HOST: delay + grace state machine, overlay
/// drawing, clamped placement. Put ONE as the last child of the window's
/// overlay stack.
#[derive(Script, Widget)]
pub struct TipLayer {
    #[uid]
    uid: WidgetUid,
    #[source]
    source: ScriptObjectRef,
    #[walk]
    walk: Walk,
    #[redraw]
    #[live]
    draw_bg: DrawTipBg,
    #[live]
    draw_text: DrawText,
    #[rust]
    draw_list: Option<DrawList2d>,
    #[rust]
    area: Area,
    /// The tip the pointer is dwelling toward (armed by HoverIn).
    #[rust]
    pending: Option<TipRequest>,
    /// The tip on screen.
    #[rust]
    showing: Option<TipRequest>,
    /// The widget that raised the tip pending or on screen. Only its own
    /// HoverOut takes that tip down.
    #[rust]
    owner: Option<WidgetUid>,
    /// The role colours, shared with every other small mark.
    #[live]
    palette: BadgePalette,
    #[rust]
    timer: Timer,
    /// Where the mouse pointer last was, and in which window: a hover tip
    /// is placed clear of the cursor drawn there.
    #[rust]
    pointer: Option<(WindowId, DVec2)>,
    /// While the last tip was visible more recently than the grace window,
    /// the next one reveals instantly.
    #[rust]
    warm_until: f64,
}

impl ScriptHook for TipLayer {
    fn on_after_new(&mut self, vm: &mut ScriptVm) {
        self.draw_list = Some(DrawList2d::script_new(vm));
    }
}

impl TipLayer {
    /// The text of the tip pending or on screen.
    #[cfg(test)]
    pub(crate) fn held_text(&self) -> Option<String> {
        self.pending.as_ref().or(self.showing.as_ref()).map(|tip| tip.text.clone())
    }

    fn show_pending(&mut self, cx: &mut Cx) {
        if let Some(tip) = self.pending.take() {
            self.showing = Some(tip);
            self.redraw_layer(cx);
        }
    }

    fn hide(&mut self, cx: &mut Cx) {
        cx.stop_timer(self.timer);
        self.pending = None;
        self.owner = None;
        if self.showing.take().is_some() {
            self.warm_until = cx.seconds_since_app_start() + TIP_GRACE_SECS;
            self.redraw_layer(cx);
        }
    }

    fn redraw_layer(&mut self, cx: &mut Cx) {
        if let Some(draw_list) = &self.draw_list {
            draw_list.redraw(cx);
        }
        self.area.redraw(cx);
    }
}

impl Widget for TipLayer {
    fn semantics(&self, cx: &Cx, node: &mut a11y_tree::Node) {
        let _ = cx;
        node.role = a11y_tree::Role::Tooltip;
        // the tip on screen, by its text (the Widget trait's `text()` is empty here); nothing
        // shown, no name
        makepad_platform::a11y::set_string(&mut node.name, self.showing.as_ref().map_or("", |tip| tip.text.as_str()));
    }

    fn draw_walk(&mut self, cx: &mut Cx2d, _scope: &mut Scope, walk: Walk) -> DrawStep {
        // The layer's own turtle gives the origin its overlay pass is
        // shifted FROM. It is not the room a tip has to fit in: a layer
        // declared as the last child of a page gets whatever space is left
        // at the bottom of it, and clamping tips to that strip drags every
        // one of them down there. The room is the pass, below.
        cx.begin_turtle(walk, Layout::default());
        let origin = cx.turtle().rect().pos;
        cx.end_turtle_with_area(&mut self.area);
        let Some(tip) = self.showing.clone() else {
            return DrawStep::done();
        };
        let (text, anchor) = (tip.text.clone(), tip.anchor);
        let Some(draw_list) = self.draw_list.as_mut() else {
            return DrawStep::done();
        };
        // The PROVEN popup idiom (PopupMenu): bubble as turtle content
        // at the overlay root, shifted to its clamped position.
        draw_list.begin_popup_overlay(cx);
        let pass = cx.current_pass_size();
        cx.begin_root_turtle(pass, Layout::flow_down());
        let font_size = 9.0f64;
        // MEASURE the run rather than guess it: a per-character estimate
        // under-measures wide glyphs (all-caps text most of all) and the
        // bubble then clips its own last letter. The estimate stays only as
        // the fallback for text the layout engine returns no row for.
        // Line by line: a tip may carry its own line breaks (a key's
        // bindings, one per line), and the bubble is as wide as the widest
        // of them and as tall as all of them.
        let mut text_w = 0.0f64;
        let mut breaks = 0.0f64;
        for line in text.lines() {
            let line_w = self
                .draw_text
                .prepare_single_line_run(cx, line)
                .map(|run| run.width_in_lpxs as f64)
                .unwrap_or_else(|| line.chars().count() as f64 * font_size * 0.62);
            text_w = text_w.max(line_w);
            breaks += 1.0;
        }
        let breaks = breaks.max(1.0);
        // A wrapped tip is as wide as it was told and as tall as the lines
        // it needs; an unwrapped one is as tall as its own lines, one as
        // it always was.
        let (w, lines) = if tip.wrap_width > 0.0 && text_w + TIP_PAD_X * 2.0 > tip.wrap_width {
            let room = (tip.wrap_width - TIP_PAD_X * 2.0).max(font_size * 4.0);
            (tip.wrap_width, (text_w / room).ceil().max(1.0) * breaks)
        } else {
            (text_w + TIP_PAD_X * 2.0 + 4.0, breaks)
        };
        let h = font_size * 1.6 * lines + TIP_PAD_Y * 2.0;
        // The role decides the bubble's colours; Neutral keeps the chrome
        // the theme gave it, so nothing that never asked for a role moves.
        let rest_bg = self.draw_bg.color;
        let rest_ink = self.draw_text.color;
        if tip.intent != BadgeIntent::Neutral {
            let family = self.palette.family(tip.intent);
            self.draw_bg.color = family.base;
            self.draw_text.color = family.on_base;
        }
        // Where the bubble landed in the pass. Everything drawn beside it
        // is placed against this, because the pass is shifted into position
        // only at the end.
        // A pointer on the bubble's TOP or LEFT edge is drawn before the
        // bubble's own origin, and the overlay pass is sized to what was
        // drawn from that origin onward, so it was simply clipped away.
        // Inset the bubble by the pointer's length and give the shift the
        // same amount back: there is then room on every side of it.
        let inset = if tip.arrow { TIP_ARROW + TIP_ROOM } else { 0.0 };
        let pad = Inset { left: inset, top: inset, right: inset, bottom: inset };
        // No pointer until the bubble is placed: its instance is written
        // when it begins, before anything knows where it will land.
        self.draw_bg.arrow_base = Vec2f::default();
        self.draw_bg.arrow_tip = Vec2f::default();
        let bubble;
        let mut h = h;
        if lines > 1.0 {
            // Text wraps only when the turtle it is drawn into says it may,
            // so the bubble is a wrapping row with its own padding and the
            // text takes the width, finding its own height.
            //
            // That height is then MEASURED, not taken from the estimate
            // above. Words do not split, so a line holds less than the
            // width says and the guess is always short by some fraction of
            // a line: a bubble built to the guess clips its own last line
            // against its bottom edge. The estimate stays where it is
            // honest, which is deciding whether the text wraps at all.
            self.draw_bg.begin(
                cx,
                Walk {
                    width: Size::Fixed(w),
                    height: Size::fit(),
                    margin: pad,
                    ..Walk::default()
                },
                // Unclipped: the pointer is drawn outside the bubble's rect.
                Layout {
                    flow: Flow::right_wrap(),
                    padding: Inset {
                        left: TIP_PAD_X,
                        right: TIP_PAD_X,
                        top: TIP_PAD_Y,
                        bottom: TIP_PAD_Y,
                    },
                    clip_x: false,
                    clip_y: false,
                    ..Layout::default()
                },
            );
            self.draw_text.draw_walk(
                cx,
                Walk {
                    width: Size::Fixed(w - TIP_PAD_X * 2.0),
                    height: Size::fit(),
                    ..Walk::default()
                },
                Align { x: 0.0, y: 0.0 },
                &text,
            );
            self.draw_bg.end(cx);
            bubble = self.draw_bg.area().rect(cx);
            h = bubble.size.y;
        } else {
            self.draw_bg.begin(
                cx,
                Walk { margin: pad, ..Walk::fixed(w, h) },
                Layout { clip_x: false, clip_y: false, ..Layout::default() },
            );
            bubble = cx.turtle().rect();
            self.draw_text.draw_abs(
                cx,
                dvec2(bubble.pos.x + TIP_PAD_X, bubble.pos.y + TIP_PAD_Y),
                &text,
            );
            self.draw_bg.end(cx);
        }
        // One placement helper, the same one every anchored popup uses:
        // the wanted side, flipped when there is no room, shifted to stay
        // inside the window.
        let pointer_here = self
            .pointer
            .filter(|(window, _)| Some(*window) == cx.get_current_window_id())
            .map(|(_, pos)| pos);
        let anchor = clear_of_cursor(anchor, pointer_here, tip.place);
        let (placed, pointer) = hang_bubble(anchor, dvec2(w, h), pass, tip.place, tip.arrow);
        if let Some(pointer) = pointer {
            // The pointer is part of the bubble's own shape, so it goes into
            // the instance the bubble has already written: on the edge that
            // faces the control, at the point the helper worked out, so it
            // aims at the control even after a flip or a shift.
            self.draw_bg.arrow_base = pointer.base.into();
            self.draw_bg.arrow_tip = pointer.tip.into();
            self.draw_bg.update_instance_area_value(cx, ids!(arrow_base));
            self.draw_bg.update_instance_area_value(cx, ids!(arrow_tip));
        }
        self.draw_bg.color = rest_bg;
        self.draw_text.color = rest_ink;
        cx.end_pass_sized_turtle_with_shift(self.area, placed.rect.pos - origin - dvec2(inset, inset));
        draw_list.end(cx);
        DrawStep::done()
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, _scope: &mut Scope) {
        if self.timer.is_event(event).is_some() {
            self.show_pending(cx);
        }
        // Any press or scroll dismisses instantly (performance surface:
        // tips must never linger over a working hand), and so does an
        // overlay clearing hover state for everyone.
        if let Event::MouseMove(e) = event {
            self.pointer = Some((e.window_id, e.abs));
        }
        match event {
            Event::MouseDown(_) | Event::Scroll(_) | Event::ClearHover => self.hide(cx),
            // A finger landing is a press like a mouse button's.
            Event::TouchUpdate(touch) if touch.touches.iter().any(|t| t.state == TouchState::Start) => {
                self.hide(cx)
            }
            // Escape takes a tip down like anything else on the screen,
            // which matters most for one revealed by the keyboard.
            Event::KeyDown(ke) if ke.key_code == KeyCode::Escape => self.hide(cx),
            _ => {}
        }
        if let Event::Actions(actions) = event {
            for action in actions.iter() {
                let Some(action) = action.as_widget_action() else { continue };
                let request = match action.cast() {
                    TipAction::HoverIn(text, rect) => Some(TipRequest::plain(text, rect)),
                    TipAction::HoverInWith(request) => Some(request),
                    // Reports arrive in the order the tree visits the
                    // controls, not the order things happened. When focus
                    // or the pointer moves on to a control the tree visits
                    // first, that control's HoverIn is read before the
                    // HoverOut of the one it left, and a HoverOut from
                    // anyone would hide the tip that has just arrived. A
                    // control losing a focus nobody was looking at would
                    // take down another control's tip the same way.
                    TipAction::HoverOut => {
                        if self.owner == Some(action.widget_uid) {
                            self.hide(cx);
                        }
                        None
                    }
                    TipAction::None => None,
                };
                if let Some(request) = request {
                    if self.owner == Some(action.widget_uid) {
                        if self.showing.is_some() {
                            self.showing = Some(request);
                            self.redraw_layer(cx);
                        } else {
                            self.pending = Some(request);
                        }
                        continue;
                    }
                    cx.stop_timer(self.timer);
                    let now = cx.seconds_since_app_start();
                    let delay =
                        if request.delay_secs >= 0.0 { request.delay_secs } else { TIP_DELAY_SECS };
                    self.pending = Some(request);
                    self.owner = Some(action.widget_uid);
                    if self.showing.is_some() || now < self.warm_until || delay <= 0.0 {
                        // Grace: sliding along a row of tipped controls
                        // follows instantly.
                        self.show_pending(cx);
                    } else {
                        self.timer = cx.start_timeout(delay);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "tip_tests.rs"]
mod tests;
