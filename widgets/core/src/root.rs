use crate::makepad_platform::studio::{AppToStudio, TweakHitsResponse};
use crate::{
    makepad_derive_widget::*, makepad_draw::*, makepad_script::ScriptFnRef, widget::*,
    widget_async::CxWidgetToScriptCallExt, widget_tree::{next_frame_branch, CxWidgetExt, NextFrameBranch},
};

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*

    mod.widgets.RootBase = #(Root::register_widget(vm))

    mod.widgets.Root = set_type_default() do mod.widgets.RootBase{
    }
}

#[derive(Script, WidgetRef, WidgetRegister)]
pub struct Root {
    #[uid]
    uid: WidgetUid,
    #[source]
    source: ScriptObjectRef,
    #[rust]
    area: Area,
    #[rust]
    components: ComponentMap<LiveId, WidgetRef>,
    #[live]
    on_startup: ScriptFnRef,
    #[rust]
    started: bool,
    #[rust]
    draw_state: DrawStateWrap<DrawState>,
}

#[derive(Clone)]
enum DrawState {
    Component(usize),
}

impl ScriptHook for Root {
    fn on_after_apply(
        &mut self,
        vm: &mut ScriptVm,
        apply: &Apply,
        scope: &mut Scope,
        value: ScriptValue,
    ) {
        // Handle children from the object's vec
        if let Some(obj) = value.as_object() {
            vm.vec_with(obj, |vm, vec| {
                for kv in vec {
                    let id = kv.key.as_id().unwrap_or(LiveId(0));
                    // Get or create widget
                    if let Some(widget) = self.components.get_mut(&id) {
                        widget.script_apply(vm, apply, scope, kv.value);
                    } else {
                        let widget = WidgetRef::script_from_value_scoped(vm, scope, kv.value);
                        self.components.insert(id, widget);
                    }
                }
            });
        }
        vm.cx_mut().widget_tree_mark_dirty(self.uid);
    }
}

impl WidgetNode for Root {
    fn widget_uid(&self) -> WidgetUid {
        self.uid
    }
    fn redraw(&mut self, cx: &mut Cx) {
        for component in self.components.values_mut() {
            component.redraw(cx);
        }
    }

    fn area(&self) -> Area {
        self.area
    }

    fn children(&self, visit: &mut dyn FnMut(LiveId, WidgetRef)) {
        for (id, component) in self.components.iter() {
            visit(*id, component.clone());
        }
    }

    fn walk(&mut self, _cx: &mut Cx) -> Walk {
        Walk::default()
    }
}

impl Root {
    pub fn remove_component(&mut self, cx: &mut Cx, id: LiveId) -> Option<WidgetRef> {
        let removed = self.components.remove(&id);
        if removed.is_some() {
            cx.widget_tree_mark_dirty(self.uid);
        }
        removed
    }
}

impl Widget for Root {
    fn semantics(&self, cx: &Cx, node: &mut a11y_tree::Node) {
        let _ = cx;
        node.role = a11y_tree::Role::Generic;
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        // Script tweens (`mod.tween`) step here, before any child: the VM is
        // free and no widget but this one is borrowed. Pushes and callbacks
        // of the frame run now; other events cost one match.
        crate::tween_script::handle_event(cx, event, self.uid);
        if let Event::Startup = event {
            if !self.started {
                self.started = true;
                let uid = self.uid;
                cx.widget_to_script_call(
                    uid,
                    NIL,
                    self.source.clone(),
                    self.on_startup.clone(),
                    &[],
                );
            }
        }
        if let Event::Draw(e) = event {
            crate::tween_script::draw_check(cx, self.uid);
            let mut cx_draw = CxDraw::new(cx, e);
            let cx = &mut Cx2d::new(&mut cx_draw);
            self.draw_all(cx, scope);
            return;
        }

        // A frame for some widgets alone goes down their branches only, one for the app alone
        // walks no widget (`Cx::new_next_frame_for`).
        let branch = next_frame_branch(cx, event, self.uid);
        if branch == NextFrameBranch::Skip {
            return;
        }
        for (_id, component) in self.components.iter_mut() {
            if branch.reaches(cx, component) {
                component.handle_event(cx, event, scope);
            }
        }

        if let Event::TweakRay(e) = event {
            let hit_uids = e.hit_widget_uids.borrow().clone();
            let mut resolved_rect = None;
            let mut resolved_uid = None;
            for uid in hit_uids.iter().copied().rev() {
                let widget = cx.widget_tree().widget(WidgetUid(uid));
                if widget.is_empty() {
                    continue;
                }
                let area = widget.area();
                if area.is_valid(cx) {
                    let rect = area.rect(cx);
                    if rect.contains(e.abs) {
                        resolved_rect = Some(rect);
                        resolved_uid = Some(uid);
                        break;
                    }
                }
            }
            let dpi_factor = e.dpi_factor.max(1.0);
            let hit_rect = resolved_rect.or(e.hit_rect.get());
            let (left, top, width, height) = if let Some(rect) = hit_rect {
                (
                    rect.pos.x * dpi_factor,
                    rect.pos.y * dpi_factor,
                    rect.size.x * dpi_factor,
                    rect.size.y * dpi_factor,
                )
            } else {
                (0.0, 0.0, 0.0, 0.0)
            };
            Cx::send_studio_message(AppToStudio::TweakHits(TweakHitsResponse {
                window_id: e.window_id.id(),
                dpi_factor,
                ray_x: e.abs.x * dpi_factor,
                ray_y: e.abs.y * dpi_factor,
                left,
                top,
                width,
                height,
                widget_uids: resolved_uid.into_iter().collect(),
            }));
        }
    }

    fn draw_walk(&mut self, cx: &mut Cx2d, scope: &mut Scope, _walk: Walk) -> DrawStep {
        self.draw_state.begin(cx, DrawState::Component(0));

        while let Some(DrawState::Component(step)) = self.draw_state.get() {
            if let Some((id, component)) = self.components.iter_mut().nth(step) {
                let _id = *id;
                let walk = component.walk(cx);
                component.draw_walk(cx, scope, walk)?;
                self.draw_state.set(DrawState::Component(step + 1));
            } else {
                self.draw_state.end();
            }
        }
        DrawStep::done()
    }
}
