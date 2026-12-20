//! Headset-side presentation of a declarative overlay. Apply snapshots at wire rate,
//! step interaction at tracking rate, then render the quads inside the eye pass and
//! draw the 3D markers after the scene has written depth.

use crate::card::{POKE_M, PUSH_M};
use crate::panel::QuadFeedback;
use crate::{haptic, input, Card, CellKind, Haptics, XrPanel, XrShapes, XrTips};
use makepad_desk_link::xr::{
    LocalAnchor, LocalCellKind, LocalOverlayFrame, LocalQuadPanel, LocalTipsState, LocalUiEvent,
};
use makepad_widgets::makepad_platform::event::xr::XrHand;
use makepad_widgets::*;

pub(crate) fn rgba(c: Vec4f) -> [f32; 4] { [c.x, c.y, c.z, c.w] }
pub(crate) fn color([r, g, b, a]: [f32; 4]) -> Vec4f { vec4(r, g, b, a) }

pub(crate) fn quat([x, y, z, w]: [f32; 4]) -> Option<Quat> {
    let mut q = Quat { x, y, z, w };
    let len = q.length();
    (len.is_finite() && len > 0.0).then(|| q.normalized())
}

pub fn wire_pose(pose: Pose) -> [f32; 7] {
    let Vec3f { x, y, z } = pose.position;
    let q = pose.orientation;
    [x, y, z, q.x, q.y, q.z, q.w]
}

fn pose([x, y, z, i, j, k, w]: [f32; 7]) -> Option<Pose> {
    let p = Pose::new(quat([i, j, k, w])?, vec3f(x, y, z));
    p.is_finite().then_some(p)
}

/// Hand anchors follow the tracked palm. Controller anchors follow the grip.
pub fn anchor_pose(anchor: LocalAnchor, state: &XrState) -> Option<Pose> {
    match anchor {
        LocalAnchor::Room => Some(Pose::default()),
        LocalAnchor::Head => Some(state.head_pose),
        LocalAnchor::HandLeft => state.left_hand.tracking_pose(),
        LocalAnchor::HandRight => state.right_hand.tracking_pose(),
        LocalAnchor::ControllerLeft => state.left_controller.active().then_some(state.left_controller.grip_pose),
        LocalAnchor::ControllerRight => state.right_controller.active().then_some(state.right_controller.grip_pose),
    }.filter(Pose::is_finite)
}

