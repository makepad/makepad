use crate::widget_tree::CxWidgetExt;
use crate::{makepad_derive_widget::*, makepad_draw::*, scan::ScanSpawned, scroll_bars::ScrollBars, widget::*};
use std::collections::HashMap;

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*

    mod.widgets.FlatListBase = #(FlatList::register_widget(vm))

    mod.widgets.FlatList = set_type_default() do mod.widgets.FlatListBase {
        width: Fill
        height: Fill
        capture_overload: true
        scroll_bars: mod.widgets.ScrollBars {show_scroll_x: false, show_scroll_y: true}
        flow: Down
    }
}

#[derive(Clone, Default)]
pub enum FlatListAction {
    Scroll,
    #[default]
    None,
}

/// A single entry managed by a list widget (e.g., [`FlatList`] or
/// [`crate::portal_list::PortalList`]): the widget instance and the `LiveId`
/// of the template it was created from.
#[derive(Default)]
pub struct WidgetItem {
    pub widget: WidgetRef,
    pub template: LiveId,
}

#[derive(Script, WidgetRegister, WidgetRef, WidgetSet)]
pub struct FlatList {
    #[uid]
    uid: WidgetUid,
    #[source]
    source: ScriptObjectRef,
    #[walk]
    walk: Walk,
    #[layout]
    layout: Layout,
    #[live(true)]
    visible: bool,

    #[live(0.2)]
    flick_scroll_minimum: f64,
    #[live(80.0)]
    flick_scroll_maximum: f64,
    #[live(0.005)]
    flick_scroll_scaling: f64,
    #[live(0.98)]
    flick_scroll_decay: f64,
    #[live(0.2)]
    swipe_drag_duration: f64,
    #[live(100.0)]
    max_pull_down: f64,
    #[live(true)]
    align_top_when_empty: bool,
    #[live(false)]
    grab_key_focus: bool,
    #[live(true)]
    drag_scrolling: bool,

    #[rust(Vec2Index::X)]
    vec_index: Vec2Index,
    #[live]
    scroll_bars: ScrollBars,
    #[live]
    capture_overload: bool,
    /// The items a collect run spawns (`scan: [@Tile]` names templates; an object is one
    /// itself); without it, every template. The scan hook reads it from the source object
    /// (`crate::scan::scan_list`).
    #[live]
    scan: ScriptValue,
    /// A collect run's variants of this list, drawn with it until the run ends (see
    /// `crate::scan`).
    #[rust]
    scan_spawned: ScanSpawned,
    #[rust]
    draw_state: DrawStateWrap<()>,

    // Templates stored as rooted ScriptObjectRef - populated in on_after_apply
    #[rust]
    templates: HashMap<LiveId, ScriptObjectRef>,
    #[rust]
    pub items: ComponentMap<LiveId, WidgetItem>,
}

impl ScriptHook for FlatList {
    fn on_before_apply(
        &mut self,
        _vm: &mut ScriptVm,
        apply: &Apply,
        _scope: &mut Scope,
        _value: ScriptValue,
    ) {
        if apply.is_reload() {
            self.templates.clear();
        }
    }

    fn on_after_apply(
        &mut self,
        vm: &mut ScriptVm,
        apply: &Apply,
        scope: &mut Scope,
        value: ScriptValue,
    ) {
        // Collect templates from the object's vec - only vec key IDs (name) end up in the vec
        // Only collect during template applies (not eval) to avoid storing temporary objects
        if !apply.is_eval() {
            if let Some(obj) = value.as_object() {
                vm.vec_with(obj, |vm, vec| {
                    for kv in vec {
                        // Templates use vec key ids (name) - they end up in the vec
                        if let Some(id) = kv.key.as_id() {
                            if let Some(template_obj) = kv.value.as_object() {
                                // Root the template object so it survives GC
                                self.templates
                                    .insert(id, vm.new_object_ref(template_obj));
                            }
                        }
                    }
                });
            }
        }

        // Update existing items if templates changed
        if apply.is_reload() {
            for (_, item) in self.items.iter_mut() {
                if let Some(template_ref) = self.templates.get(&item.template) {
                    let template_value: ScriptValue = template_ref.as_object().into();
                    item.widget.script_apply(vm, apply, scope, template_value);
                }
            }
        }

        // Set vec_index based on flow
        if let Flow::Down = self.layout.flow {
            self.vec_index = Vec2Index::Y;
        } else {
            self.vec_index = Vec2Index::X;
        }
    }
}

