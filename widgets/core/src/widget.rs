pub use crate::register_widget;
use {
    crate::makepad_draw::*,
    crate::makepad_script::script_err_wrong_value,
    crate::widget_async::{ScriptAsyncId, ScriptAsyncResult},
    crate::widget_tree::{set_ui_root, CxWidgetExt, WidgetTree},
    std::any::{Any, TypeId},
    std::cell::{Cell, RefCell},
    std::collections::{BTreeMap, BTreeSet},
    std::fmt,
    std::fmt::{Debug, Error, Formatter},
    std::rc::{Rc, Weak},
    std::sync::atomic::{AtomicU64, Ordering},
    std::sync::Arc,
};

static WIDGET_UID_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy)]
struct DescentState {
    depth: usize,
    origin: usize,
    limit: usize,
}

thread_local! {
    static WIDGET_DESCENT: Cell<DescentState> = const { Cell::new(DescentState { depth: 0, origin: 0, limit: 0 }) };
    static REFUSAL_LOG: RefCell<Vec<(&'static str, String)>> = const { RefCell::new(Vec::new()) };
}

/// Restores the outer traversal's depth and stack bounds on return or unwind.
struct StackDescent(DescentState);

impl StackDescent {
    #[cfg_attr(relax, relax(hot))]
    fn enter(resuming: impl FnOnce() -> bool) -> Option<Self> {
        let marker = 0u8;
        let here = std::hint::black_box(&marker) as *const u8 as usize;
        WIDGET_DESCENT.with(|slot| {
            let previous = slot.get();
            let mut state = previous;
            if state.depth == 0 || here > state.origin {
                let budget = makepad_stack_budget::native_stack_budget(here);
                #[cfg(test)]
                let budget = WIDGET_STACK_BUDGET.get().map_or(budget, |bytes| bytes.min(budget));
                state.origin = here;
                state.limit = here.saturating_sub(budget);
            } else if here <= state.limit && !resuming() {
                return None;
            }
            state.depth += 1;
            slot.set(state);
            Some(Self(previous))
        })
    }

    #[cold]
    fn refused(op: &'static str, ty: ScriptTypeId, name: impl FnOnce() -> String) {
        static REPORTED: std::sync::Mutex<BTreeSet<(&'static str, ScriptTypeId)>> =
            std::sync::Mutex::new(BTreeSet::new());
        #[cfg(test)]
        WIDGET_STACK_REFUSALS.with_borrow_mut(|ops| *ops.entry(op).or_default() += 1);
        let first = REPORTED.lock().unwrap_or_else(|e| e.into_inner()).insert((op, ty));
        if first {
            REFUSAL_LOG.with_borrow_mut(|pending| pending.push((op, name())));
        }
    }

    fn flush_log() {
        let pending = REFUSAL_LOG.take();
        for (op, name) in pending {
            log!("widget tree nested too deeply for the stack: {} of {} refused", op, name);
        }
    }
}

impl Drop for StackDescent {
    fn drop(&mut self) {
        WIDGET_DESCENT.set(self.0);
        if self.0.depth == 0 {
            Self::flush_log();
        }
    }
}

#[cfg(test)]
thread_local! {
    static WIDGET_STACK_BUDGET: Cell<Option<usize>> = const { Cell::new(None) };
    static WIDGET_STACK_REFUSALS: RefCell<BTreeMap<&'static str, usize>> = const { RefCell::new(BTreeMap::new()) };
}

#[cfg(test)]
pub(crate) fn with_widget_stack_budget<R>(bytes: usize, f: impl FnOnce() -> R) -> R {
    struct Restore(Option<usize>);
    impl Drop for Restore {
        fn drop(&mut self) {
            WIDGET_STACK_BUDGET.set(self.0);
        }
    }
    let _restore = Restore(WIDGET_STACK_BUDGET.replace(Some(bytes)));
    f()
}

#[derive(Clone, Debug, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WidgetUid(pub u64);

impl WidgetUid {
    pub fn new() -> Self {
        Self(WIDGET_UID_COUNTER.fetch_add(1, Ordering::Relaxed))
    }
}

pub trait WidgetNode: ScriptApply {
    fn widget_uid(&self) -> WidgetUid;

    #[doc(hidden)]
    fn delegate_node(&self) -> Option<&dyn Widget> {
        None
    }
    #[doc(hidden)]
    fn delegate_node_mut(&mut self) -> Option<&mut dyn Widget> {
        None
    }
    #[doc(hidden)]
    fn delegate_wrap(&self) -> Option<&WidgetRef> {
        None
    }

    /// Enumerate direct children for widget-tree indexing.
    fn children(&self, visit: &mut dyn FnMut(LiveId, WidgetRef)) {
        if let Some(wrap) = self.delegate_wrap() {
            wrap.children(visit);
        } else if let Some(node) = self.delegate_node() {
            node.children(visit);
        }
    }
    /// Forwarding hook generated for widget fields. Runtime overrides belong in
    /// [`Widget::visit_cancel`]. Structural `children` still includes cached branches.
    #[doc(hidden)]
    fn cancel_children_impl(&self, visit: &mut dyn FnMut(LiveId, WidgetRef)) -> bool {
        if !self.visible() {
            return false;
        }
        if let Some(wrap) = self.delegate_wrap() {
            return wrap.visit_cancel(visit);
        }
        if let Some(node) = self.delegate_node() {
            return node.visit_cancel(visit);
        }
        self.children(visit);
        true
    }
    fn begin_cancel_scope(&self, cx: &mut Cx) -> CancelScope {
        self.begin_cancel_scope_for(cx, CancelScopeKind::Both)
    }
    fn begin_cancel_scope_for(&self, cx: &mut Cx, kind: CancelScopeKind) -> CancelScope {
        cx.begin_widget_cancel_scope(self.widget_uid().0, kind)
    }
    /// The widget's material layers as (field name, live area): every
    /// `#[live]` draw-shader field, generated by the Widget derive. A design
    /// tool mirrors a layer's draw call through its area.
    fn layer_areas(&self) -> Vec<(&'static str, Area)> {
        Vec::new()
    }

    /// Find a descendant by child-id path, walking through `children()`.
    /// Each segment is matched anywhere in the current subtree, i.e.
    /// `a.b` behaves like `*.a.*.b`.
    fn child_by_path(&self, path: &[LiveId]) -> WidgetRef {
        child_by_path_in(path, &mut |visit| self.children(visit))
    }

    fn child(&self, id: LiveId) -> WidgetRef {
        child_in(id, &mut |visit| self.children(visit))
    }

    /// If true, global widget-tree search/flood will not traverse this node's descendants.
    /// The node is still indexed and can still be matched directly by name/path.
    fn search_scope(&self) -> bool {
        if let Some(wrap) = self.delegate_wrap() {
            wrap.search_scope()
        } else if let Some(node) = self.delegate_node() {
            node.search_scope()
        } else {
            false
        }
    }
    /// Find all widgets whose area contains the given point. Calls the closure for each found widget.
    fn find_widgets_from_point(&self, cx: &Cx, point: DVec2, found: &mut dyn FnMut(&WidgetRef)) {
        if let Some(wrap) = self.delegate_wrap() {
            wrap.find_widgets_from_point(cx, point, found);
        } else if let Some(node) = self.delegate_node() {
            node.find_widgets_from_point(cx, point, found);
        }
    }
    /// Find the first interactive widget at the given point, or None.
    fn find_interactive_widget_from_point(&self, cx: &Cx, point: DVec2) -> Option<WidgetRef> {
        first_interactive_widget_in(&mut |found| self.find_widgets_from_point(cx, point, found))
    }
    /// Whether this widget's area contains the given point. Override for widgets with
    /// multiple hit areas (e.g. TextFlowLink with drawn_areas).
    ///
    /// Uses the *clipped* rect, the same geometry `Event::hits` tests against.
    /// `Area::rect` is unclipped: a widget drawn outside its container's clip —
    /// every recycled row a `PortalList` draws past the viewport edge, anything
    /// scrolled out of a `ScrollXYView` — still reports a full-size rect at a
    /// position where nothing of it is on screen. Matching those would hand
    /// point queries a widget the user cannot see or click.
    fn point_hits_area(&self, cx: &Cx, point: DVec2) -> bool {
        let area = self.area();
        area.is_valid(cx) && area.clipped_rect(cx).contains(point)
    }
    fn walk(&mut self, cx: &mut Cx) -> Walk {
        if let Some(wrap) = self.delegate_wrap() {
            wrap.walk(cx)
        } else if let Some(node) = self.delegate_node_mut() {
            node.walk(cx)
        } else {
            Walk::default()
        }
    }
    fn area(&self) -> Area {
        if let Some(wrap) = self.delegate_wrap() {
            wrap.area()
        } else if let Some(node) = self.delegate_node() {
            node.area()
        } else {
            Area::Empty
        }
    }
    fn redraw(&mut self, cx: &mut Cx) {
        if let Some(wrap) = self.delegate_wrap() {
            wrap.redraw(cx);
        } else if let Some(node) = self.delegate_node_mut() {
            node.redraw(cx);
        }
    }
    fn set_scroll_pos(&mut self, cx: &mut Cx, v: Vec2d) {
        if let Some(wrap) = self.delegate_wrap() {
            wrap.set_scroll_pos(cx, v);
        } else if let Some(node) = self.delegate_node_mut() {
            node.set_scroll_pos(cx, v);
        }
    }
    fn set_action_data(&mut self, _data: Arc<dyn ActionTrait>) {}
    fn action_data(&self) -> Option<Arc<dyn ActionTrait>> {
        None
    }
    fn cast_inner_any(&self, _type_id: TypeId) -> Option<&dyn Any> {
        None
    }
    fn cast_inner_any_mut(&mut self, _type_id: TypeId) -> Option<&mut dyn Any> {
        None
    }

    fn set_visible(&mut self, cx: &mut Cx, visible: bool) {
        if let Some(wrap) = self.delegate_wrap() {
            wrap.set_visible(cx, visible);
        } else if let Some(node) = self.delegate_node_mut() {
            node.set_visible(cx, visible);
        }
    }
    fn visible(&self) -> bool {
        if let Some(wrap) = self.delegate_wrap() {
            wrap.visible()
        } else if let Some(node) = self.delegate_node() {
            node.visible()
        } else {
            true
        }
    }


    // Selection API - override for widgets that support text selection.
    // Containers should delegate to children (the derive macro does this
    // automatically for #[deref], #[wrap], and #[find] fields).
    fn selection_text_len(&self) -> usize {
        if let Some(wrap) = self.delegate_wrap() {
            wrap.selection_text_len()
        } else if let Some(node) = self.delegate_node() {
            node.selection_text_len()
        } else {
            0
        }
    }
    fn selection_point_to_char_index(&self, cx: &Cx, abs: DVec2) -> Option<usize> {
        if let Some(wrap) = self.delegate_wrap() {
            wrap.selection_point_to_char_index(cx, abs)
        } else if let Some(node) = self.delegate_node() {
            node.selection_point_to_char_index(cx, abs)
        } else {
            None
        }
    }
    fn selection_set(&mut self, anchor: usize, cursor: usize) {
        if let Some(wrap) = self.delegate_wrap() {
            wrap.selection_set(anchor, cursor);
        } else if let Some(node) = self.delegate_node_mut() {
            node.selection_set(anchor, cursor);
        }
    }
    fn selection_clear(&mut self) {
        if let Some(wrap) = self.delegate_wrap() {
            wrap.selection_clear();
        } else if let Some(node) = self.delegate_node_mut() {
            node.selection_clear();
        }
    }
    fn selection_select_all(&mut self) {
        if let Some(wrap) = self.delegate_wrap() {
            wrap.selection_select_all();
        } else if let Some(node) = self.delegate_node_mut() {
            node.selection_select_all();
        }
    }
    fn selection_get_text_for_range(&self, start: usize, end: usize) -> String {
        if let Some(wrap) = self.delegate_wrap() {
            wrap.selection_get_text_for_range(start, end)
        } else if let Some(node) = self.delegate_node() {
            node.selection_get_text_for_range(start, end)
        } else {
            String::new()
        }
    }
    fn selection_get_full_text(&self) -> String {
        if let Some(wrap) = self.delegate_wrap() {
            wrap.selection_get_full_text()
        } else if let Some(node) = self.delegate_node() {
            node.selection_get_full_text()
        } else {
            String::new()
        }
    }

    fn script_call_live(
        &mut self,
        _vm: &mut ScriptVm,
        _method: LiveId,
        _args: ScriptValue,
    ) -> ScriptAsyncResult {
        ScriptAsyncResult::MethodNotFound
    }

    fn script_result_live(&mut self, _vm: &mut ScriptVm, _id: ScriptAsyncId, _result: ScriptValue) {
    }
}

/// The body of [`WidgetNode::child_by_path`], shared by every widget type: the
/// provided method only hands over its `children`, so this is compiled once
/// instead of once per type.
#[inline(never)]
fn child_by_path_in(
    path: &[LiveId],
    children: &mut dyn FnMut(&mut dyn FnMut(LiveId, WidgetRef)),
) -> WidgetRef {
    fn find_descendant_by_name_bfs(
        root: &WidgetRef,
        target: LiveId,
        queue: &mut std::collections::VecDeque<WidgetRef>,
    ) -> WidgetRef {
        queue.clear();
        let mut found = WidgetRef::empty();

        if !root.try_children(&mut |name, child| {
            if found.is_empty() && name == target {
                found = child.clone();
            }
            queue.push_back(child);
        }) {
            return WidgetRef::empty();
        }
        if !found.is_empty() {
            return found;
        }

        while let Some(node) = queue.pop_front() {
            let mut found_here = WidgetRef::empty();
            if !node.try_children(&mut |name, child| {
                if found_here.is_empty() && name == target {
                    found_here = child.clone();
                }
                queue.push_back(child);
            }) {
                return WidgetRef::empty();
            }
            if !found_here.is_empty() {
                return found_here;
            }
        }

        WidgetRef::empty()
    }

    if path.is_empty() {
        return WidgetRef::empty();
    }
    let first = path[0];

    let mut queue = std::collections::VecDeque::<WidgetRef>::new();
    let mut current = WidgetRef::empty();

    queue.clear();
    children(&mut |name, child| {
        if !current.is_empty() {
            queue.push_back(child);
            return;
        }
        if name == first {
            current = child.clone();
        }
        queue.push_back(child);
    });

    if current.is_empty() {
        while let Some(node) = queue.pop_front() {
            let mut found_here = WidgetRef::empty();
            if !node.try_children(&mut |name, child| {
                if found_here.is_empty() && name == first {
                    found_here = child.clone();
                }
                queue.push_back(child);
            }) {
                return WidgetRef::empty();
            }
            if !found_here.is_empty() {
                current = found_here;
                break;
            }
        }
        if current.is_empty() {
            return current;
        }
    }

    for i in 1..path.len() {
        current = find_descendant_by_name_bfs(&current, path[i], &mut queue);
        if current.is_empty() {
            return current;
        }
    }

    current
}

/// The body of [`WidgetNode::child`], shared by every widget type.
#[inline(never)]
fn child_in(id: LiveId, children: &mut dyn FnMut(&mut dyn FnMut(LiveId, WidgetRef))) -> WidgetRef {
    let mut found: Option<WidgetRef> = None;
    children(&mut |name, child| {
        if name == id && found.as_ref().is_none_or(WidgetRef::is_empty) {
            found = Some(child);
        }
    });
    found.unwrap_or_else(WidgetRef::empty)
}

/// The body of [`WidgetNode::find_interactive_widget_from_point`], shared by
/// every widget type.
#[inline(never)]
fn first_interactive_widget_in(
    find_widgets: &mut dyn FnMut(&mut dyn FnMut(&WidgetRef)),
) -> Option<WidgetRef> {
    let mut result = None;
    find_widgets(&mut |widget| {
        if result.is_none() && widget.is_interactive() {
            result = Some(widget.clone());
        }
    });
    result
}

/// The width part of the default [`Widget::measure_width`], compiled once
/// instead of once per widget type.
#[inline(never)]
fn measure_width_from_walk(
    over: Option<&crate::width_override::WidthOverride>,
    walk: &Walk,
) -> Option<f64> {
    let width = over.and_then(|o| o.width).unwrap_or(walk.width);
    let margin = over.and_then(|o| o.margin).unwrap_or(walk.margin);
    if let Size::Fixed(w) = width {
        return Some(w + margin.width());
    }
    // A Fill takes what the others leave, so what it adds to the row's own
    // width is its minimum -- nothing, for a plain spacer. Answering None
    // here would make a row with a spacer in it unpriceable, which is most
    // rows.
    if let Size::Fill { min, .. } = width {
        return Some(min.unwrap_or(0.0) + margin.width());
    }
    None
}

pub trait Widget: WidgetNode {
    /// The OUTER width this widget would take if it were drawn now with `over`
    /// in force, its margin included -- or `None` when it cannot say without
    /// drawing.
    ///
    /// `None` is not a failure. It is the honest answer for a widget whose width
    /// is its children's business, and a caller that needs a number for every
    /// child reads one `None` as "this rung is unpriced", leaving its cost at
    /// zero -- which [`crate::button_group::concession_level`] already treats as
    /// NOT KNOWN and walks one rung per draw, exactly as it does today.
    ///
    /// The default answers for a stated width, which is free and correct for
    /// every widget. Only a `Fit`-width widget needs a body of its own, because
    /// `Turtle::next_walk_width` is NaN for `Fit` and stays NaN until the subtree
    /// has drawn.
    fn measure_width(
        &mut self,
        cx: &mut Cx2d,
        over: Option<&crate::width_override::WidthOverride>,
    ) -> Option<f64> {
        if over.is_some_and(|o| o.opaque) {
            return None;
        }
        // A block that states `visible` states it, whatever the widget is
        // wearing at the moment it is asked.
        if !over.and_then(|o| o.visible).unwrap_or_else(|| self.visible()) {
            return Some(0.0);
        }
        let walk = self.walk(cx.cx);
        measure_width_from_walk(over, &walk)
    }
    /// Visit the current active children and report whether this widget can own
    /// cancel input. Return false without visiting when inactive. Override this
    /// for runtime open states or children not represented by derived fields.
    fn visit_cancel(&self, visit: &mut dyn FnMut(LiveId, WidgetRef)) -> bool {
        self.cancel_children_impl(visit)
    }

    /// Like [`Self::visit_cancel()`], but for finding who owns a swipe that starts in `window_id`.
    fn visit_cancel_for_swipe(&self, _window_id: WindowId, visit: &mut dyn FnMut(LiveId, WidgetRef)) -> bool {
        self.visit_cancel(visit)
    }

    fn handle_event_with(
        &mut self,
        cx: &mut Cx,
        event: &Event,
        scope: &mut Scope,
        _sweep_area: Area,
    ) {
        self.handle_event(cx, event, scope)
    }
    fn handle_event(&mut self, _cx: &mut Cx, _event: &Event, _scope: &mut Scope) {}

    /// A collect run's scan (`Event::Scan`, see `makepad_platform::collect`)
    /// reached this widget: emit what it can need on the web that the run
    /// does not show by drawing it (text it can show while hidden, open
    /// text, JS sections, assets). Called once per widget, before its
    /// `handle_event` gets the same event; the event then reaches every
    /// child through `children()` whether or not `handle_event` forwards
    /// it. Widgets that create children from data spawn their variants here
    /// (see `crate::scan`). Default: nothing.
    fn scan(&mut self, _cx: &mut Cx, _scan: &ScanEvent, _scope: &mut Scope) {}

    fn script_call(
        &mut self,
        _vm: &mut ScriptVm,
        _method: LiveId,
        _args: ScriptValue,
    ) -> ScriptAsyncResult {
        ScriptAsyncResult::MethodNotFound
    }

    fn script_result(&mut self, _vm: &mut ScriptVm, _id: ScriptAsyncId, _result: ScriptValue) {}

    /// Whether this widget is interactive (wants mouse/touch events like hover, click).
    /// Defaults to true. Override to return false for non-interactive widgets.
    fn is_interactive(&self) -> bool {
        true
    }

    /// Whether a containing list may offer its row menu on a secondary press over this widget.
    fn lets_secondary_press_through(&self) -> bool {
        false
    }

    /// Whether this widget deliberately shows only part of its content
    /// (scrolls it, or keeps a caret in view): what lies outside its rect is
    /// out of view by design, not a layout fault. UI checks read this.
    fn clips_content(&self) -> bool {
        false
    }

    fn widget(&self, cx: &Cx, path: &[LiveId]) -> WidgetRef {
        let tree = cx.widget_tree();
        let uid = self.widget_uid();
        widget_in(tree, uid, path, &mut |visit| self.children(visit))
    }

    fn widgets(&self, cx: &Cx, paths: &[&[LiveId]]) -> WidgetSet {
        let tree = cx.widget_tree();
        let uid = self.widget_uid();
        widgets_in(tree, uid, paths, &mut |visit| self.children(visit))
    }

    /// Flood-fill search: find a widget by path, searching children first,
    /// then expanding outward through parents and their subtrees.
    fn widget_flood(&self, cx: &Cx, path: &[LiveId]) -> WidgetRef {
        let tree = cx.widget_tree();
        let uid = self.widget_uid();
        widget_flood_in(tree, uid, path, &mut |visit| self.children(visit))
    }

    /// Flood-fill search returning all matches, ordered by proximity.
    fn widgets_flood(&self, cx: &Cx, paths: &[&[LiveId]]) -> WidgetSet {
        let tree = cx.widget_tree();
        let uid = self.widget_uid();
        widgets_flood_in(tree, uid, paths, &mut |visit| self.children(visit))
    }

    fn draw_3d(&mut self, _cx: &mut Cx3d, _scope: &mut Scope) -> DrawStep {
        DrawStep::done()
    }

    fn draw_3d_all(&mut self, cx: &mut Cx3d, scope: &mut Scope) {
        while self.draw_3d(cx, scope).is_step() {}
    }

    fn draw_walk(&mut self, _cx: &mut Cx2d, _scope: &mut Scope, _walk: Walk) -> DrawStep {
        DrawStep::done()
    }

    fn draw(&mut self, cx: &mut Cx2d, scope: &mut Scope) -> DrawStep {
        let walk = self.walk(cx);
        self.draw_walk(cx, scope, walk)
    }

    fn draw_walk_all(&mut self, cx: &mut Cx2d, scope: &mut Scope, walk: Walk) {
        while self.draw_walk(cx, scope, walk).is_step() {}
    }

    fn draw_all(&mut self, cx: &mut Cx2d, scope: &mut Scope) {
        while self.draw(cx, scope).is_step() {}
    }

    fn draw_unscoped(&mut self, cx: &mut Cx2d) -> DrawStep {
        self.draw(cx, &mut Scope::empty())
    }

    fn draw_all_unscoped(&mut self, cx: &mut Cx2d) {
        self.draw_all(cx, &mut Scope::empty());
    }

    /// Describe this widget after drawing. The node's buffers are reused between frames.
    fn semantics(&self, _cx: &Cx, _node: &mut makepad_platform::a11y_tree::Node) {}

    /// Additional semantic nodes for items drawn without a WidgetRef. The key is stable across
    /// redraws and reordering; the builder supplies the wire id and routes actions to this widget.
    fn semantics_parts(&self, _cx: &Cx, _out: &mut Vec<(u64, Option<u64>, a11y_tree::Node)>) {}

    /// Content this widget draws without nodes, answered on request: parts matching `lookup`,
    /// in the same (key, parent key, node) form and with the same stable keys as `semantics_parts`.
    /// Runs only on a frame built for a lookup. Bounds have a centre that presses the item now;
    /// an item out of view has no bounds, `States::OFFSCREEN` and `Actions::SCROLL_INTO_VIEW`.
    fn semantics_lookup(&self, _cx: &Cx, _lookup: &SemanticLookup, _out: &mut Vec<(u64, Option<u64>, a11y_tree::Node)>) {}

    /// The area part `key` (of [`Widget::semantics_parts`]) drew as, when it drew as one of its
    /// own (a list's row): the builder then takes its bounds from that area once the frame's
    /// turtles finish, clipped by every clip it drew under, and reports it offscreen when
    /// nothing of it shows. Empty (the default): the part's node carries its own bounds.
    fn semantics_part_area(&self, _key: u64) -> Area {
        Area::Empty
    }

    fn handle_action(
        &mut self,
        _cx: &mut Cx,
        _action: &makepad_platform::a11y_tree::ActionRequest,
        _scope: &mut Scope,
    ) -> makepad_platform::a11y_tree::ActionResult {
        makepad_platform::a11y_tree::ActionResult::Unhandled
    }

    fn text(&self) -> String {
        String::new()
    }

    fn set_text(&mut self, _cx: &mut Cx, _v: &str) {}

    fn set_key_focus(&self, cx: &mut Cx) {
        cx.set_key_focus(self.area())
    }

    fn key_focus(&self, cx: &Cx) -> bool {
        cx.has_key_focus(self.area())
    }

    fn set_disabled(&mut self, _cx: &mut Cx, _disabled: bool) {}

    fn disabled(&self, _cx: &Cx) -> bool {
        false
    }









    #[doc(hidden)]
    fn widget_type_name(&self) -> &'static str {
        std::any::type_name::<Self>()
    }

    fn ref_cast_type_id(&self) -> TypeId
    where
        Self: 'static,
    {
        TypeId::of::<Self>()
    }

    fn ui_runner(&self) -> UiRunner<Self>
    where
        Self: Sized + 'static,
    {
        UiRunner::new(self.widget_uid().0 as usize)
    }
}

// The bodies of `Widget`'s tree lookups, shared by every widget type: the
// provided methods only hand over their uid and `children`, so these are
// compiled once instead of once per type.

#[inline(never)]
fn widget_in(
    tree: &WidgetTree,
    uid: WidgetUid,
    path: &[LiveId],
    children: &mut dyn FnMut(&mut dyn FnMut(LiveId, WidgetRef)),
) -> WidgetRef {
    tree.refresh_from_borrowed_dyn(uid, children);
    tree.find_within(uid, path)
}

#[inline(never)]
fn widgets_in(
    tree: &WidgetTree,
    uid: WidgetUid,
    paths: &[&[LiveId]],
    children: &mut dyn FnMut(&mut dyn FnMut(LiveId, WidgetRef)),
) -> WidgetSet {
    let mut results = WidgetSet::default();
    tree.refresh_from_borrowed_dyn(uid, children);
    for path in paths {
        results.0.extend(tree.find_all_within(uid, path));
    }
    results
}

#[inline(never)]
fn widget_flood_in(
    tree: &WidgetTree,
    uid: WidgetUid,
    path: &[LiveId],
    children: &mut dyn FnMut(&mut dyn FnMut(LiveId, WidgetRef)),
) -> WidgetRef {
    tree.refresh_from_borrowed_dyn(uid, children);
    tree.find_flood(uid, path)
}

#[inline(never)]
fn widgets_flood_in(
    tree: &WidgetTree,
    uid: WidgetUid,
    paths: &[&[LiveId]],
    children: &mut dyn FnMut(&mut dyn FnMut(LiveId, WidgetRef)),
) -> WidgetSet {
    let mut results = WidgetSet::default();
    tree.refresh_from_borrowed_dyn(uid, children);
    for path in paths {
        results.0.extend(tree.find_all_flood(uid, path));
    }
    results
}

#[derive(Clone, Copy)]
pub enum CreateAt {
    Template,
    Begin,
    After(LiveId),
    Before(LiveId),
    End,
}

pub trait DrawStepApi {
    fn done() -> DrawStep {
        Result::Ok(())
    }
    fn make_step_here(arg: WidgetRef) -> DrawStep {
        Result::Err(arg)
    }
    fn make_step() -> DrawStep {
        Result::Err(WidgetRef::empty())
    }
    fn is_done(&self) -> bool;
    fn is_step(&self) -> bool;
    fn step(self) -> Option<WidgetRef>;
}

impl DrawStepApi for DrawStep {
    fn is_done(&self) -> bool {
        match *self {
            Result::Ok(_) => true,
            Result::Err(_) => false,
        }
    }
    fn is_step(&self) -> bool {
        match *self {
            Result::Ok(_) => false,
            Result::Err(_) => true,
        }
    }

    fn step(self) -> Option<WidgetRef> {
        match self {
            Result::Ok(_) => None,
            Result::Err(nd) => Some(nd),
        }
    }
}

pub type DrawStep = Result<(), WidgetRef>;

impl dyn Widget {
    pub fn is<T: Widget + 'static>(&self) -> bool {
        let t = std::any::TypeId::of::<T>();
        let concrete = self.ref_cast_type_id();
        t == concrete
    }
    pub fn downcast_ref<T: Widget + 'static>(&self) -> Option<&T> {
        if self.is::<T>() {
            Some(unsafe { &*(self as *const dyn Widget as *const T) })
        } else {
            None
        }
    }
    pub fn downcast_mut<T: Widget + 'static>(&mut self) -> Option<&mut T> {
        if self.is::<T>() {
            Some(unsafe { &mut *(self as *const dyn Widget as *mut T) })
        } else {
            None
        }
    }
    pub fn cast_inner<T: 'static>(&self) -> Option<&T> {
        self.cast_inner_any(TypeId::of::<T>())
            .and_then(|inner| inner.downcast_ref::<T>())
    }
    pub fn cast_inner_mut<T: 'static>(&mut self) -> Option<&mut T> {
        self.cast_inner_any_mut(TypeId::of::<T>())
            .and_then(|inner| inner.downcast_mut::<T>())
    }
}