fn place(p: &LocalQuadPanel, state: &XrState) -> Option<Card> {
    let size = vec2f(p.size_m[0], p.size_m[1]);
    let local = pose(p.pose)?;
    let wrist = p.flags & LocalQuadPanel::WRIST_FACING != 0;
    let base = match p.anchor {
        LocalAnchor::HandLeft if wrist => state.left_hand.joint_pose_checked(XrHand::WRIST)?,
        LocalAnchor::HandRight if wrist => state.right_hand.joint_pose_checked(XrHand::WRIST)?,
        _ => anchor_pose(p.anchor, state)?,
    };
    let room = Pose::multiply(&base, &local);
    let center = room.position;
    if wrist {
        return Some(Card::at_wrist(center, state.head_pose, size));
    }
    if p.flags & LocalQuadPanel::BILLBOARD != 0 {
        return Some(Card::facing(center, state.head_pose.position, size));
    }
    let rotate = |v| room.orientation.rotate_vec3(&v);
    Some(Card {
        center, size, right: rotate(vec3f(1., 0., 0.)),
        up: rotate(vec3f(0., 1., 0.)), normal: rotate(vec3f(0., 0., 1.)),
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Target {
    panel: u32,
    action: u32,
}

impl Target {
    fn event(self, hand: usize, kind: u8, value: f32) -> LocalUiEvent {
        LocalUiEvent { panel_id: self.panel, action_id: self.action, kind, value, hand: hand as u8 }
    }
}

#[derive(Clone, Copy)]
enum Pointer {
    Ray,
    Tip,
    Push,
}

struct Hit {
    target: Target,
    pointer: Pointer,
    distance: f32,
}

struct Capture {
    target: Target,
    pointer: Pointer,
    kind: LocalCellKind,
    value: Option<f32>,
}

#[derive(Default)]
struct Hand {
    trigger: input::Trigger,
    hover: Option<Target>,
    capture: Option<Capture>,
}

struct Panel {
    model: LocalQuadPanel,
    ui: XrPanel,
    card: Option<Card>,
    front: [Option<(Vec2f, f32)>; 2],
}

impl Panel {
    fn valid(p: &LocalQuadPanel) -> bool {
        p.opacity.is_finite() && p.opacity > 0.0 && !p.pixel_size.contains(&0)
            && p.size_m.into_iter().all(|v| v.is_finite() && v > 0.0)
            && p.pad.is_finite() && p.list_gap.is_finite() && p.font_size.is_finite()
            && p.rows.iter().all(|row| row.height.is_finite() && row.cells.iter().all(|c| {
                c.width.is_finite() && match c.kind {
                    LocalCellKind::Slider { value, min, max, step } =>
                        value.is_finite() && (max - min).is_finite() && max > min && step.is_finite() && step >= 0.0,
                    _ => true,
                }
            }))
    }

    fn update(&mut self, model: LocalQuadPanel) {
        let prev = &self.model;
        // Anchor motion never invalidates the retained card picture.
        if prev.panel_id != model.panel_id || prev.pixel_size != model.pixel_size ||
            prev.pad != model.pad || prev.list_gap != model.list_gap || prev.font_size != model.font_size ||
            prev.title != model.title || prev.rows != model.rows {
            self.ui.apply_local(&model);
        }
        if prev.panel_id != model.panel_id || prev.anchor != model.anchor || prev.flags != model.flags {
            self.front = [None; 2];
        }
        self.model = model;
    }

    fn kind(&self, action: u32) -> Option<LocalCellKind> {
        self.model.rows.iter().flat_map(|r| &r.cells)
            .find(|c| c.action_id == action && matches!(c.kind,
                LocalCellKind::Button | LocalCellKind::Toggle(_) | LocalCellKind::Slider { .. } | LocalCellKind::Blank
            )).map(|c| c.kind)
    }

    fn interactive(&self, hand: usize) -> bool {
        if self.card.is_none() || self.model.flags & LocalQuadPanel::INTERACTIVE == 0 { return false; }
        // The wrist that carries the menu cannot point at its own controls.
        self.model.flags & LocalQuadPanel::WRIST_FACING == 0 || !matches!((hand, self.model.anchor),
            (0, LocalAnchor::HandLeft | LocalAnchor::ControllerLeft) |
            (1, LocalAnchor::HandRight | LocalAnchor::ControllerRight))
    }

    fn hit(&mut self, hand: usize, tip: Option<Vec3f>, ray: Option<(Vec3f, Vec3f)>) -> Option<Hit> {
        if !self.interactive(hand) {
            self.front[hand] = None;
            return None;
        }
        let card = self.card?;
        let panel = self.model.panel_id;
        let hit = |uv: Vec2f, pointer, distance| {
            if !(0.0..=1.0).contains(&uv.x) || !(0.0..=1.0).contains(&uv.y) { return None; }
            self.ui.cell_at(uv).map(|action| Hit { target: Target { panel, action }, pointer, distance })
        };
        if let Some(tip) = tip {
            let (uv, d) = card.touch(tip);
            if d > 0.0 {
                self.front[hand] = Some((uv, d));
            } else if d <= -PUSH_M {
                if let Some((from, h)) = self.front[hand].take() {
                    let through = from + (uv - from) * (h / (h - d));
                    if let Some(push) = hit(through, Pointer::Push, -POKE_M) { return Some(push); }
                }
            }
            if d.abs() <= POKE_M {
                if let Some(touch) = hit(uv, Pointer::Tip, d.abs()) { return Some(touch); }
            }
        } else {
            self.front[hand] = None;
        }
        let (origin, dir) = ray?;
        if dir.dot(card.normal) >= 0.0 { return None; }
        let (uv, distance) = card.hit(origin, dir)?;
        hit(uv, Pointer::Ray, distance + POKE_M)
    }
}

fn slider_value(t: f32, min: f32, max: f32, step: f32) -> f32 {
    let v = t * (max - min);
    if step > 0.0 && t < 1.0 {
        (min + (v / step).round() * step).clamp(min, max)
    } else {
        min + v
    }
}

impl Capture {
    /// Keep a slider captured outside the card. Hiding or changing its control
    /// releases the original action instead of transferring the drag.
    fn advance(&mut self, hand: usize, down: bool, tip: Option<Vec3f>, ray: Option<(Vec3f, Vec3f)>,
               panels: &mut [Panel], events: &mut Vec<LocalUiEvent>, ticks: &mut Haptics) -> bool {
        let target = self.target;
        let Some(panel) = panels.iter_mut().find(|p| p.model.panel_id == target.panel && p.interactive(hand)) else { return false };
        let (Some(card), Some(kind)) = (panel.card, panel.kind(target.action)) else { return false };
        if std::mem::discriminant(&self.kind) != std::mem::discriminant(&kind) { return false; }
        let held = match self.pointer {
            Pointer::Push => tip.is_some_and(|p| card.touch(p).1 <= 0.0),
            _ => down,
        };
        let LocalCellKind::Slider { min, max, step, .. } = kind else { return held };
        let uv = match self.pointer {
            Pointer::Ray => ray.and_then(|(o, d)| card.project_ray(o, d)).map(|(uv, _)| uv),
            _ => tip.map(|p| card.project(p)),
        };
        if let Some(t) = uv.and_then(|uv| panel.ui.slider_at(target.action, uv)).filter(|t| t.is_finite()) {
            let value = slider_value(t, min, max, step);
            if self.value != Some(value) {
                if self.value.is_some() && step > 0.0 { ticks.add(hand, haptic::SNAP); }
                events.push(target.event(hand, LocalUiEvent::SLIDER, value));
                self.value = Some(value);
            }
            panel.ui.preview(target.action, CellKind::Slider((value - min) / (max - min)));
        }
        held
    }
}

impl Hand {
    fn step(&mut self, hand: usize, state: &XrState, tip: Option<Vec3f>, panels: &mut [Panel],
            events: &mut Vec<LocalUiEvent>, ticks: &mut Haptics) {
        let c = state.controllers()[hand];
        let h = state.hands()[hand];
        let ray = input::aim(c, h).map(|aim| input::ray(&aim));
        let pressed = self.trigger.pressed(c, h);
        let hit = panels.iter_mut().filter_map(|p| p.hit(hand, tip, ray))
            .min_by(|a, b| a.distance.total_cmp(&b.distance));
        let hover = self.capture.as_ref().map(|c| c.target).or_else(|| hit.as_ref().map(|p| p.target));
        if self.hover != hover {
            if let Some(old) = self.hover {
                events.push(old.event(hand, LocalUiEvent::HOVER, 0.0));
            }
            if let Some(target) = hover {
                events.push(target.event(hand, LocalUiEvent::HOVER, 1.0));
                ticks.add(hand, haptic::HOVER);
            }
            self.hover = hover;
        }
        if self.capture.is_none() {
            let Some(hit) = hit.filter(|hit| pressed || matches!(hit.pointer, Pointer::Push)) else { return };
            let target = hit.target;
            let Some(panel) = panels.iter_mut().find(|p| p.model.panel_id == target.panel) else { return };
            let Some(kind) = panel.kind(target.action) else { return };
            events.push(target.event(hand, LocalUiEvent::PRESS, 1.0));
            ticks.add(hand, haptic::PRESS);
            let mut capture = Capture { target, pointer: hit.pointer, kind, value: None };
            if let LocalCellKind::Toggle(on) = kind {
                let value = if on { 0.0 } else { 1.0 };
                panel.ui.preview(target.action, CellKind::Toggle(!on));
                events.push(target.event(hand, LocalUiEvent::TOGGLE, value));
                capture.value = Some(value);
            }
            self.capture = Some(capture);
        }
        let Some(mut capture) = self.capture.take() else { return };
        let down = self.trigger.down() && (c.active() || h.in_view());
        if capture.advance(hand, down, tip, ray, panels, events, ticks) {
            self.capture = Some(capture);
        } else {
            events.push(capture.target.event(hand, LocalUiEvent::RELEASE, capture.value.unwrap_or(0.0)));
        }
    }
}

/// One renderer per connection. It owns quad slots in wire order and keeps each
/// pass texture until its dimensions change. Register `makepad_xr_ui::script_mod`
/// before construction. Call [Self::reset] when the stream is disabled or closes.
pub struct RemoteRenderer {
    shapes: XrShapes,
    tips: XrTips,
    markers: LocalTipsState,
    hands: [Hand; 2],
    panels: Vec<Panel>,
}

impl RemoteRenderer {
    pub fn new(cx: &mut Cx) -> Self {
        cx.with_vm(|vm| Self {
            shapes: XrShapes::script_new_with_default(vm),
            tips: XrTips::script_new_with_default(vm),
            markers: LocalTipsState::default(),
            hands: Default::default(),
            panels: Vec::new(),
        })
    }

    pub fn reset(&mut self, cx: &mut Cx) {
        for slot in 0..self.panels.len() { cx.xr_hide_quad(slot); }
        self.panels.clear();
        self.shapes.clear();
        self.markers = LocalTipsState::default();
        self.hands = Default::default();
    }

    /// Apply each wire update in order. An empty list clears its previous
    /// content unless the corresponding KEEP bit is set.
    pub fn set_overlay(&mut self, cx: &mut Cx, frame: LocalOverlayFrame) {
        if frame.omit_flags & LocalOverlayFrame::KEEP_SHAPES == 0 {
            self.shapes.apply_local(&frame.shapes);
        }
        self.markers = frame.tips;
        if self.markers.color_touch.into_iter().chain(self.markers.color_idle).all(f32::is_finite) {
            self.tips.apply_local(&self.markers);
        } else {
            self.markers.enabled = false;
        }
        if frame.omit_flags & LocalOverlayFrame::KEEP_PANELS != 0 { return; }
        let mut count = 0;
        let limit = cx.xr_quad_limit();
        let texture_limit = cx.gpu_info().max_texture_size;
        let mut pixels = cx.hardware_budgets().offscreen_surface_bytes / 4;
        for model in frame.panels {
            if model.flags & LocalQuadPanel::VISIBLE == 0 || !Panel::valid(&model) { continue; }
            let [w, h] = model.pixel_size;
            let area = (w as usize).saturating_mul(h as usize);
            if area > pixels || w.max(h) as usize > texture_limit ||
                (limit != [0, 0] && (w > limit[0] || h > limit[1])) {
                log!("XR overlay panel {} exceeds display limits", model.panel_id);
                continue;
            }
            if self.panels[..count].iter().any(|p| p.model.panel_id == model.panel_id) { continue; }
            pixels -= area;
            if count == Cx::MAX_XR_QUADS {
                log!("XR overlay exceeds available quad slots");
                break;
            }
            if count == self.panels.len() {
                let ui = cx.with_vm(|vm| XrPanel::script_new_with_default(vm));
                self.panels.push(Panel { ui, model: Default::default(), card: None, front: [None; 2] });
            }
            self.panels[count].update(model);
            count += 1;
        }
        for slot in count..self.panels.len() { cx.xr_hide_quad(slot); }
        self.panels.truncate(count);
    }

    fn live_tips(&self, state: &XrState) -> [Option<Pose>; 2] {
        let live = input::tips(state);
        std::array::from_fn(|i| self.markers.overrides[i].and_then(pose).or(live[i]))
    }

    /// Append local events to a reusable buffer. HOVER values signal enter (1)
    /// and leave (0). Captured sliders send values in the declared range.
    pub fn step(&mut self, state: &XrState, events: &mut Vec<LocalUiEvent>) -> Haptics {
        for panel in &mut self.panels {
            panel.card = place(&panel.model, state);
        }
        let tips = self.live_tips(state);
        let mut ticks = Haptics::default();
        for (i, hand) in self.hands.iter_mut().enumerate() {
            hand.step(i, state, tips[i].map(|p| p.position), &mut self.panels, events, &mut ticks);
        }
        ticks
    }

    /// Inside the XR pass, before the stereo draws. Pose changes resubmit the
    /// retained texture. Only a picture or feedback change repaints the pass.
    /// Returns the number of submitted quads.
    pub fn render(&mut self, cx: &mut Cx2d) -> usize {
        let limit = cx.cx.xr_quad_limit();
        let mut count = 0;
        for (slot, panel) in self.panels.iter_mut().enumerate() {
            let model = &panel.model;
            let Some(card) = panel.card.filter(|_| model.pixel_size[0] <= limit[0] && model.pixel_size[1] <= limit[1]) else {
                cx.cx.xr_hide_quad(slot);
                continue;
            };
            let local = |target: Target| (target.panel == model.panel_id).then_some(target.action);
            let feedback = QuadFeedback {
                hover: std::array::from_fn(|i| self.hands[i].hover.and_then(local)),
                pressed: std::array::from_fn(|i| self.hands[i].capture.as_ref().and_then(|c| local(c.target))),
                opacity: model.opacity.clamp(0.0, 1.0),
            };
            let dirty = panel.ui.render_quad(cx, feedback);
            if let Some(texture) = panel.ui.texture() {
                cx.cx.xr_set_quad(slot, texture, wire_pose(card.pose()), model.size_m, true, dirty);
                count += 1;
            }
        }
        count
    }

    /// After depth-writing scene draws, using the latest display pose.
    pub fn draw(&mut self, cx: &mut Cx3d, state: &XrState) {
        self.shapes.draw_at(cx, state.time);
        if self.markers.enabled {
            let touching = std::array::from_fn(|i| self.markers.touching[i] || self.hands[i].capture.is_some());
            let tips = self.live_tips(state);
            self.tips.draw(cx, tips, touching);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Height, Tone, Width, XrShapeStyle, XrWristMenu};
    use makepad_widgets::makepad_draw::cx_draw::CxDraw;
    use makepad_widgets::makepad_platform::event::xr::XrController;
    use makepad_widgets::test_cx;

    fn register(vm: &mut ScriptVm) {
        makepad_widgets::script_mod(vm);
        crate::script_mod(vm);
    }

    fn panel(cx: &mut Cx) -> XrPanel {
        let mut panel = cx.with_vm(|vm| XrPanel::script_new_with_default(vm));
        panel.set(1, |r| {
            r.row(Height::Fill).toggle(11, "Show", false, Width::FILL).button(12, "Reset", Width::FILL);
            r.row(Height::Fill).slider(13, 0.5, Width::FILL);
            r.row(Height::Fill).text("Readout", Tone::Meta, Width::FILL).badge("OK", Tone::Good, Width::Fixed(80.0));
        });
        panel.set_render_local_mode(true);
        panel
    }

    fn at(uv: Vec2f, z: f32, trigger: f32) -> XrState {
        let mut state = XrState::default();
        let c = &mut state.right_controller;
        c.buttons = XrController::ACTIVE;
        input::place_tip(c, vec3f(uv.x - 0.5, 0.5 - uv.y, z));
        c.trigger = trigger;
        state
    }

    #[test]
    fn exported_rows_keep_hits_and_capture_across_a_stepped_drag() {
        test_cx::on_test_cx(|| {
            let mut cx = test_cx::checkout_test_cx(register);
            let host = panel(&mut cx);
            let mut model = host.to_local_quad_panel(5, Pose::default(), vec2f(1., 1.));
            model.rows[1].cells[0].kind = LocalCellKind::Slider { value: 5., min: 2., max: 8., step: 0.5 };
            let mut renderer = RemoteRenderer::new(&mut cx);
            renderer.set_overlay(&mut cx, LocalOverlayFrame { panels: vec![model], ..Default::default() });
            renderer.set_overlay(&mut cx, LocalOverlayFrame {
                seq: 2, omit_flags: LocalOverlayFrame::KEEP_PANELS, ..Default::default()
            });
            let mut events = Vec::new();
            let slider = host.cell_uv(13).unwrap();
            let ticks = renderer.step(&at(slider, 0.4, 1.), &mut events);
            assert_eq!(ticks.0[1], Some(haptic::PRESS));
            assert_eq!(events.iter().map(|e| e.kind).collect::<Vec<_>>(),
                [LocalUiEvent::HOVER, LocalUiEvent::PRESS, LocalUiEvent::SLIDER]);
            assert_eq!(events[2], LocalUiEvent { panel_id: 5, action_id: 13, kind: LocalUiEvent::SLIDER, value: 5., hand: 1 });
            events.clear();
            renderer.step(&at(slider, 0.4, 0.5), &mut events);
            assert!(events.is_empty());
            let ticks = renderer.step(&at(vec2f(1.3, 0.1), 0.4, 0.5), &mut events);
            assert_eq!(ticks.0[1], Some(haptic::SNAP));
            renderer.step(&at(vec2f(1.3, 0.1), 0.4, 0.), &mut events);
            assert_eq!(events.len(), 2);
            assert_eq!((events[0].kind, events[0].value), (LocalUiEvent::SLIDER, 8.));
            assert_eq!((events[1].kind, events[1].value), (LocalUiEvent::RELEASE, 8.));
            renderer.reset(&mut cx);
            events.clear();
            renderer.step(&at(slider, 0.4, 1.), &mut events);
            assert!(events.is_empty());
        });
    }

    #[test]
    fn pushing_through_a_toggle_fires_once_and_repaints_only_on_change() {
        test_cx::on_test_cx(|| {
            let mut cx = test_cx::checkout_test_cx(register);
            let host = panel(&mut cx);
            let toggle = host.cell_uv(11).unwrap();
            let model = host.to_local_quad_panel(5, Pose::default(), vec2f(1., 1.));
            let mut renderer = RemoteRenderer::new(&mut cx);
            renderer.set_overlay(&mut cx, LocalOverlayFrame { panels: vec![model.clone()], ..Default::default() });
            let mut events = Vec::new();
            let mut state = XrState::default();
            state.left_hand.flags = XrHand::IN_VIEW;
            state.left_hand.tips_active = 1 << XrHand::INDEX_TIP;
            for z in [0.02, -0.02, -0.03, 0.02] {
                let tip = vec3f(toggle.x - 0.5, 0.5 - toggle.y, z);
                let joints = &mut state.left_hand.joints;
                joints[XrHand::INDEX_KNUCKLE3].position = tip;
                joints[XrHand::CENTER].position = tip + vec3f(0., 0., 0.07);
                joints[XrHand::WRIST].position = tip + vec3f(0., 0., 0.14);
                renderer.step(&state, &mut events);
            }
            assert_eq!(events.iter().filter(|e| e.kind == LocalUiEvent::PRESS).count(), 1);
            let change = events.iter().find(|e| e.kind == LocalUiEvent::TOGGLE).unwrap();
            assert_eq!((change.hand, change.action_id, change.value), (0, 11, 1.0));
            assert_eq!(events.last().unwrap().kind, LocalUiEvent::RELEASE);

            let pass = DrawPass::new(&mut cx);
            pass.set_size(&mut cx, dvec2(512., 384.));
            let event = DrawEvent::default();
            let mut draw = CxDraw::new(&mut cx, &event);
            let mut cx = Cx2d::new(&mut draw);
            cx.begin_pass(&pass, Some(1.0));
            let slot = &mut renderer.panels[0];
            let mut feedback = QuadFeedback { opacity: 1., ..Default::default() };
            assert!(slot.ui.render_quad(&mut cx, feedback));
            assert!(slot.ui.texture().is_some());
            let mut moved = model;
            moved.pose[0] += 0.15;
            slot.update(moved);
            assert!(!slot.ui.render_quad(&mut cx, feedback));
            feedback.hover[1] = Some(12);
            assert!(slot.ui.render_quad(&mut cx, feedback));
            assert!(!slot.ui.render_quad(&mut cx, feedback));
            cx.end_pass(&pass);
        });
    }

    #[test]
    fn shape_frames_and_wrist_follow_local_tracking() {
        test_cx::on_test_cx(|| {
            let mut cx = test_cx::checkout_test_cx(register);
            let mut remote = RemoteRenderer::new(&mut cx);
            let mut shapes = cx.with_vm(|vm| XrShapes::script_new_with_default(vm));
            let style = XrShapeStyle { color: vec4(0.5, 0., 0., 1.), outline: vec4(1., 1., 1., 1.), outline_px: 2. };
            let center = vec3f(0., 1., -1.);
            let axis = vec3f(0., 1., 0.);
            let side = vec3f(1., 0., 0.);
            shapes.sphere(center, 0.1, style);
            shapes.segment(center, center + axis, 0.1, style);
            shapes.ring(center, axis, 0.2, 0.02, style);
            shapes.arc(center, axis, side, 0.2, -1.5, 0.02, style);
            shapes.cone(center, center + side, 0.1, style);
            shapes.badge(center, side, axis, vec3f(0.2, 0.1, 0.01), 0.002, style);
            shapes.disc(center, axis, 0.1, 0.01, style);
            shapes.set_render_local_mode(true);
            let wire = shapes.to_local_shapes();
            remote.shapes.apply_local(&wire);
            assert_eq!(remote.shapes.bounds(), shapes.bounds());
            let copy = remote.shapes.to_local_shapes();
            assert_eq!(copy.len(), 7);
            for (i, (a, b)) in wire.iter().zip(copy).enumerate() {
                assert_eq!((a.kind, a.params, a.color, a.flags), (i as u8, b.params, b.color, b.flags));
                assert!(quat(a.orientation).unwrap().dot(quat(b.orientation).unwrap()).abs() > 0.99999);
            }
            let mut menu = cx.with_vm(|vm| XrWristMenu::script_new_with_default(vm));
            menu.open = true;
            menu.set_render_local_mode(true);
            let mut state = XrState::default();
            state.left_controller.buttons = XrController::ACTIVE;
            state.left_controller.grip_pose.position = vec3f(-0.15, -0.25, -0.5);
            menu.step(&state, &input::Buttons::default(), 0.);
            let model = menu.to_local_quad_panel(15, &state).unwrap();
            assert_eq!(place(&model, &state), menu.card());
            state.left_controller.grip_pose.position.x -= 0.1;
            assert_ne!(place(&model, &state), menu.card());
            remote.tips.set_input(&state);
            let mut tips = remote.tips.to_local_tips_state([true, false]);
            assert_eq!(tips.controllers, [true, false]);
            tips.overrides[1] = Some(wire_pose(state.left_controller.grip_pose));
            remote.set_overlay(&mut cx, LocalOverlayFrame {
                tips, omit_flags: LocalOverlayFrame::KEEP_SHAPES, ..Default::default()
            });
            assert_eq!(remote.shapes.bounds(), shapes.bounds());
            state.left_controller.aim_pose.position.y += 0.1;
            assert_eq!(remote.live_tips(&state), [Some(state.left_controller.aim_pose), Some(state.left_controller.grip_pose)]);
            state.left_controller.buttons = 0;
            assert!(place(&model, &state).is_none());
        });
    }
}