impl FlatList {
    fn begin(&mut self, cx: &mut Cx2d, walk: Walk) {
        self.scroll_bars.begin(cx, walk, self.layout);
    }

    fn end(&mut self, cx: &mut Cx2d) {
        self.scroll_bars.end(cx);
    }

    pub fn space_left(&self, cx: &mut Cx2d) -> f64 {
        let view_total = cx.turtle().used();
        let rect_now = cx.turtle().rect();
        rect_now.size.y - view_total.y
    }

    pub fn item(&mut self, cx: &mut Cx, id: LiveId, template: LiveId) -> Option<WidgetRef> {
        use std::collections::hash_map::Entry;

        if let Some(template_ref) = self.templates.get(&template) {
            let template_value: ScriptValue = template_ref.as_object().into();
            match self.items.entry(id) {
                Entry::Occupied(occ) => Some(occ.get().widget.clone()),
                Entry::Vacant(vac) => {
                    let widget_ref =
                        cx.with_vm(|vm| WidgetRef::script_from_value(vm, template_value));
                    // A tree node under the list, so the design tweaker can
                    // pick the item and style its template.
                    cx.widget_tree_insert_child(self.uid, id, widget_ref.clone());
                    vac.insert(WidgetItem {
                        template,
                        widget: widget_ref.clone(),
                    });
                    Some(widget_ref)
                }
            }
        } else {
            warning!("Template not found: {template}. Did you add it to the FlatList instance?");
            None
        }
    }
}

impl WidgetNode for FlatList {
    fn widget_uid(&self) -> WidgetUid {
        self.uid
    }

    fn walk(&mut self, _cx: &mut Cx) -> Walk {
        self.walk
    }

    fn area(&self) -> Area {
        self.scroll_bars.area()
    }

    fn redraw(&mut self, cx: &mut Cx) {
        self.scroll_bars.redraw(cx);
    }

    fn visible(&self) -> bool {
        self.visible
    }

    fn set_visible(&mut self, cx: &mut Cx, visible: bool) {
        if self.visible != visible {
            self.visible = visible;
            self.redraw(cx);
        }
    }

    fn children(&self, visit: &mut dyn FnMut(LiveId, WidgetRef)) {
        for (&id, item) in self.items.iter() {
            visit(id, item.widget.clone());
        }
    }
}

impl Widget for FlatList {
    fn handle_action(
        &mut self,
        cx: &mut Cx,
        request: &a11y_tree::ActionRequest,
        _scope: &mut Scope,
    ) -> a11y_tree::ActionResult {
        if request.action != a11y_tree::Actions::SCROLL_INTO_VIEW {
            return a11y_tree::ActionResult::Unhandled;
        }
        let a11y_tree::ActionArg::Number(index) = request.arg else {
            return a11y_tree::ActionResult::Unsupported;
        };
        if !index.is_finite() || index < 0.0 || index.fract() != 0.0 {
            return a11y_tree::ActionResult::Unsupported;
        }
        let mut rects: Vec<_> = self
            .items
            .values()
            .filter(|item| item.widget.area().is_valid(cx))
            .map(|item| item.widget.area().rect(cx))
            .collect();
        rects.sort_by(|a, b| {
            a.pos
                .y
                .total_cmp(&b.pos.y)
                .then(a.pos.x.total_cmp(&b.pos.x))
        });
        let Some(rect) = rects.get(index as usize) else {
            return a11y_tree::ActionResult::Unsupported;
        };
        self.scroll_bars.scroll_into_view_abs(cx, *rect);
        self.redraw(cx);
        a11y_tree::ActionResult::Handled
    }

    fn semantics_parts(&self, cx: &Cx, out: &mut Vec<(u64, Option<u64>, a11y_tree::Node)>) {
        let mut items: Vec<_> = self
            .items
            .iter()
            .filter(|(_, i)| i.widget.area().is_valid(cx))
            .collect();
        items.sort_by(|a, b| {
            let a = a.1.widget.area().rect(cx).pos;
            let b = b.1.widget.area().rect(cx).pos;
            a.y.total_cmp(&b.y).then(a.x.total_cmp(&b.x))
        });
        for (index, (key, item)) in items.into_iter().enumerate() {
            out.push((
                key.0,
                None,
                a11y_tree::Node {
                    id: a11y_tree::NodeId::widget(item.widget.widget_uid().0),
                    role: a11y_tree::Role::ListItem,
                    pos_in_set: index as u32 + 1,
                    set_size: self.items.len() as u32,
                    ..Default::default()
                },
            ));
        }
    }