/// Makes a new widget of one registered type.
pub type WidgetFactory = fn(&mut ScriptVm) -> Box<dyn Widget>;

#[derive(Default)]
pub struct WidgetRegistry {
    pub map: BTreeMap<ScriptTypeId, (ComponentInfo, WidgetFactory)>,
}

impl ComponentRegistry for WidgetRegistry {
    fn ref_cast_type_id(&self) -> TypeId {
        TypeId::of::<WidgetRegistry>()
    }

    fn component_type(&self) -> LiveId {
        id!(Widget)
    }

    fn get_component_info(&self, name: LiveId) -> Option<ComponentInfo> {
        self.map
            .values()
            .find(|(info, _)| info.name == name)
            .map(|(info, _)| info.clone())
    }
}

impl WidgetRegistry {
    pub fn can_script_new(&self, ty: ScriptTypeId) -> bool {
        self.map.contains_key(&ty)
    }

    pub fn script_new(&self, vm: &mut ScriptVm, ty: ScriptTypeId) -> Option<Box<dyn Widget>> {
        self.map.get(&ty).map(|(_, fac)| fac(vm))
    }
}

pub struct WidgetRefInner {
    pub widget: Box<dyn Widget>,
    // Widgets implemented without a source field still retain their override object.
    a11y_source: Option<ScriptObjectRef>,
    // A yielded draw may have a turtle open until the next step of this drawing.
    pending_draw: Option<u64>,
}

impl WidgetRefInner {
    /// The redraw after an apply. An `Eval` made while the frame draws, on a
    /// widget that has not drawn in this drawing (its list is recording anew
    /// and has not reached it, as a draw that tints a row before drawing it),
    /// asks for nothing: the drawing under way draws it if it is drawn at all,
    /// and asking would record the list again in the next frame, so a draw that
    /// does this on every frame would never let the app idle. A widget the
    /// apply shows or hides, one already drawn in this drawing and one without
    /// an area are redrawn as before.
    fn redraw_after_apply(&mut self, cx: &mut Cx, apply: &Apply, was_visible: bool) {
        if apply.is_eval() && cx.in_draw_event() && self.widget.visible() == was_visible {
            let area = self.widget.area();
            if !area.is_empty() && !area.is_valid(cx) {
                return;
            }
        }
        self.widget.redraw(cx);
    }
}
#[derive(Clone, Default)]
pub struct WidgetRef(Rc<RefCell<Option<WidgetRefInner>>>);

#[derive(Clone, Default)]
pub struct WidgetWeakRef(Weak<RefCell<Option<WidgetRefInner>>>);

impl Debug for WidgetRef {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result<(), Error> {
        write!(f, "WidgetRef {}", self.widget_uid().0)
    }
}

#[derive(Default, Clone, Debug)]
pub struct WidgetSet(pub SmallVec<[WidgetRef; 2]>);

impl WidgetSet {
    pub fn is_empty(&mut self) -> bool {
        self.0.len() == 0
    }

    pub fn push(&mut self, item: WidgetRef) {
        self.0.push(item);
    }

    pub fn extend_from_set(&mut self, other: &WidgetSet) {
        for item in other.iter() {
            self.0.push(item.clone())
        }
    }

    pub fn into_first(self) -> WidgetRef {
        self.0.into_iter().next().unwrap_or_else(WidgetRef::empty)
    }

    pub fn widgets(&self, cx: &Cx, paths: &[&[LiveId]]) -> WidgetSet {
        let mut results = WidgetSet::default();
        let tree = cx.widget_tree();
        for widget in &self.0 {
            let uid = widget.widget_uid();
            if uid != WidgetUid(0) {
                if let Ok(inner) = widget.0.try_borrow() {
                    if let Some(inner) = inner.as_ref() {
                        tree.refresh_from_borrowed(uid, |visit| inner.widget.children(visit));
                    }
                }
            }
            for path in paths {
                results.0.extend(tree.find_all_within(uid, path));
            }
        }
        results
    }

    pub fn contains(&self, widget: &WidgetRef) -> bool {
        for item in &self.0 {
            if *item == *widget {
                return true;
            }
        }
        false
    }
}
/*
impl LiveHook for WidgetSet {}
impl LiveApply for WidgetSet {
    fn apply(&mut self, cx: &mut Cx, apply: &Apply, index: usize, nodes: &[LiveNode]) -> usize {
        for inner in &self.0 {
            let mut inner = inner.0.borrow_mut();
            if let Some(component) = &mut *inner {
                return component.widget.apply(cx, apply, index, nodes);
            }
        }
        nodes.skip_node(index)
    }
}*/

impl WidgetSet {
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn set_text(&self, cx: &mut Cx, v: &str) {
        for item in &self.0 {
            item.set_text(cx, v)
        }
    }

    pub fn iter(&self) -> WidgetSetIterator<'_> {
        return WidgetSetIterator {
            widget_set: self,
            index: 0,
        };
    }

    pub fn filter_actions<'a>(
        &'a self,
        actions: &'a Actions,
    ) -> impl Iterator<Item = &'a WidgetAction> {
        actions.filter_widget_actions_set(self)
    }
}

pub struct WidgetSetIterator<'a> {
    widget_set: &'a WidgetSet,
    index: usize,
}

impl<'a> Iterator for WidgetSetIterator<'a> {
    // We can refer to this type using Self::Item
    type Item = &'a WidgetRef;
    fn next(&mut self) -> Option<Self::Item> {
        if self.index < self.widget_set.0.len() {
            let idx = self.index;
            self.index += 1;
            return Some(&self.widget_set.0[idx]);
        }
        None
    }
}

impl PartialEq for WidgetRef {
    fn eq(&self, other: &WidgetRef) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    fn ne(&self, other: &WidgetRef) -> bool {
        !Rc::ptr_eq(&self.0, &other.0)
    }
}