    fn semantics(&self, cx: &Cx, node: &mut a11y_tree::Node) {
        let _ = cx;
        node.role = a11y_tree::Role::List;
        makepad_platform::a11y::set_string(&mut node.name, &self.text());
        node.set_size = self.items.len() as u32;
        node.actions = a11y_tree::Actions::SCROLL_INTO_VIEW;
    }

    fn clips_content(&self) -> bool {
        true
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        let uid = self.widget_uid();
        // Scrolls reach the items first, so a scrollable inside an item takes them.
        let is_scroll = matches!(event, Event::Scroll(_));
        if !is_scroll {
            self.scroll_bars.handle_event(cx, event, scope);
        }

        let container_axes = self.scroll_bars.scroll_container_axes(cx, event);
        cx.begin_scroll_container(container_axes);
        for (_item_id, item) in self.items.iter_mut() {
            let item_uid = item.widget.widget_uid();
            cx.group_widget_actions(uid, item_uid, |cx| {
                item.widget.handle_event(cx, event, scope)
            });
        }
        cx.end_scroll_container(container_axes);
        if is_scroll {
            self.scroll_bars.handle_event(cx, event, scope);
        }
    }

    /// Spawns the items it can show: its `scan:` list, else every template.
    fn scan(&mut self, cx: &mut Cx, scan: &ScanEvent, scope: &mut Scope) {
        let mut templates: Vec<(LiveId, ScriptObject)> = self.templates.iter().map(|(id, t)| (*id, t.as_object())).collect();
        templates.sort_by_key(|(id, _)| id.0);
        let source = self.source.as_object();
        self.scan_spawned.spawn(cx, scan, scope, source, &templates);
    }

    fn draw_walk(&mut self, cx: &mut Cx2d, scope: &mut Scope, walk: Walk) -> DrawStep {
        if self.draw_state.begin(cx, ()) {
            self.begin(cx, walk);
            return DrawStep::make_step();
        }
        self.scan_spawned.draw(cx, scope);
        self.end(cx);
        self.draw_state.end();
        DrawStep::done()
    }
}

impl FlatListRef {
    pub fn item(&self, cx: &mut Cx, entry_id: LiveId, template: LiveId) -> Option<WidgetRef> {
        if let Some(mut inner) = self.borrow_mut() {
            inner.item(cx, entry_id, template)
        } else {
            None
        }
    }

    pub fn items_with_actions(&self, actions: &Actions) -> Vec<(LiveId, WidgetRef)> {
        let mut set = Vec::new();
        self.items_with_actions_vec(actions, &mut set);
        set
    }

    fn items_with_actions_vec(&self, actions: &Actions, set: &mut Vec<(LiveId, WidgetRef)>) {
        let uid = self.widget_uid();
        for action in actions {
            if let Some(action) = action.downcast_ref::<WidgetAction>() {
                if let Some(group) = &action.group {
                    if group.group_uid == uid {
                        if let Some(inner) = self.borrow() {
                            for (item_id, item) in inner.items.iter() {
                                if group.item_uid == item.widget.widget_uid() {
                                    set.push((*item_id, item.widget.clone()))
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

impl FlatListSet {
    pub fn items_with_actions(&self, actions: &Actions) -> Vec<(LiveId, WidgetRef)> {
        let mut set = Vec::new();
        for list in self.iter() {
            list.items_with_actions_vec(actions, &mut set)
        }
        set
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `scan:` is a list's own property: a list that names its collect-run items loads without a
    /// script error.
    #[test]
    fn a_list_naming_its_scan_items_loads_without_a_script_error() {
        crate::on_test_cx(|| {
        let mut cx = crate::checkout_test_cx();
        cx.with_vm(|vm| {
            // Registering the library is every other widget's business too.
            let _ = vm.take_errors();
            vm.capture_errors();
            let _ = crate::script_eval!(vm, {
                use mod.prelude.widgets.*
                use mod.widgets.*
                View{
                    list := FlatList{
                        scan: [@Tile]
                        Tile := Label{text: "tile"}
                    }
                }
            });
            let errors = vm.take_errors();
            assert!(errors.is_empty(), "{errors:#?}");
        });
        });
    }
}