impl PartialEq for WidgetWeakRef {
    fn eq(&self, other: &WidgetWeakRef) -> bool {
        Weak::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for WidgetWeakRef {}

impl PartialEq<WidgetRef> for WidgetWeakRef {
    fn eq(&self, other: &WidgetRef) -> bool {
        let other_weak = Rc::downgrade(&other.0);
        Weak::ptr_eq(&self.0, &other_weak)
    }
}
pub trait OptionWidgetRefExt {
    fn into_ref(self) -> WidgetRef;
}
impl OptionWidgetRefExt for Option<WidgetRef> {
    fn into_ref(self) -> WidgetRef {
        if let Some(v) = self {
            return v;
        } else {
            WidgetRef::empty()
        }
    }
}

impl WidgetRef {
    #[cfg_attr(relax, relax(hot))]
    fn descend(&self, op: &'static str, drawing: Option<u64>) -> Option<StackDescent> {
        let guard = StackDescent::enter(|| drawing.is_some_and(|id| {
            self.0.try_borrow().ok().is_some_and(|r| r.as_ref().is_some_and(|w| w.pending_draw == Some(id)))
        }));
        if guard.is_none() {
            self.note_stack_refusal(op);
        }
        guard
    }

    #[cold]
    fn note_stack_refusal(&self, op: &'static str) {
        let Ok(inner) = self.0.try_borrow() else { return };
        if let Some(inner) = inner.as_ref() {
            StackDescent::refused(op, inner.widget.script_type_id(), || inner.widget.widget_type_name().to_owned());
        }
    }

    pub fn value_is_newable_widget(vm: &mut ScriptVm, value: ScriptValue) -> bool {
        let Some(obj) = value.as_object() else {
            return false;
        };
        let Some(type_id) = vm.heap().object_type_id(obj) else {
            return false;
        };

        vm.cx()
            .components
            .get::<WidgetRegistry>()
            .can_script_new(type_id)
    }

    pub fn into_option(self) -> Option<WidgetRef> {
        if self.is_empty() {
            None
        } else {
            Some(self)
        }
    }

    pub fn empty() -> Self {
        Self(Rc::new(RefCell::new(None)))
    }

    pub fn is_empty(&self) -> bool {
        match self.0.try_borrow() {
            Ok(r) => r.as_ref().is_none(),
            Err(_) => false, // actively borrowed means not empty
        }
    }

    pub fn new_with_inner(widget: Box<dyn Widget>) -> Self {
        Self(Rc::new(RefCell::new(Some(WidgetRefInner { widget, a11y_source: None, pending_draw: None }))))
    }

    pub fn downgrade(&self) -> WidgetWeakRef {
        WidgetWeakRef(Rc::downgrade(&self.0))
    }
    /// ## handle event with a sweep area
    ///
    /// this is used for the sweep event, this fn can help to pass the event into popup,
    /// the widget should implement the `handle_event_with` fn in `impl Widget for $Widget`
    ///
    /// ### Example
    /// ```ignore
    /// impl Widget for Button {
    /// fn handle_event_with(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope, sweep_area: Area) {
    ///     let uid = self.widget_uid();
    ///
    ///     if self.animator_handle_event(cx, event).must_redraw() {
    ///         self.draw_button.redraw(cx);
    ///     }
    ///     match event.hits_with_options(cx, self.draw_button.area(), HitOptions::new().with_sweep_area(sweep_area) ) {
    ///         Hit::FingerDown(f_down) => {
    ///             if self.grab_key_focus {
    ///                  cx.set_key_focus(self.sweep_area);
    ///             }
    ///             cx.widget_action(uid, &scope.path, GButtonEvent::Pressed(f_down.modifiers));
    ///             self.animator_play(cx, ids!(hover.pressed));
    ///         }
    ///         _ =>()
    ///     }
    /// }
    /// ```
    /// ### Details
    /// See [Flexible Popup](https://palpus-rs.github.io/Gen-UI.github.io/makepad/code/widgets/flexible_popup.html)
    pub fn handle_event_with(
        &self,
        cx: &mut Cx,
        event: &Event,
        scope: &mut Scope,
        sweep_area: Area,
    ) {
        let Some(_descent) = self.descend("handle_event_with", None) else { return };
        if let Event::Scan(scan) = event {
            return crate::scan::scan_widget(self, cx, scan, event, scope);
        }
        if let Some(inner) = self.0.borrow_mut().as_mut() {
            semantic_action(&mut *inner.widget, cx, event, scope);
            inner.widget.handle_event_with(cx, event, scope, sweep_area)
        }
    }

    /// The widget's own [`Widget::scan`] and `handle_event` for a scan
    /// (see `crate::scan::scan_widget`).
    pub(crate) fn scan_inner(&self, cx: &mut Cx, scan: &ScanEvent, event: &Event, scope: &mut Scope) {
        if let Some(inner) = self.0.borrow_mut().as_mut() {
            inner.widget.scan(cx, scan, scope);
            inner.widget.handle_event(cx, event, scope);
        }
    }

    pub fn handle_event(&self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        let Some(_descent) = self.descend("handle_event", None) else { return };
        if let Event::Scan(scan) = event {
            return crate::scan::scan_widget(self, cx, scan, event, scope);
        }
        if let Some(inner) = self.0.borrow_mut().as_mut() {
            semantic_action(&mut *inner.widget, cx, event, scope);
            inner.widget.handle_event(cx, event, scope);
        }
    }

    /// Serialize the widget's CURRENT Rust field values (live + walk +
    /// layout, recursively) into a fresh script object. This is the truth
    /// after runtime applies — the `#[source]` object only holds what the
    /// DSL originally applied. The tweaker's reflection reads this.
    pub fn current_to_value(&self, vm: &mut ScriptVm) -> ScriptValue {
        let Some(_descent) = self.descend("current_to_value", None) else { return ScriptValue::NIL };
        if let Some(inner) = self.0.borrow().as_ref() {
            inner.widget.script_to_value(vm)
        } else {
            ScriptValue::NIL
        }
    }

    pub fn script_call(
        &self,
        vm: &mut ScriptVm,
        method: LiveId,
        args: ScriptValue,
    ) -> ScriptAsyncResult {
        {
            let mut borrow = self.0.borrow_mut();
            let Some(inner) = borrow.as_mut() else {
                return ScriptAsyncResult::MethodNotFound;
            };
            match inner.widget.script_call(vm, method, args) {
                ScriptAsyncResult::MethodNotFound => {}
                handled => return handled,
            }
        }
        // Visibility is a property of EVERY widget (the `Widget` trait carries
        // it, and `#[visible]` derives it), so a script gets it on every widget
        // too. It used to live in `View::script_call` alone, which meant
        // `ui.some_label.set_visible(false)` raised "method not found" — the
        // one call a responsive layout leans on hardest, silently refused on
        // every leaf widget.
        if method == id!(set_visible) {
            let Some(args_obj) = args.as_object() else {
                return ScriptAsyncResult::Return(NIL);
            };
            let value = vm.vec_value_trap(args_obj, 0);
            let visible = value
                .as_bool()
                .or_else(|| value.as_number().map(|n| n != 0.0));
            // Never guess on a bad argument: a silent default (especially
            // `true`) turns script bugs into invisible misbehavior. Keep the
            // current visibility and surface an error instead.
            let Some(visible) = visible else {
                return ScriptAsyncResult::Return(script_err_wrong_value!(
                    vm.trap(),
                    "set_visible expects a bool (or number), got {:?}",
                    value.value_type()
                ));
            };
            vm.with_cx_mut(|cx| self.set_visible(cx, visible));
            return ScriptAsyncResult::Return(NIL);
        }
        if method == id!(visible) {
            return ScriptAsyncResult::Return(self.visible().into());
        }
        ScriptAsyncResult::MethodNotFound
    }

    pub fn script_result(&self, vm: &mut ScriptVm, id: ScriptAsyncId, result: ScriptValue) {
        if let Some(inner) = self.0.borrow_mut().as_mut() {
            inner.widget.script_result(vm, id, result);
        }
    }

    /// Returns the unique ID (UID) of this widget.
    ///
    /// Returns `WidgetUid(0)` if the widget is currently borrowed or is empty.
    pub fn widget_uid(&self) -> WidgetUid {
        self.try_widget_uid().unwrap_or(WidgetUid(0))
    }

    pub fn try_widget_uid(&self) -> Option<WidgetUid> {
        self.0
            .try_borrow()
            .ok()
            .and_then(|r| r.as_ref().map(|w| w.widget.widget_uid()))
    }

    /// The widget's script type (the WidgetRegistry key).
    pub fn widget_type_id(&self) -> Option<ScriptTypeId> {
        self.0
            .try_borrow()
            .ok()
            .and_then(|r| r.as_ref().map(|w| w.widget.script_type_id()))
    }

    pub fn area(&self) -> Area {
        let Some(_descent) = self.descend("area", None) else { return Area::Empty };
        if let Some(inner) = self.0.borrow().as_ref() {
            return inner.widget.area();
        }
        Area::Empty
    }
    /*
       pub fn widget_to_data(
           &self,
           cx: &mut Cx,
           actions: &Actions,
           nodes: &mut LiveNodeVec,
           path: &[LiveId],
       ) -> bool {
           if let Some(inner) = self.0.borrow_mut().as_mut() {
               return inner.widget.widget_to_data(cx, actions, nodes, path);
           }
           false
       }
    */
    pub fn set_action_data<T: ActionTrait + PartialEq>(&self, data: T) {
        if let Some(inner) = self.0.borrow_mut().as_mut() {
            if inner.widget.action_data().is_none_or(|v| v.downcast_ref::<T>() != Some(&data)) {
                inner.widget.set_action_data(Arc::new(data));
            }
        }
    }

    pub fn set_action_data_always<T: ActionTrait>(&self, data: T) {
        if let Some(inner) = self.0.borrow_mut().as_mut() {
            inner.widget.set_action_data(Arc::new(data));
        }
    }
    /*
        pub fn data_to_widget(&self, cx: &mut Cx, nodes: &[LiveNode], path: &[LiveId]) {
            if let Some(inner) = self.0.borrow_mut().as_mut() {
                inner.widget.data_to_widget(cx, nodes, path);
            }
        }
    */
    pub fn children(&self, visit: &mut dyn FnMut(LiveId, WidgetRef)) {
        let _ = self.try_children(visit);
    }

    pub fn visit_cancel(&self, visit: &mut dyn FnMut(LiveId, WidgetRef)) -> bool {
        let Some(_descent) = self.descend("visit_cancel", None) else { return false };
        if let Ok(inner) = self.0.try_borrow() {
            if let Some(inner) = inner.as_ref() {
                return inner.widget.visit_cancel(visit);
            }
        }
        false
    }

    pub(crate) fn resolve_cancel_scope(
        &self,
        swipe_window: Option<WindowId>,
        candidate: &dyn Fn(u64) -> Option<u64>,
    ) -> Option<u64> {
        let Some(_descent) = self.descend("resolve_cancel_scope", None) else { return None };
        let inner = self.0.try_borrow().ok()?;
        let inner = inner.as_ref()?;
        let mut descendant = None;
        let mut visit = |_: LiveId, child: WidgetRef| {
            descendant = descendant.max(child.resolve_cancel_scope(swipe_window, candidate));
        };
        let active = match swipe_window {
            Some(window_id) => inner.widget.visit_cancel_for_swipe(window_id, &mut visit),
            None => inner.widget.visit_cancel(&mut visit),
        };
        if active {
            descendant.or_else(|| candidate(inner.widget.widget_uid().0))
        } else {
            None
        }
    }

    pub(crate) fn find_active_widget(&self, uid: WidgetUid, path: &mut Vec<WidgetWeakRef>) -> bool {
        let Some(_descent) = self.descend("find_active_widget", None) else { return false };
        let Ok(inner) = self.0.try_borrow() else { return false; };
        let Some(inner) = inner.as_ref() else { return false; };
        let mut found = inner.widget.widget_uid() == uid;
        let active = inner.widget.visit_cancel(&mut |_, child| {
            if !found {
                found = child.find_active_widget(uid, path);
            }
        });
        if active && found {
            // Record only the successful path, from the target back to the root.
            path.push(self.downgrade());
            true
        } else {
            if found {
                path.clear();
            }
            false
        }
    }

    pub(crate) fn active_path_is_valid(&self, uid: WidgetUid, path: &[WidgetWeakRef]) -> bool {
        if !path.last().is_some_and(|root| root == self) {
            return false;
        }
        let Some(mut child) = path[0].upgrade() else { return false; };
        if child.try_widget_uid() != Some(uid) || !child.visit_cancel(&mut |_, _| {}) {
            return false;
        }
        for parent in &path[1..] {
            let Some(parent) = parent.upgrade() else { return false; };
            let mut attached = false;
            let active = parent.visit_cancel(&mut |_, candidate| {
                attached |= candidate == child;
            });
            if !active || !attached {
                return false;
            }
            child = parent;
        }
        true
    }

    pub fn layer_areas(&self) -> Vec<(&'static str, Area)> {
        match self.0.try_borrow() {
            Ok(inner) => inner.as_ref().map(|w| w.widget.layer_areas()).unwrap_or_default(),
            Err(_) => Vec::new(),
        }
    }

    pub fn register_as_ui_root(&self, vm: &mut ScriptVm) {
        if self.is_empty() {
            return;
        }
        vm.with_cx_mut(|cx| set_ui_root(cx, self));
    }

    pub fn try_children(&self, visit: &mut dyn FnMut(LiveId, WidgetRef)) -> bool {
        let Ok(inner) = self.0.try_borrow() else {
            return false;
        };
        if let Some(inner) = inner.as_ref() {
            inner.widget.children(visit);
        }
        true
    }

    pub fn search_scope(&self) -> bool {
        self.0
            .try_borrow()
            .ok()
            .and_then(|r| r.as_ref().map(|w| w.widget.search_scope()))
            .unwrap_or(false)
    }

    pub fn find_widgets_from_point(
        &self,
        cx: &Cx,
        point: DVec2,
        found: &mut dyn FnMut(&WidgetRef),
    ) {
        let Some(_descent) = self.descend("find_widgets_from_point", None) else { return };
        if let Some(inner) = self.0.borrow().as_ref() {
            if inner.widget.point_hits_area(cx, point) {
                found(self);
            }
            inner.widget.find_widgets_from_point(cx, point, found)
        }
    }

    pub fn point_hits_area(&self, cx: &Cx, point: DVec2) -> bool {
        if let Some(inner) = self.0.borrow().as_ref() {
            inner.widget.point_hits_area(cx, point)
        } else {
            false
        }
    }

    pub fn find_interactive_widget_from_point(&self, cx: &Cx, point: DVec2) -> Option<WidgetRef> {
        let Some(_descent) = self.descend("find_interactive_widget_from_point", None) else { return None };
        if let Some(inner) = self.0.borrow().as_ref() {
            inner.widget.find_interactive_widget_from_point(cx, point)
        } else {
            None
        }
    }

    pub fn clips_content(&self) -> bool {
        self.0.borrow().as_ref().is_some_and(|inner| inner.widget.clips_content())
    }

    pub fn is_interactive(&self) -> bool {
        if let Some(inner) = self.0.borrow().as_ref() {
            inner.widget.is_interactive()
        } else {
            false
        }
    }

    pub fn lets_secondary_press_through(&self) -> bool {
        self.0.borrow().as_ref().is_some_and(|inner| inner.widget.lets_secondary_press_through())
    }

    pub fn selection_text_len(&self) -> usize {
        let Some(_descent) = self.descend("selection_text_len", None) else { return 0 };
        if let Some(inner) = self.0.borrow().as_ref() {
            inner.widget.selection_text_len()
        } else {
            0
        }
    }

    pub fn selection_point_to_char_index(&self, cx: &Cx, abs: DVec2) -> Option<usize> {
        let Some(_descent) = self.descend("selection_point_to_char_index", None) else { return None };
        if let Some(inner) = self.0.borrow().as_ref() {
            inner.widget.selection_point_to_char_index(cx, abs)
        } else {
            None
        }
    }

    pub fn selection_set(&self, anchor: usize, cursor: usize) {
        let Some(_descent) = self.descend("selection_set", None) else { return };
        if let Some(inner) = self.0.borrow_mut().as_mut() {
            inner.widget.selection_set(anchor, cursor)
        }
    }

    pub fn selection_clear(&self) {
        let Some(_descent) = self.descend("selection_clear", None) else { return };
        if let Some(inner) = self.0.borrow_mut().as_mut() {
            inner.widget.selection_clear()
        }
    }

    pub fn selection_select_all(&self) {
        let Some(_descent) = self.descend("selection_select_all", None) else { return };
        if let Some(inner) = self.0.borrow_mut().as_mut() {
            inner.widget.selection_select_all()
        }
    }

    pub fn selection_get_text_for_range(&self, start: usize, end: usize) -> String {
        let Some(_descent) = self.descend("selection_get_text_for_range", None) else { return String::new() };
        if let Some(inner) = self.0.borrow().as_ref() {
            inner.widget.selection_get_text_for_range(start, end)
        } else {
            String::new()
        }
    }

    pub fn selection_get_full_text(&self) -> String {
        let Some(_descent) = self.descend("selection_get_full_text", None) else { return String::new() };
        if let Some(inner) = self.0.borrow().as_ref() {
            inner.widget.selection_get_full_text()
        } else {
            String::new()
        }
    }

    pub fn child_by_path(&self, path: &[LiveId]) -> WidgetRef {
        if let Ok(inner) = self.0.try_borrow() {
            if let Some(inner) = inner.as_ref() {
                return inner.widget.child_by_path(path);
            }
        }
        WidgetRef::empty()
    }

    pub fn child(&self, id: LiveId) -> WidgetRef {
        if let Ok(inner) = self.0.try_borrow() {
            if let Some(inner) = inner.as_ref() {
                return inner.widget.child(id);
            }
        }
        WidgetRef::empty()
    }

    /// Tells the tree this widget's children as they are now, unless it is being borrowed.
    pub(crate) fn refresh_tree(&self, cx: &Cx) {
        if let Ok(Some(inner)) = self.0.try_borrow().as_deref() {
            cx.widget_tree().refresh_from_borrowed(inner.widget.widget_uid(), |visit| inner.widget.children(visit));
        }
    }

    pub fn widget(&self, cx: &Cx, path: &[LiveId]) -> WidgetRef {
        let tree = cx.widget_tree();
        if let Ok(inner) = self.0.try_borrow() {
            if let Some(inner) = inner.as_ref() {
                let uid = inner.widget.widget_uid();
                if uid != WidgetUid(0) {
                    tree.refresh_from_borrowed(uid, |visit| inner.widget.children(visit));
                    return tree.find_within(uid, path);
                }
            } else {
                return WidgetRef::empty();
            }
        }
        tree.find_within(self.widget_uid(), path)
    }

    pub fn widgets(&self, cx: &Cx, paths: &[&[LiveId]]) -> WidgetSet {
        let mut results = WidgetSet::default();
        let tree = cx.widget_tree();
        let mut uid = self.widget_uid();
        if let Ok(inner) = self.0.try_borrow() {
            if let Some(inner) = inner.as_ref() {
                let inner_uid = inner.widget.widget_uid();
                if inner_uid != WidgetUid(0) {
                    tree.refresh_from_borrowed(inner_uid, |visit| inner.widget.children(visit));
                    uid = inner_uid;
                }
            } else {
                return results;
            }
        }
        for path in paths {
            results.0.extend(tree.find_all_within(uid, path));
        }
        results
    }

    pub fn widget_set(&self, cx: &Cx, paths: &[&[LiveId]]) -> WidgetSet {
        self.widgets(cx, paths)
    }

    pub fn widget_flood(&self, cx: &Cx, path: &[LiveId]) -> WidgetRef {
        let tree = cx.widget_tree();
        if let Ok(inner) = self.0.try_borrow() {
            if let Some(inner) = inner.as_ref() {
                let uid = inner.widget.widget_uid();
                if uid != WidgetUid(0) {
                    tree.refresh_from_borrowed(uid, |visit| inner.widget.children(visit));
                    return tree.find_flood(uid, path);
                }
            } else {
                return WidgetRef::empty();
            }
        }
        tree.find_flood(self.widget_uid(), path)
    }

    pub fn widgets_flood(&self, cx: &Cx, paths: &[&[LiveId]]) -> WidgetSet {
        let mut results = WidgetSet::default();
        let tree = cx.widget_tree();
        let mut uid = self.widget_uid();
        if let Ok(inner) = self.0.try_borrow() {
            if let Some(inner) = inner.as_ref() {
                let inner_uid = inner.widget.widget_uid();
                if inner_uid != WidgetUid(0) {
                    tree.refresh_from_borrowed(inner_uid, |visit| inner.widget.children(visit));
                    uid = inner_uid;
                }
            } else {
                return results;
            }
        }
        for path in paths {
            results.0.extend(tree.find_all_flood(uid, path));
        }
        results
    }

    #[cfg_attr(relax, relax(hot))]
    pub fn draw_walk(&self, cx: &mut Cx2d, scope: &mut Scope, walk: Walk) -> DrawStep {
        let Some(_descent) = self.descend("draw_walk", Some(cx.redraw_id())) else { return DrawStep::done() };
        let _phase = makepad_draw::makepad_platform::thread::ui_phase(
            makepad_draw::makepad_platform::thread::UiPhase::WidgetDraw,
        );
        if let Some(inner) = self.0.borrow_mut().as_mut() {
            cx.enter_nesting_depth();
            let text_owner = if cx.text_runs.is_some() { cx.enter_text_owner(inner.widget.widget_uid().0) } else { 0 };
            let draw_owner = if cx.draw_owners.is_some() { cx.enter_draw_owner(inner.widget.widget_uid().0) } else { 0 };
            let timed = crate::draw_times::enter(cx, inner.widget.widget_uid());
            if cx.sploded_active() {
                let uid = inner.widget.widget_uid();
                let depth = cx.nesting_depth;
                cx.sploded_note_depth(uid.0, depth);
            }
            let step = if cx.a11y.on {
                semantic_draw(&mut *inner.widget, inner.a11y_source.as_ref(), cx, scope, SemanticDraw::Walk(walk)).step()
            } else {
                inner.widget.draw_walk(cx, scope, walk).step()
            };
            if cx.text_runs.is_some() {
                cx.exit_text_owner(text_owner);
            }
            if cx.draw_owners.is_some() {
                cx.exit_draw_owner(draw_owner);
            }
            if let Some(timed) = timed {
                crate::draw_times::exit(timed);
            }
            cx.exit_nesting_depth();
            inner.pending_draw = step.as_ref().map(|_| cx.redraw_id());
            if let Some(nd) = step {
                if nd.is_empty() {
                    return DrawStep::make_step_here(self.clone());
                }
                return DrawStep::make_step_here(nd);
            }
        }
        DrawStep::done()
    }

    pub fn draw_walk_all(&self, cx: &mut Cx2d, scope: &mut Scope, walk: Walk) {
        let Some(_descent) = self.descend("draw_walk_all", Some(cx.redraw_id())) else { return };
        let _phase = makepad_draw::makepad_platform::thread::ui_phase(
            makepad_draw::makepad_platform::thread::UiPhase::WidgetDraw,
        );
        if let Some(inner) = self.0.borrow_mut().as_mut() {
            cx.enter_nesting_depth();
            let text_owner = if cx.text_runs.is_some() { cx.enter_text_owner(inner.widget.widget_uid().0) } else { 0 };
            let draw_owner = if cx.draw_owners.is_some() { cx.enter_draw_owner(inner.widget.widget_uid().0) } else { 0 };
            let timed = crate::draw_times::enter(cx, inner.widget.widget_uid());
            if cx.sploded_active() {
                let uid = inner.widget.widget_uid();
                let depth = cx.nesting_depth;
                cx.sploded_note_depth(uid.0, depth);
            }
            if cx.a11y.on {
                let _ = semantic_draw(&mut *inner.widget, inner.a11y_source.as_ref(), cx, scope, SemanticDraw::WalkAll(walk));
            } else {
                inner.widget.draw_walk_all(cx, scope, walk);
            }
            inner.pending_draw = None;
            if cx.text_runs.is_some() {
                cx.exit_text_owner(text_owner);
            }
            if cx.draw_owners.is_some() {
                cx.exit_draw_owner(draw_owner);
            }
            if let Some(timed) = timed {
                crate::draw_times::exit(timed);
            }
            cx.exit_nesting_depth();
        }
    }

    pub fn draw_3d_all(&self, cx: &mut Cx3d, scope: &mut Scope) {
        let Some(_descent) = self.descend("draw_3d_all", Some(cx.redraw_id())) else { return };
        if let Some(inner) = self.0.borrow_mut().as_mut() {
            inner.widget.draw_3d_all(cx, scope);
            inner.pending_draw = None;
        }
    }

    pub fn draw_3d(&mut self, cx: &mut Cx3d, scope: &mut Scope) -> DrawStep {
        let Some(_descent) = self.descend("draw_3d", Some(cx.redraw_id())) else { return DrawStep::done() };
        if let Some(inner) = self.0.borrow_mut().as_mut() {
            let step = inner.widget.draw_3d(cx, scope).step();
            inner.pending_draw = step.as_ref().map(|_| cx.redraw_id());
            if let Some(nd) = step {
                if nd.is_empty() {
                    return DrawStep::make_step_here(self.clone());
                }
                return DrawStep::make_step_here(nd);
            }
        }
        DrawStep::done()
    }

    pub fn draw(&mut self, cx: &mut Cx2d, scope: &mut Scope) -> DrawStep {
        let Some(_descent) = self.descend("draw", Some(cx.redraw_id())) else { return DrawStep::done() };
        if let Some(inner) = self.0.borrow_mut().as_mut() {
            cx.enter_nesting_depth();
            let text_owner = if cx.text_runs.is_some() { cx.enter_text_owner(inner.widget.widget_uid().0) } else { 0 };
            let draw_owner = if cx.draw_owners.is_some() { cx.enter_draw_owner(inner.widget.widget_uid().0) } else { 0 };
            let timed = crate::draw_times::enter(cx, inner.widget.widget_uid());
            if cx.sploded_active() {
                let uid = inner.widget.widget_uid();
                let depth = cx.nesting_depth;
                cx.sploded_note_depth(uid.0, depth);
            }
            let step = if cx.a11y.on {
                semantic_draw(&mut *inner.widget, inner.a11y_source.as_ref(), cx, scope, SemanticDraw::Draw).step()
            } else { inner.widget.draw(cx, scope).step() };
            if cx.text_runs.is_some() {
                cx.exit_text_owner(text_owner);
            }
            if cx.draw_owners.is_some() {
                cx.exit_draw_owner(draw_owner);
            }
            if let Some(timed) = timed {
                crate::draw_times::exit(timed);
            }
            cx.exit_nesting_depth();
            inner.pending_draw = step.as_ref().map(|_| cx.redraw_id());
            if let Some(nd) = step {
                if nd.is_empty() {
                    return DrawStep::make_step_here(self.clone());
                }
                return DrawStep::make_step_here(nd);
            }
        }
        DrawStep::done()
    }

    pub fn draw_unscoped(&mut self, cx: &mut Cx2d) -> DrawStep {
        let Some(_descent) = self.descend("draw_unscoped", Some(cx.redraw_id())) else { return DrawStep::done() };
        if let Some(inner) = self.0.borrow_mut().as_mut() {
            cx.enter_nesting_depth();
            let text_owner = if cx.text_runs.is_some() { cx.enter_text_owner(inner.widget.widget_uid().0) } else { 0 };
            let draw_owner = if cx.draw_owners.is_some() { cx.enter_draw_owner(inner.widget.widget_uid().0) } else { 0 };
            let timed = crate::draw_times::enter(cx, inner.widget.widget_uid());
            if cx.sploded_active() {
                let uid = inner.widget.widget_uid();
                let depth = cx.nesting_depth;
                cx.sploded_note_depth(uid.0, depth);
            }
            let step = inner.widget.draw(cx, &mut Scope::empty()).step();
            if cx.text_runs.is_some() {
                cx.exit_text_owner(text_owner);
            }
            if cx.draw_owners.is_some() {
                cx.exit_draw_owner(draw_owner);
            }
            if let Some(timed) = timed {
                crate::draw_times::exit(timed);
            }
            cx.exit_nesting_depth();
            inner.pending_draw = step.as_ref().map(|_| cx.redraw_id());
            if let Some(nd) = step {
                if nd.is_empty() {
                    return DrawStep::make_step_here(self.clone());
                }
                return DrawStep::make_step_here(nd);
            }
        }
        DrawStep::done()
    }

    #[cfg_attr(relax, relax(hot))]
    pub fn walk(&self, cx: &mut Cx) -> Walk {
        let Some(_descent) = self.descend("walk", None) else { return Walk::default() };
        if let Some(inner) = self.0.borrow_mut().as_mut() {
            return inner.widget.walk(cx);
        }
        Walk::default()
    }

    // forwarding Widget trait
    pub fn redraw(&self, cx: &mut Cx) {
        let Some(_descent) = self.descend("redraw", None) else { return };
        if let Some(inner) = self.0.borrow_mut().as_mut() {
            return inner.widget.redraw(cx);
        }
    }

    pub fn set_scroll_pos(&self, cx: &mut Cx, v: Vec2d) {
        if let Some(inner) = self.0.borrow_mut().as_mut() {
            return inner.widget.set_scroll_pos(cx, v);
        }
    }

    pub fn set_visible(&self, cx: &mut Cx, visible: bool) {
        if let Some(inner) = self.0.borrow_mut().as_mut() {
            return inner.widget.set_visible(cx, visible);
        }
    }

    #[cfg_attr(relax, relax(hot))]
    pub fn visible(&self) -> bool {
        if let Some(inner) = self.0.borrow().as_ref() {
            return inner.widget.visible();
        }
        true
    }

    /// What this child would be worth on a row, with `over` in force.
    ///
    /// A row holds its children as refs, and the ref's inner is private, so
    /// without this a caller cannot reach the widget's own answer at all.
    pub fn measure_width(
        &self,
        cx: &mut Cx2d,
        over: Option<&crate::width_override::WidthOverride>,
    ) -> Option<f64> {
        let Some(_descent) = self.descend("measure_width", None) else { return None };
        self.0.borrow_mut().as_mut()?.widget.measure_width(cx, over)
    }

    pub fn text(&self) -> String {
        if let Some(inner) = self.0.borrow_mut().as_mut() {
            inner.widget.text()
        } else {
            String::new()
        }
    }

    pub fn set_text(&self, cx: &mut Cx, v: &str) {
        if let Some(inner) = self.0.borrow_mut().as_mut() {
            inner.widget.set_text(cx, v)
        }
    }

    pub fn key_focus(&self, cx: &Cx) -> bool {
        if let Some(inner) = self.0.borrow().as_ref() {
            inner.widget.key_focus(cx)
        } else {
            false
        }
    }

    pub fn set_key_focus(&self, cx: &mut Cx) {
        if let Some(inner) = self.0.borrow_mut().as_mut() {
            inner.widget.set_key_focus(cx)
        }
    }

    /// Reaches the widget only when its state differs, so a widget with a `set_disabled` of its own
    /// needs a [`Widget::disabled`] that answers it.
    pub fn set_disabled(&self, cx: &mut Cx, disabled: bool) {
        if let Some(inner) = self.0.borrow_mut().as_mut() {
            if inner.widget.disabled(cx) != disabled {
                inner.widget.set_disabled(cx, disabled);
            }
        }
    }

    pub fn disabled(&self, cx: &Cx) -> bool {
        if let Some(inner) = self.0.borrow().as_ref() {
            return inner.widget.disabled(cx);
        }
        true
    }









    pub fn draw_all(&self, cx: &mut Cx2d, scope: &mut Scope) {
        let Some(_descent) = self.descend("draw_all", Some(cx.redraw_id())) else { return };
        if let Some(inner) = self.0.borrow_mut().as_mut() {
            if cx.a11y.on { let _ = semantic_draw(&mut *inner.widget, inner.a11y_source.as_ref(), cx, scope, SemanticDraw::All); }
            else { inner.widget.draw_all(cx, scope); }
            inner.pending_draw = None;
        }
    }

    pub fn action_data(&self) -> Option<Arc<dyn ActionTrait>> {
        if let Some(inner) = self.0.borrow().as_ref() {
            return inner.widget.action_data();
        }
        None
    }

    pub fn filter_actions<'a>(
        &'a self,
        actions: &'a Actions,
    ) -> impl Iterator<Item = &'a WidgetAction> {
        actions.filter_widget_actions(self.widget_uid())
    }

    pub fn draw_all_unscoped(&self, cx: &mut Cx2d) {
        let Some(_descent) = self.descend("draw_all_unscoped", Some(cx.redraw_id())) else { return };
        if let Some(inner) = self.0.borrow_mut().as_mut() {
            inner.widget.draw_all_unscoped(cx);
            inner.pending_draw = None;
        }
    }

    // `borrow`/`borrow_mut`/`cast_inner*` are called with ~160 widget types;
    // the RefCell borrow and the type check run in the non-generic
    // `*_dyn` bodies, the generic shells only cast the pointer.

    #[inline(never)]
    fn borrow_mut_dyn(&self, type_id: TypeId) -> Option<std::cell::RefMut<'_, dyn Widget + 'static>> {
        std::cell::RefMut::filter_map(self.0.borrow_mut(), |inner| match inner.as_mut() {
            Some(inner) if inner.widget.ref_cast_type_id() == type_id => Some(&mut *inner.widget),
            _ => None,
        })
        .ok()
    }

    #[inline(never)]
    fn borrow_dyn(&self, type_id: TypeId) -> Option<std::cell::Ref<'_, dyn Widget + 'static>> {
        std::cell::Ref::filter_map(self.0.borrow(), |inner| match inner.as_ref() {
            Some(inner) if inner.widget.ref_cast_type_id() == type_id => Some(&*inner.widget),
            _ => None,
        })
        .ok()
    }

    #[inline(never)]
    fn cast_inner_mut_dyn(&self, type_id: TypeId) -> Option<std::cell::RefMut<'_, dyn Any + 'static>> {
        std::cell::RefMut::filter_map(self.0.borrow_mut(), |inner| {
            inner.as_mut().and_then(|inner| inner.widget.cast_inner_any_mut(type_id))
        })
        .ok()
    }

    #[inline(never)]
    fn cast_inner_dyn(&self, type_id: TypeId) -> Option<std::cell::Ref<'_, dyn Any + 'static>> {
        std::cell::Ref::filter_map(self.0.borrow(), |inner| {
            inner.as_ref().and_then(|inner| inner.widget.cast_inner_any(type_id))
        })
        .ok()
    }

    pub fn borrow_mut<T: 'static + Widget>(&self) -> Option<std::cell::RefMut<'_, T>> {
        let widget = self.borrow_mut_dyn(TypeId::of::<T>())?;
        // SAFETY: `borrow_mut_dyn` checked the concrete type is `T`, as
        // `<dyn Widget>::downcast_mut` does.
        Some(std::cell::RefMut::map(widget, |w| unsafe {
            &mut *(w as *mut dyn Widget as *mut T)
        }))
    }

    pub fn cast_inner_mut<T: 'static>(&self) -> Option<std::cell::RefMut<'_, T>> {
        std::cell::RefMut::filter_map(self.cast_inner_mut_dyn(TypeId::of::<T>())?, |inner| {
            inner.downcast_mut::<T>()
        })
        .ok()
    }

    pub fn borrow<T: 'static + Widget>(&self) -> Option<std::cell::Ref<'_, T>> {
        let widget = self.borrow_dyn(TypeId::of::<T>())?;
        // SAFETY: `borrow_dyn` checked the concrete type is `T`, as
        // `<dyn Widget>::downcast_ref` does.
        Some(std::cell::Ref::map(widget, |w| unsafe {
            &*(w as *const dyn Widget as *const T)
        }))
    }

    pub fn cast_inner<T: 'static>(&self) -> Option<std::cell::Ref<'_, T>> {
        std::cell::Ref::filter_map(self.cast_inner_dyn(TypeId::of::<T>())?, |inner| {
            inner.downcast_ref::<T>()
        })
        .ok()
    }

    fn script_apply(
        &self,
        vm: &mut ScriptVm,
        apply: &Apply,
        scope: &mut Scope,
        value: ScriptValue,
    ) {
        // Get the TypeId from the value if it's an object with a registered type
        let type_id = if let Some(obj) = value.as_object() {
            vm.heap().object_type_id(obj)
        } else {
            None
        };

        let Some(_descent) = StackDescent::enter(|| false) else {
            if let Some(ty) = type_id {
                StackDescent::refused("script_apply", ty, || {
                    vm.cx().components.get::<WidgetRegistry>().map.get(&ty)
                        .map_or_else(|| format!("{ty:?}"), |(info, _)| info.name.to_string())
                });
            } else {
                self.note_stack_refusal("script_apply");
            }
            return;
        };
        let mut inner = self.0.borrow_mut();
        let mut set_ui_after_apply = false;

        // Check if we already have a widget
        if let Some(component) = &mut *inner {
            if let Some(type_id) = type_id {
                // We have a type_id from the value - check if it matches
                if component.widget.script_type_id() != type_id {
                    // Type changed, drop old component
                    *inner = None;
                } else {
                    // Type matches, apply to existing widget and redraw
                    let was_visible = component.widget.visible();
                    component.widget.script_apply(vm, apply, scope, value);
                    if component.widget.script_source() == ScriptObject::ZERO && !apply.is_eval() && apply.is_from_script() {
                        component.a11y_source = value.as_object().map(|object| vm.new_object_ref(object));
                    }
                    component.redraw_after_apply(vm.cx_mut(), apply, was_visible);
                    return;
                }
            } else {
                // No type_id in value, apply to existing widget anyway
                let was_visible = component.widget.visible();
                component.widget.script_apply(vm, apply, scope, value);
                if component.widget.script_source() == ScriptObject::ZERO && !apply.is_eval() && apply.is_from_script() {
                    component.a11y_source = value.as_object().map(|object| vm.new_object_ref(object));
                }
                component.redraw_after_apply(vm.cx_mut(), apply, was_visible);
                return;
            }
        }

        // If we have a type_id, create a new widget via the registry
        if let Some(type_id) = type_id {
            // Clone the components Rc to avoid borrow issues with vm
            let components = vm.cx_mut().components.clone();

            // Get the WidgetRegistry and create a new widget
            // Separate statement to ensure Ref is dropped before components
            let new_widget = components.get::<WidgetRegistry>().script_new(vm, type_id);

            if let Some(new_widget) = new_widget {
                *inner = Some(WidgetRefInner { widget: new_widget, a11y_source: None, pending_draw: None });
                if type_id == crate::Root::script_type_id_static() {
                    set_ui_after_apply = true;
                }
                // Apply value to the new widget and redraw
                if let Some(component) = &mut *inner {
                    component.widget.script_apply(vm, apply, scope, value);
                    if component.widget.script_source() == ScriptObject::ZERO && !apply.is_eval() && apply.is_from_script() {
                        component.a11y_source = value.as_object().map(|object| vm.new_object_ref(object));
                    }
                    let cx = vm.cx_mut();
                    component.widget.redraw(cx);
                }
            }
        }
        drop(inner);
        if set_ui_after_apply {
            vm.with_cx_mut(|cx| set_ui_root(cx, self));
        }
    }

    /// `Apply::Animate` of `value` onto the widget this ref holds, without the
    /// unconditional `redraw` of [`WidgetRef::script_apply`]: shader instance
    /// values land in the GPU buffer directly, and a caller that moved layout
    /// fields redraws itself. Nothing is created: an empty ref (or one that is
    /// already borrowed, such as the calling widget's own ref from inside its
    /// `handle_event`) answers `false` and is left untouched.
    pub(crate) fn script_apply_animate(&self, vm: &mut ScriptVm, value: ScriptValue) -> bool {
        let Some(_descent) = self.descend("script_apply_animate", None) else { return false };
        let Ok(mut inner) = self.0.try_borrow_mut() else {
            return false;
        };
        let Some(component) = inner.as_mut() else {
            return false;
        };
        component
            .widget
            .script_apply(vm, &Apply::Animate, &mut Scope::empty(), value);
        true
    }
}

impl WidgetWeakRef {
    pub fn upgrade(&self) -> Option<WidgetRef> {
        self.0.upgrade().map(WidgetRef)
    }

    pub fn to_widget_ref(&self) -> WidgetRef {
        self.upgrade().unwrap_or_else(WidgetRef::empty)
    }
}

impl ScriptHook for WidgetRef {}
impl ScriptApply for WidgetRef {
    fn script_apply(
        &mut self,
        vm: &mut ScriptVm,
        apply: &Apply,
        scope: &mut Scope,
        value: ScriptValue,
    ) {
        <WidgetRef>::script_apply(self, vm, apply, scope, value)
    }

    fn script_source(&self) -> ScriptObject {
        if let Some(inner) = self.0.borrow().as_ref() {
            inner.widget.script_source()
        } else {
            ScriptObject::ZERO
        }
    }

    /// The heap the widget's `#[source]` lives in; 0 when unknown, empty or
    /// borrowed right now (never panics, unlike `script_source`).
    fn script_source_heap_key(&self) -> usize {
        match self.0.try_borrow() {
            Ok(inner) => inner
                .as_ref()
                .map_or(0, |inner| inner.widget.script_source_heap_key()),
            Err(_) => 0,
        }
    }
}

impl ScriptNew for WidgetRef {
    fn script_new(_vm: &mut ScriptVm) -> Self {
        Self(Rc::new(RefCell::new(None)))
    }

    fn script_type_check(_heap: &ScriptHeap, value: ScriptValue) -> bool {
        // WidgetRef is a polymorphic container that can hold any widget type.
        // Accept nil (for empty widget refs) or any object.
        // The actual widget type validation happens at apply time when we
        // look up the type in the WidgetRegistry.
        value.is_nil() || value.is_object()
    }
}

pub trait WidgetActionTrait: 'static + Send + Sync {
    fn ref_cast_type_id(&self) -> TypeId;
    fn debug_fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
    fn box_clone(&self) -> Box<dyn WidgetActionTrait>;
}

pub trait ActionDefault {
    fn default_ref(&self) -> Box<dyn WidgetActionTrait>;
}

impl<T: 'static + ?Sized + Clone + Debug + Send + Sync> WidgetActionTrait for T {
    fn ref_cast_type_id(&self) -> TypeId {
        TypeId::of::<T>()
    }

    fn box_clone(&self) -> Box<dyn WidgetActionTrait> {
        Box::new((*self).clone())
    }
    fn debug_fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.fmt(f)
    }
}

impl Debug for dyn WidgetActionTrait {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.debug_fmt(f)
    }
}

impl dyn WidgetActionTrait {
    pub fn is<T: WidgetActionTrait + 'static>(&self) -> bool {
        let t = std::any::TypeId::of::<T>();
        let concrete = self.ref_cast_type_id();
        t == concrete
    }
    pub fn downcast_ref<T: WidgetActionTrait + 'static>(&self) -> Option<&T> {
        if self.is::<T>() {
            Some(unsafe { &*(self as *const dyn WidgetActionTrait as *const T) })
        } else {
            None
        }
    }
    pub fn downcast_mut<T: WidgetActionTrait + 'static>(&mut self) -> Option<&mut T> {
        if self.is::<T>() {
            Some(unsafe { &mut *(self as *const dyn WidgetActionTrait as *mut T) })
        } else {
            None
        }
    }
}

impl Clone for Box<dyn WidgetActionTrait> {
    fn clone(&self) -> Box<dyn WidgetActionTrait> {
        self.as_ref().box_clone()
    }
}

#[derive(Default)]
pub struct WidgetActionData {
    data: Option<Arc<dyn ActionTrait>>,
}

impl WidgetActionData {
    pub fn set(&mut self, data: impl ActionTrait) {
        self.data = Some(Arc::new(data));
    }

    pub fn set_box(&mut self, data: Arc<dyn ActionTrait>) {
        self.data = Some(data);
    }

    pub fn clone_data(&self) -> Option<Arc<dyn ActionTrait>> {
        self.data.clone()
    }
}

/// An action emitted by another widget via the `widget_action()` method.
#[derive(Clone, Debug)]
pub struct WidgetAction {
    /// Extra data that can be stored on a widget at draw time,
    /// and then cheaply cloned to be emitted as part of an action.
    ///
    /// To attach data to a widget action, use the `widget_action_with_data()` method.
    pub data: Option<Arc<dyn ActionTrait>>,
    /// The emitted action object itself, which acts as a dyn Any-like.
    pub action: Box<dyn WidgetActionTrait>,
    /// The UID of the widget that emitted this action.
    pub widget_uid: WidgetUid,
    /// Used by list-like widgets (e.g., PortalList) to mark a group-uid around item-actions.
    pub group: Option<WidgetActionGroup>,
}

#[derive(Clone, Debug)]
pub struct WidgetActionGroup {
    pub group_uid: WidgetUid,
    pub item_uid: WidgetUid,
}

pub trait WidgetActionCxExt {
    fn widget_action(&mut self, uid: WidgetUid, t: impl WidgetActionTrait);
    fn widget_action_with_data(
        &mut self,
        action_data: &WidgetActionData,
        widget_uid: WidgetUid,
        t: impl WidgetActionTrait,
    );
    fn group_widget_actions<F, R>(&mut self, group_id: WidgetUid, item_id: WidgetUid, f: F) -> R
    where
        F: FnOnce(&mut Cx) -> R;
}

pub trait WidgetActionsApi {
    fn find_widget_action_cast<T: WidgetActionTrait>(&self, widget_uid: WidgetUid) -> T
    where
        T: Default + Clone;
    fn find_widget_action(&self, widget_uid: WidgetUid) -> Option<&WidgetAction>;
    /// ## Filter all actions by widget uid
    /// this function use to filter all actions from `Event::Actions(actions)`,
    /// if multi actions in same widget may happened in the same time, this function will help you get all
    /// and back an Iter
    /// ### Attention
    /// **If you want to focus on target actions and need to cast directly use `filter_widget_action_cast`**
    /// ### Examples
    /// #### find and directly do target action without param
    /// you can `filter_widget_actions` and then do find to get target action you want,
    /// then do map to do want you what
    /// ```ignore
    /// let actions = cx.capture_actions(|cx| self.super_widget.handle_event(cx, event, scope));
    ///
    /// self.gbutton(ids!(auto_connect)).borrow().map(|x| {
    ///     let mut actions = actions.filter_widget_actions(x.widget_uid());
    ///     actions.find(|action| {
    ///         if let GButtonEvent::Clicked(_) = action.cast(){
    ///             true
    ///         }else{
    ///             false
    ///         }
    ///     }).map(|action|{
    ///         dbg!(action);
    ///     });
    /// });
    /// ```
    /// #### find and cast
    /// ```ignore
    /// let actions = cx.capture_actions(|cx| self.super_widget.handle_event(cx, event, scope));
    ///
    /// self.gbutton(ids!(auto_connect)).borrow().map(|x| {
    /// let actions = actions.filter_widget_actions(x.widget_uid());
    ///     actions.for_each(|action| {
    ///         if let GButtonEvent::Clicked(param) = action.cast(){
    ///             dbg!(param);
    ///         }
    ///     })
    /// });
    /// ```
    fn filter_widget_actions(&self, widget_uid: WidgetUid) -> impl Iterator<Item = &WidgetAction>;
    /// ## Filter widget actions by widget id and cast
    /// this function can help you cast the widget actions to the widget you want, the diff is:
    /// - try cast all widget actions (This method is not recommended when a large number of actions occur simultaneously)
    /// - back `Iterator<Item = T>` not `Iterator<Item = &T>`
    /// ### Example
    /// ```ignore
    /// self.gbutton(ids!(auto_connect)).borrow().map(|x| {
    /// let actions = actions.filter_widget_actions_cast::<GButtonEvent>(x.widget_uid());
    ///     actions.for_each(|action| {
    ///         if let GButtonEvent::Clicked(param) = action{
    ///             dbg!(param);
    ///         }
    ///     })
    /// });
    /// ```
    fn filter_widget_actions_cast<T: WidgetActionTrait>(
        &self,
        widget_uid: WidgetUid,
    ) -> impl Iterator<Item = T>
    where
        T: Default + Clone;

    fn filter_actions_data<T: ActionTrait>(&self) -> impl Iterator<Item = &T>
    where
        T: Clone;

    fn filter_widget_actions_set(&self, set: &WidgetSet) -> impl Iterator<Item = &WidgetAction>;
}

pub trait WidgetActionOptionApi {
    fn widget_uid_eq(&self, widget_uid: WidgetUid) -> Option<&WidgetAction>;
    fn cast<T: WidgetActionTrait>(&self) -> T
    where
        T: Default + Clone;
    fn cast_ref<T: WidgetActionTrait + ActionDefaultRef>(&self) -> &T;
}

impl WidgetActionOptionApi for Option<&WidgetAction> {
    fn widget_uid_eq(&self, widget_uid: WidgetUid) -> Option<&WidgetAction> {
        if let Some(item) = self {
            if item.widget_uid == widget_uid {
                return Some(item);
            }
        }
        None
    }

    fn cast<T: WidgetActionTrait>(&self) -> T
    where
        T: Default + Clone,
    {
        if let Some(item) = self {
            if let Some(item) = item.action.downcast_ref::<T>() {
                return item.clone();
            }
        }
        T::default()
    }

    fn cast_ref<T: WidgetActionTrait + ActionDefaultRef>(&self) -> &T {
        if let Some(item) = self {
            if let Some(item) = item.action.downcast_ref::<T>() {
                return item;
            }
        }
        T::default_ref()
    }
}

pub trait WidgetActionCast {
    fn as_widget_action(&self) -> Option<&WidgetAction>;
}

impl WidgetActionCast for Action {
    fn as_widget_action(&self) -> Option<&WidgetAction> {
        self.downcast_ref::<WidgetAction>()
    }
}

impl WidgetActionsApi for Actions {
    fn find_widget_action(&self, widget_uid: WidgetUid) -> Option<&WidgetAction> {
        for action in self {
            if let Some(action) = action.downcast_ref::<WidgetAction>() {
                if action.widget_uid == widget_uid {
                    return Some(action);
                }
            }
        }
        None
    }

    fn find_widget_action_cast<T: WidgetActionTrait + 'static + Send>(
        &self,
        widget_uid: WidgetUid,
    ) -> T
    where
        T: Default + Clone,
    {
        if let Some(item) = self.find_widget_action(widget_uid) {
            if let Some(item) = item.action.downcast_ref::<T>() {
                return item.clone();
            }
        }
        T::default()
    }

    fn filter_widget_actions(&self, widget_uid: WidgetUid) -> impl Iterator<Item = &WidgetAction> {
        self.iter().filter_map(move |action| {
            action
                .downcast_ref::<WidgetAction>()
                .and_then(|action| (action.widget_uid == widget_uid).then_some(action))
        })
    }

    fn filter_widget_actions_cast<T: WidgetActionTrait>(
        &self,
        widget_uid: WidgetUid,
    ) -> impl Iterator<Item = T>
    where
        T: Default + Clone,
    {
        self.filter_widget_actions(widget_uid).map(|action| {
            if let Some(a) = action.action.downcast_ref::<T>() {
                a.clone()
            } else {
                T::default()
            }
        })
    }

    fn filter_actions_data<T: ActionTrait>(&self) -> impl Iterator<Item = &T> {
        self.iter().filter_map(move |action| {
            action.downcast_ref::<WidgetAction>().and_then(|action| {
                if let Some(a) = &action.data {
                    if let Some(a) = a.downcast_ref::<T>() {
                        Some(a)
                    } else {
                        None
                    }
                } else {
                    None
                }
            })
        })
    }

    fn filter_widget_actions_set(&self, set: &WidgetSet) -> impl Iterator<Item = &WidgetAction> {
        self.iter().filter_map(move |action| {
            action.downcast_ref::<WidgetAction>().and_then(|action| {
                (set.iter().any(|w| action.widget_uid == w.widget_uid())).then_some(action)
            })
        })
    }
}

impl WidgetActionCxExt for Cx {
    fn widget_action(&mut self, widget_uid: WidgetUid, t: impl WidgetActionTrait) {
        self.action(WidgetAction {
            widget_uid,
            data: None,
            action: Box::new(t),
            group: None,
        })
    }

    fn widget_action_with_data(
        &mut self,
        action_data: &WidgetActionData,
        widget_uid: WidgetUid,
        t: impl WidgetActionTrait,
    ) {
        self.action(WidgetAction {
            widget_uid,
            data: action_data.clone_data(),
            action: Box::new(t),
            group: None,
        })
    }

    fn group_widget_actions<F, R>(&mut self, group_uid: WidgetUid, item_uid: WidgetUid, f: F) -> R
    where
        F: FnOnce(&mut Cx) -> R,
    {
        self.mutate_actions(
            |cx| f(cx),
            |actions| {
                for action in actions {
                    if let Some(action) = action.downcast_mut::<WidgetAction>() {
                        if action.group.is_none() {
                            action.group = Some(WidgetActionGroup {
                                group_uid,
                                item_uid,
                            })
                        }
                    }
                }
            },
        )
    }
}

impl WidgetAction {
    pub fn cast<T: WidgetActionTrait + 'static + Send>(&self) -> T
    where
        T: Default + Clone,
    {
        if let Some(item) = self.action.downcast_ref::<T>() {
            return item.clone();
        }
        T::default()
    }

    pub fn cast_ref<T: WidgetActionTrait + 'static + Send + ActionDefaultRef>(&self) -> &T {
        if let Some(item) = self.action.downcast_ref::<T>() {
            return item;
        }
        T::default_ref()
    }

    pub fn downcast_ref<T: WidgetActionTrait + Send + ActionDefaultRef>(&self) -> Option<&T> {
        self.action.downcast_ref::<T>()
    }
}

pub struct DrawStateWrap<T: Clone> {
    state: Option<T>,
    redraw_id: u64,
}

impl<T: Clone> Default for DrawStateWrap<T> {
    fn default() -> Self {
        Self {
            state: None,
            redraw_id: 0,
        }
    }
}

#[cfg_attr(relax, relax(hot))]
impl<T: Clone> DrawStateWrap<T> {
    pub fn begin(&mut self, cx: &mut CxDraw, init: T) -> bool {
        if self.redraw_id != cx.redraw_id() {
            self.redraw_id = cx.redraw_id();
            self.state = Some(init);
            true
        } else {
            false
        }
    }

    pub fn begin_with<F, S>(&mut self, cx: &mut CxDraw, v: &S, init: F) -> bool
    where
        F: FnOnce(&mut CxDraw, &S) -> T,
    {
        if self.redraw_id != cx.redraw_id() {
            self.redraw_id = cx.redraw_id();
            self.state = Some(init(cx, v));
            true
        } else {
            false
        }
    }

    pub fn begin_state(&mut self, cx: &mut Cx) -> Option<&mut Option<T>> {
        if self.redraw_id != cx.redraw_id() {
            self.redraw_id = cx.redraw_id();
            Some(&mut self.state)
        } else {
            None
        }
    }

    pub fn get(&self) -> Option<T> {
        self.state.clone()
    }

    pub fn as_ref(&self) -> Option<&T> {
        self.state.as_ref()
    }

    pub fn as_mut(&mut self) -> Option<&mut T> {
        self.state.as_mut()
    }

    pub fn set(&mut self, value: T) {
        self.state = Some(value);
    }

    pub fn end(&mut self) {
        self.state = None;
    }
}

pub trait WidgetRegister {
    fn register_widget(vm: &mut ScriptVm) -> ScriptValue;
}

/// What [`register_widget!`] expands to: registers `T`'s factory under its name.
#[doc(hidden)]
pub fn register_widget_type<T: Widget + ScriptNew>(cx: &mut Cx, type_name: &str) {
    fn new_widget<T: Widget + ScriptNew>(vm: &mut ScriptVm) -> Box<dyn Widget> {
        Box::new(T::script_new(vm))
    }
    register_widget_factory(cx, T::script_type_id_static(), type_name, new_widget::<T>);
}

#[inline(never)]
fn register_widget_factory(cx: &mut Cx, type_id: ScriptTypeId, type_name: &str, factory: WidgetFactory) {
    crate::widget_async::ensure_widget_async_hooks_registered(cx);
    let name = LiveId::from_str_with_lut(type_name).unwrap();
    cx.components
        .get_or_create::<WidgetRegistry>()
        .map
        .insert(type_id, (ComponentInfo { name }, factory));
}

#[doc(hidden)]
#[inline(never)]
pub fn finish_widget_register(
    vm: &mut ScriptVm,
    proto: fn(&mut ScriptVm) -> ScriptValue,
) -> ScriptValue {
    let value = proto(vm);
    ScriptValue::script_proto(vm);
    vm.heap_mut().define_type_property(
        value.into(),
        id!(a11y),
        ScriptValue::script_type_id_static(),
    );
    vm.heap_mut().freeze_component(value.into());
    value
}

#[macro_export]
macro_rules! register_widget {
    ($cx:expr, $ty:ty) => {
        $crate::widget::register_widget_type::<$ty>($cx, stringify!($ty))
    };
    (@finish $vm:expr, $proto:expr) => {
        $crate::widget::finish_widget_register($vm, $proto)
    };
}

/// Applies the `field` draw of a widget's `value` to `twin` with its `clock` fn swapped for its
/// `clock_fn`, so a second shader of that draw keeps every override the field gets.
pub(crate) fn apply_draw_twin<T: ScriptApply + ScriptNew>(
    vm: &mut ScriptVm,
    apply: &Apply,
    scope: &mut Scope,
    value: ScriptValue,
    field: LiveId,
    clock_fn: LiveId,
    twin: &mut T,
) {
    let draw = match vm.heap_mut().value_for_apply(value, field.into(), apply) {
        Some(draw) => draw.as_object(),
        // Like the derive, a field the widget never sets comes from its type's default.
        None if apply.is_new() || apply.is_reload() => {
            vm.heap().type_default_for_id(<T as ScriptNew>::script_type_id_static())
        }
        None => None,
    };
    let Some(draw) = draw else {
        return;
    };
    let object = vm.heap_mut().new_with_proto(draw.into());
    // An eval only fills a draw's own entries, so the twin needs the eval's own values too.
    if apply.is_eval() {
        vm.heap_mut().merge_object(object, draw, NoTrap);
    }
    let clock = vm.heap().value(draw, clock_fn.into(), NoTrap);
    if clock.as_object().is_some_and(|f| vm.heap().is_fn(f)) {
        vm.heap_mut().set_value(object, id!(clock).into(), clock, NoTrap);
    }
    twin.script_apply(vm, apply, scope, object.into());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fold_header::FoldHeader;

    #[derive(Script, ScriptHook, crate::Widget)]
    struct OuterFold {
        #[deref]
        fold: FoldHeader,
        #[redraw]
        #[rust]
        redraw_area: Area,
        #[visible]
        #[live(true)]
        shown: bool,
    }

    impl Widget for OuterFold {
        fn draw_walk(&mut self, cx: &mut Cx2d, scope: &mut Scope, walk: Walk) -> DrawStep {
            self.fold.draw_walk(cx, scope, walk)
        }
    }

    #[test]
    fn deref_keeps_its_area_and_cancel_uses_outer_visibility() {
        crate::test_cx::on_test_cx(|| {
            let mut cx = crate::checkout_test_cx();
            let root = cx.with_vm(|vm| WidgetRef::new_with_inner(Box::new(OuterFold::script_new(vm))));
            let pass = DrawPass::new(&mut cx);
            let mut list = DrawList2d::new(&mut cx);
            draw_nested_views(&mut cx, &root, &pass, &mut list);

            let mut outer = root.borrow_mut::<OuterFold>().unwrap();
            let fold_area = outer.fold.area();
            assert_ne!(fold_area, Area::Empty, "drawing the fold gives it an area");
            assert_ne!(fold_area, outer.redraw_area, "the redraw field has a distinct area");
            assert_eq!(outer.area(), fold_area, "the deref field supplies the widget area");

            outer.set_visible(&mut cx, false);
            assert!(!outer.visible() && outer.fold.visible(), "only the outer widget is hidden");
            assert!(!outer.cancel_children_impl(&mut |_, _| panic!("hidden fold visited a child")));

            outer.set_visible(&mut cx, true);
            let mut children = Vec::new();
            assert!(outer.cancel_children_impl(&mut |id, _| children.push(id)));
            assert_eq!(children.first(), Some(&id!(header)), "cancel uses FoldHeader's active children");
        });
    }

    fn nested_views(cx: &mut Cx, depth: usize) -> WidgetRef {
        let source = format!("use mod.widgets.*\nView{{branch := {}{} sibling := View{{width: 8 height: 8}}}}",
            "View{".repeat(depth), "}".repeat(depth));
        cx.with_vm(|vm| {
            vm.capture_errors();
            let module = ScriptMod::new("", "nested-views", "nested-views", 0, 0, "", &[]);
            let value = vm.eval_with_append_source(module, &source, ScriptObject::ZERO);
            let errors = vm.take_errors();
            assert!(errors.is_empty() && value.is_object(), "nested views should evaluate: {errors:?}");
            WidgetRef::script_from_value(vm, value)
        })
    }

    fn draw_nested_views(cx: &mut Cx, root: &WidgetRef, pass: &DrawPass, list: &mut DrawList2d) {
        let size = dvec2(100., 100.);
        pass.set_size(cx, size);
        let event = DrawEvent::default();
        let mut draw = crate::makepad_draw::cx_draw::CxDraw::new(cx, &event);
        let mut cx = Cx2d::new(&mut draw);
        cx.begin_pass(pass, None);
        list.begin_always(&mut cx);
        cx.begin_root_turtle(size, Layout::flow_down());
        root.draw_walk_all(&mut cx, &mut Scope::empty(), Walk::fixed(size.x, size.y));
        cx.end_pass_sized_turtle();
        list.end(&mut cx);
        cx.end_pass(pass);
    }

    fn first_child_chain(root: &WidgetRef) -> Vec<WidgetRef> {
        let mut chain = Vec::new();
        let mut node = root.child(id!(branch));
        while !node.is_empty() {
            let next = node.child(LiveId(0));
            chain.push(node);
            node = next;
        }
        chain
    }

    #[test]
    fn a_tree_nested_past_the_stack_is_refused() {
        std::thread::Builder::new().stack_size(2 * 1024 * 1024).spawn(|| {
            let mut cx = crate::checkout_test_cx();
            let pass = DrawPass::new(&mut cx);
            let mut list = DrawList2d::new(&mut cx);
            with_widget_stack_budget(48 * 1024, || {
                let root = nested_views(&mut cx, 200);
                let sibling = root.child(id!(sibling));
                let scan = ScanEvent::default();
                root.handle_event(&mut cx, &Event::Scan(scan.clone()), &mut Scope::empty());
                draw_nested_views(&mut cx, &root, &pass, &mut list);
                let depth = first_child_chain(&root).len();
                assert!((1..200).contains(&depth), "expected a nonempty prefix, built {depth} of 200 levels");
                assert!(!sibling.is_empty() && !scan.first_visit(sibling.widget_uid().0), "the sibling received the event");
                assert!(sibling.area().is_valid(&cx), "the sibling drew");
                assert_eq!(WIDGET_STACK_REFUSALS.with_borrow(|ops| ops.get("script_apply").copied()), Some(1),
                    "the end of the branch refused its apply");
                let last = first_child_chain(&root).last().unwrap().downgrade();
                drop(root);
                assert!(last.upgrade().is_none(), "dropping the root released the last view of the built prefix");
            });
            let root = nested_views(&mut cx, 64);
            let chain = first_child_chain(&root);
            assert_eq!(chain.len(), 64, "the normal apply built every view");
            let sibling = root.child(id!(sibling));
            WIDGET_STACK_REFUSALS.with_borrow_mut(BTreeMap::clear);
            with_widget_stack_budget(12 * 1024, || {
                root.handle_event(&mut cx, &Event::Signal, &mut Scope::empty());
                draw_nested_views(&mut cx, &root, &pass, &mut list);
                WIDGET_STACK_REFUSALS.with_borrow(|ops| {
                    assert_eq!(ops.get("handle_event"), Some(&1), "event descent refused once on the existing branch");
                    assert_eq!(ops.get("draw_walk"), Some(&1), "draw descent refused once on the existing branch");
                });
                assert!(!chain.last().unwrap().area().is_valid(&cx), "the refused leaf did not draw");
                assert!(sibling.area().is_valid(&cx), "drawing continued with the sibling");
            });
            WIDGET_STACK_REFUSALS.with_borrow_mut(BTreeMap::clear);
            let scan = ScanEvent::default();
            root.handle_event(&mut cx, &Event::Scan(scan.clone()), &mut Scope::empty());
            draw_nested_views(&mut cx, &root, &pass, &mut list);
            for view in &chain {
                assert!(!scan.first_visit(view.widget_uid().0), "every admitted view received the event");
                assert!(view.area().is_valid(&cx), "every admitted view drew");
            }
            assert!(WIDGET_STACK_REFUSALS.with_borrow(BTreeMap::is_empty), "the normal budget admitted the whole traversal");
        }).unwrap().join().unwrap();
    }

    #[test]
    fn action_data_reuses_equal_values_and_replaces_changed_values_or_types() {
        struct DataWidget(WidgetActionData);

        impl ScriptApply for DataWidget {}
        impl Widget for DataWidget {}
        impl WidgetNode for DataWidget {
            fn widget_uid(&self) -> WidgetUid { WidgetUid(1) }
            fn walk(&mut self, _cx: &mut Cx) -> Walk { Walk::default() }
            fn area(&self) -> Area { Area::Empty }
            fn redraw(&mut self, _cx: &mut Cx) {}

            fn set_action_data(&mut self, data: Arc<dyn ActionTrait>) { self.0.set_box(data); }
            fn action_data(&self) -> Option<Arc<dyn ActionTrait>> { self.0.clone_data() }
        }

        let widget = WidgetRef::new_with_inner(Box::new(DataWidget(WidgetActionData::default())));
        widget.set_action_data(1u32);
        let first = widget.action_data().expect("setting an empty widget stores action data");
        assert_eq!(first.downcast_ref::<u32>(), Some(&1), "the first set stores the supplied value");

        widget.set_action_data(1u32);
        assert!(Arc::ptr_eq(&first, &widget.action_data().unwrap()), "equal data keeps the original Arc");

        widget.set_action_data(2u32);
        assert_eq!(widget.action_data().unwrap().downcast_ref::<u32>(), Some(&2),
            "a different value of the same type replaces the old value");

        widget.set_action_data(2i32);
        assert_eq!(widget.action_data().unwrap().downcast_ref::<i32>(), Some(&2),
            "a different type replaces the old payload even for the same number");
    }

    #[test]
    fn source_less_widgets_keep_generic_semantic_overrides() {
        crate::test_cx::on_test_cx(|| {
            let mut cx = crate::test_cx::checkout_test_cx(crate::script_mod);
            let icon = cx.with_vm(|vm| {
                let value = crate::script_eval!(vm, { use mod.widgets.* AppIcon{a11y: {role: "button" label: "Go" hidden: true live: @Assertive}} });
                WidgetRef::script_from_value(vm, value)
            });
            let inner = icon.0.borrow();
            let inner = inner.as_ref().unwrap();
            assert_eq!(inner.widget.script_source(), ScriptObject::ZERO);
            assert!(inner.a11y_source.is_some());
            let mut node = a11y_tree::Node::default();
            inner.widget.semantics(&cx, &mut node);
            crate::semantics::apply_overrides(&*inner.widget, inner.a11y_source.as_ref(), &cx, &mut node);
            assert_eq!(node.role, a11y_tree::Role::Button);
            assert_eq!(node.name, "Go");
            assert_eq!(node.live, a11y_tree::Live::Assertive);
            assert!(node.states.contains(a11y_tree::States::HIDDEN));
        });
    }

    struct InnerWidget {
        uid: WidgetUid,
        value: i32,
    }

    impl ScriptApply for InnerWidget {}

    impl WidgetNode for InnerWidget {
        fn widget_uid(&self) -> WidgetUid {
            self.uid
        }

        fn walk(&mut self, _cx: &mut Cx) -> Walk {
            Walk::default()
        }

        fn area(&self) -> Area {
            Area::Empty
        }

        fn redraw(&mut self, _cx: &mut Cx) {}
    }

    impl Widget for InnerWidget {}

    struct OuterWidget {
        uid: WidgetUid,
        inner: InnerWidget,
    }

    impl ScriptApply for OuterWidget {}

    impl WidgetNode for OuterWidget {
        fn widget_uid(&self) -> WidgetUid {
            self.uid
        }

        fn cast_inner_any(&self, type_id: TypeId) -> Option<&dyn Any> {
            if type_id == TypeId::of::<InnerWidget>() {
                Some(&self.inner)
            } else {
                None
            }
        }

        fn cast_inner_any_mut(&mut self, type_id: TypeId) -> Option<&mut dyn Any> {
            if type_id == TypeId::of::<InnerWidget>() {
                Some(&mut self.inner)
            } else {
                None
            }
        }

        fn walk(&mut self, _cx: &mut Cx) -> Walk {
            Walk::default()
        }

        fn area(&self) -> Area {
            Area::Empty
        }

        fn redraw(&mut self, _cx: &mut Cx) {}
    }

    impl Widget for OuterWidget {}

    #[test]
    fn widget_ref_cast_inner_projects_without_changing_borrow() {
        let widget = WidgetRef::new_with_inner(Box::new(OuterWidget {
            uid: WidgetUid(1),
            inner: InnerWidget {
                uid: WidgetUid(2),
                value: 7,
            },
        }));

        assert!(widget.borrow::<OuterWidget>().is_some());
        assert!(widget.borrow::<InnerWidget>().is_none());
        assert_eq!(widget.cast_inner::<InnerWidget>().unwrap().value, 7);

        widget.cast_inner_mut::<InnerWidget>().unwrap().value = 11;

        assert_eq!(widget.cast_inner::<InnerWidget>().unwrap().value, 11);
    }
}

fn semantic_action(widget: &mut dyn Widget, cx: &mut Cx, event: &Event, scope: &mut Scope) {
    if let Event::A11yAction(req) = event {
        if cx.a11y.action_owner(req.node).uid() == widget.widget_uid().0 {
            let area = widget.area();
            if area.is_valid(cx) {
                cx.a11y.refresh_node_area(req.node, area);
            }
            let result = widget.handle_action(cx, req, scope);
            cx.a11y.record_action(req.req, result);
        }
    }
}

/// What a semantic lookup asks a widget ([`Widget::semantics_lookup`]).
pub enum SemanticLookup<'a> {
    /// A query naming items (`Query::is_lookup`); narrow candidates, then check `Query::matches`.
    Terms(&'a a11y_tree::query::Query),
    /// One part this widget answered before, resolved from its node id to its stable key.
    Key(u64),
}

enum SemanticDraw { Walk(Walk), WalkAll(Walk), Draw, All }

fn semantic_draw(widget: &mut (dyn Widget + 'static), source: Option<&ScriptObjectRef>, cx: &mut Cx2d, scope: &mut Scope, draw: SemanticDraw) -> DrawStep {
    let list = cx.draw_list_stack.last().copied();
    let token = cx.a11y.begin_node(widget.widget_uid().0, list);
    // End at every return, including a DrawStep. Resumption reopens the same uid;
    // the builder merges its children within this frame, so it never closes a token twice.
    // A leaf yield also retains the attachment context for rows the caller fills between entries.
    let step = match draw {
        SemanticDraw::Walk(walk) => widget.draw_walk(cx, scope, walk),
        SemanticDraw::WalkAll(walk) => { widget.draw_walk_all(cx, scope, walk); DrawStep::done() }
        SemanticDraw::Draw => widget.draw(cx, scope),
        SemanticDraw::All => { widget.draw_all(cx, scope); DrawStep::done() }
    };
    if step.as_ref().err().is_some_and(|target| target.is_empty()) {
        cx.a11y.suspend_node(token);
    }
    if cx.a11y.window_root(token) == 0 {
        // Containers outside all windows have no semantic node; avoid transient class/path strings.
        cx.a11y.end_node(token, Default::default(), Area::Empty);
        return step;
    }
    let mut node = cx.a11y.take_node(token);
    let needs_metadata = node.id.is_none();
    node.states.remove(a11y_tree::States::HIDDEN);
    widget.semantics(cx, &mut node);
    crate::semantics::text_origin(widget, cx, token, &node);
    if needs_metadata {
        {
            let registry = cx.components.get::<WidgetRegistry>();
            if let Some((info, _)) = registry.map.get(&widget.script_type_id()) {
                node.class = crate::widget_tree::live_id_token(info.name);
            }
        }
    }
    // A widget made inside its parent's draw is not in the widget tree's graph yet: its path
    // is named once a frame has drawn (CxA11y::path_unknown), or by itself on a later draw.
    if needs_metadata || cx.a11y.path_pending(token) {
        let path = cx.widget_tree().semantic_path(widget.widget_uid(), WidgetUid(cx.a11y.window_root(token)));
        match path {
            Ok(path) => node.path = path,
            Err(part) => {
                node.path = part;
                cx.a11y.path_unknown(token);
            }
        }
    }
    if let Some(rect) = makepad_platform::a11y::snapshot_rect(&widget.area(), cx) {
        node.bounds = makepad_platform::a11y::semantic_rect(rect);
    }
    crate::semantics::apply_overrides(widget, source, cx, &mut node);
    if !widget.visible() { node.states.insert(a11y_tree::States::HIDDEN); }
    let target = crate::semantics::label_target(widget, source, cx);
    cx.a11y.set_label_for(token, target);
    let mut parts = Vec::new();
    widget.semantics_parts(cx, &mut parts);
    for (key, parent, part) in parts {
        cx.a11y.set_part(token, key, parent, part, widget.semantics_part_area(key), || WidgetUid::new().0);
    }
    let mut looked = Vec::new();
    for (query, key) in cx.a11y.lookups_for(token) {
        let lookup = match key { Some(key) => SemanticLookup::Key(key), None => SemanticLookup::Terms(query) };
        widget.semantics_lookup(cx, &lookup, &mut looked);
    }
    if !looked.is_empty() {
        // Lookups of one frame (the app's own and a host's) can answer the same part: the first wins.
        let mut keys = std::collections::HashSet::new();
        looked.retain(|(key, _, _)| keys.insert(*key));
        for (key, parent, part) in looked {
            cx.a11y.set_lookup_part(token, key, parent, part, widget.semantics_part_area(key), || WidgetUid::new().0);
        }
    }
    cx.a11y.end_node(token, node, widget.area());
    step
}
