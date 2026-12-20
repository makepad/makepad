//! Web Animations JS bindings: `Document.prototype.timeline`, `Document/Element.prototype.getAnimations()`,
//! `Element.prototype.animate()`, `Animation`, `CSSAnimation`, `CSSTransition`, `KeyframeEffect`,
//! `DocumentTimeline`, and `AnimationPlaybackEvent`.
use crate::anim_extra::{parse_composite_str, CompositeOp};
use crate::anim_runtime::{AnimKind, AnimationEngine, JsAnimation, JsKeyframe, Keyframes, ReplacementEffect, SpecFields};
use crate::events_js::{dispatch, event_handlers, LiveEvent};
use crate::fetch_js::Capability;
use crate::js_host::{accessor, arg, field, method, prop, node_receiver, node_parts, host_parts, with_host, AnimOwner, HostClass, WebHost};
use crate::session::{Events, PageSession};
use crate::tree_build::Styles;
use crate::web_anim_engine::{default_web_spec, keyframe_css_prop, parse_keyframes, parse_timing, AnimTarget};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{GcTracer, JsContext, JsValue, ObjId, RealmId};
use makepad_web_css::{eval_timing, AnimationDirection, AnimationFillMode, AnimationIterationCount, AnimationSpec, FastSet, TimingFunction, ViewportCtx};
use makepad_web_dom::NodeId;
use std::collections::{HashMap, HashSet};

pub(crate) struct EffectRecord {
    pub anim_id: Option<u64>,
    pub target: Option<NodeId>,
    pub pseudo_element: Option<String>,
    pub composite: String,
    pub iteration_composite: CompositeOp,
    pub keyframes: Vec<JsKeyframe>,
    pub raw_keyframes: Vec<(Option<f32>, Vec<(String, String)>)>,
    pub spec: AnimationSpec,
}

#[derive(Default)]
pub(crate) struct WebAnimState {
    pub anim_to_target: HashMap<u64, (u64, ObjId)>,
    pub target_to_anim: HashMap<u64, u64>,
    pub ready_promises: HashMap<u64, Capability>,
    pub finished_caps: HashMap<u64, Capability>,
    /// Animations a style change canceled whose promises are rejected, before their `cancel` event.
    rejected: HashSet<u64>,
    pub anim_to_effect: HashMap<u64, ObjId>,
    pub effects: HashMap<u64, EffectRecord>,
    /// Animations whose `timeline` script set to `null`.
    pub detached: HashSet<u64>,
    pub timeline_objs: HashMap<RealmId, ObjId>,
    /// `Animation.id` as script set it, held for animations no engine runs yet too.
    pub ids: HashMap<u64, String>,
}

impl WebAnimState {
    pub fn trace(&self, tr: &mut GcTracer<'_>) {
        for &tl in self.timeline_objs.values() { tr.mark_obj(tl); }
        for &(_, obj) in self.anim_to_target.values() { tr.mark_obj(obj); }
        for cap in self.ready_promises.values() { cap.trace(tr); }
        for cap in self.finished_caps.values() { cap.trace(tr); }
        for &obj in self.anim_to_effect.values() { tr.mark_obj(obj); }
    }

    pub fn effect_target(&self, id: u64) -> Option<NodeId> {
        self.effects.get(&id).and_then(|e| e.target)
    }

    pub fn finalize_target(&mut self, target_id: u64) {
        if let Some(anim_id) = self.target_to_anim.remove(&target_id) {
            self.anim_to_target.remove(&anim_id);
            self.ids.remove(&anim_id);
            self.ready_promises.remove(&anim_id);
            self.finished_caps.remove(&anim_id);
            self.anim_to_effect.remove(&anim_id);
            self.detached.remove(&anim_id);
            self.rejected.remove(&anim_id);
        }
    }

    pub fn finalize_effect(&mut self, id: u64) {
        if let Some(rec) = self.effects.remove(&id) {
            if let Some(aid) = rec.anim_id {
                self.anim_to_effect.remove(&aid);
            }
        }
    }

    pub fn prune_nodes(&mut self, freed: &FastSet<NodeId>) {
        for rec in self.effects.values_mut() {
            if rec.target.is_some_and(|n| freed.contains(&n)) {
                rec.target = None;
            }
        }
    }
}

pub(crate) fn install(vm: &mut Vm, h: &WebHost) {
    let doc = h.bootstrap_root_proto("Document");
    accessor(vm, doc, "timeline", Some(doc_timeline), None);
    method(vm, doc, "getAnimations", 0, doc_get_animations);

    let el = h.bootstrap_root_proto("Element");
    method(vm, el, "getAnimations", 0, elem_get_animations);
    method(vm, el, "animate", 1, elem_animate);

    let tl = h.bootstrap_root_proto("DocumentTimeline");
    accessor(vm, tl, "currentTime", Some(|cx, _, _| with_host(cx, |_, h| Ok(JsValue::number(h.clock.anim_now())))), None);

    let anim = h.bootstrap_root_proto("Animation");
    accessor(vm, anim, "id", Some(anim_get_id), Some(anim_set_id));
    accessor(vm, anim, "effect", Some(anim_get_effect), Some(anim_set_effect));
    accessor(vm, anim, "timeline", Some(anim_get_timeline), Some(anim_set_timeline));
    accessor(vm, anim, "startTime", Some(anim_get_start_time), Some(anim_set_start_time));
    accessor(vm, anim, "currentTime", Some(anim_get_current_time), Some(anim_set_current_time));
    accessor(vm, anim, "playbackRate", Some(anim_get_playback_rate), Some(anim_set_playback_rate));
    accessor(vm, anim, "playState", Some(anim_get_play_state), None);
    accessor(vm, anim, "replaceState", Some(|cx, _, _| Ok(cx.vm.new_string("active"))), None);
    accessor(vm, anim, "pending", Some(anim_get_pending), None);
    accessor(vm, anim, "ready", Some(anim_get_ready), None);
    accessor(vm, anim, "finished", Some(anim_get_finished), None);
    method(vm, anim, "play", 0, |cx, t, _| anim_control(cx, t, "play"));
    method(vm, anim, "pause", 0, |cx, t, _| anim_control(cx, t, "pause"));
    method(vm, anim, "cancel", 0, |cx, t, _| anim_control(cx, t, "cancel"));
    method(vm, anim, "finish", 0, |cx, t, _| anim_control(cx, t, "finish"));
    method(vm, anim, "reverse", 0, |cx, t, _| anim_control(cx, t, "reverse"));
    method(vm, anim, "updatePlaybackRate", 1, anim_set_playback_rate);
    method(vm, anim, "persist", 0, |_, _, _| Ok(JsValue::UNDEFINED));
    method(vm, anim, "commitStyles", 0, anim_commit_styles);
    event_handlers!(vm, anim; "finish", "cancel", "remove");

    let css_anim = h.bootstrap_root_proto("CSSAnimation");
    accessor(vm, css_anim, "animationName", Some(css_anim_name), None);

    let css_tr = h.bootstrap_root_proto("CSSTransition");
    accessor(vm, css_tr, "transitionProperty", Some(css_tr_prop), None);

    let eff = h.bootstrap_root_proto("KeyframeEffect");
    accessor(vm, eff, "target", Some(eff_get_target), Some(eff_set_target));
    accessor(vm, eff, "pseudoElement", Some(eff_get_pseudo), Some(eff_set_pseudo));
    accessor(vm, eff, "composite", Some(eff_get_composite), Some(eff_set_composite));
    method(vm, eff, "getTiming", 0, eff_get_timing);
    method(vm, eff, "getComputedTiming", 0, eff_get_computed_timing);
    method(vm, eff, "getKeyframes", 0, eff_get_keyframes);
    method(vm, eff, "setKeyframes", 1, eff_set_keyframes);
    method(vm, eff, "updateTiming", 0, eff_update_timing);
}

// ----- Wrapping & lookup helpers -----

fn mark_anim_owner_dirty(h: &mut WebHost, owner: AnimOwner, restyle: bool) {
    match owner {
        AnimOwner::Root if restyle || !h.has_rendered_once => {
            h.dirty.style |= restyle;
            h.dirty.layout = true;
            return;
        }
        AnimOwner::Root => {}
        AnimOwner::Frame(iframe) => {
            let Some(frame) = h.frames.by_iframe.get_mut(&iframe) else { return };
            if restyle || !frame.render.has_rendered_once {
                frame.render.dirty_style |= restyle;
                frame.render.dirty_layout = true;
                return;
            }
            frame.render.view.paint_cache.invalidate_paint();
        }
        AnimOwner::ViewTransition(scope) => { h.vt_with(scope, |view, _, _| view.restyle()); return; }
        AnimOwner::Detached => return,
    }
    // A timing edit invalidates compositor tracks even if the next
    // sample has identical pixels. Sampling determines whether any
    // box changed geometry, in the main document and in each frame.
    h.paint_cache.invalidate_paint();
    h.dirty.paint = true;
}

fn add_js_animation_for_owner(h: &mut WebHost, owner: AnimOwner, js_anim: JsAnimation, push_ready: bool) {
    let id = js_anim.id;
    match owner {
        AnimOwner::Frame(iframe) => {
            h.ensure_frame_styled(iframe);
            let size = h.frame_viewport_size(iframe);
            let vp = ViewportCtx { width: size.width, height: size.height, dpi: h.dpi, dark_mode: h.prefers_dark_in(Some(iframe)) };
            let max_animations = h.config.max_animations;
            let dom = &h.page.dom;
            if let Some(frame) = h.frames.by_iframe.get_mut(&iframe) {
                let r = &mut frame.render;
                r.animations.add_js_animation(js_anim, dom, &r.base_styles, &r.styles, &r.style_engine, vp, max_animations);
                crate::anim_patch::seed_base_styles_in(dom, &r.animations, &mut r.base_styles, &r.styles, id);
                if push_ready { r.animations.pending_ready.push(id); }
                r.animations.force_resample();
                if !r.has_rendered_once {
                    r.dirty_layout = true;
                }
            }
        }
        AnimOwner::ViewTransition(scope) => h.vt_animate(scope, js_anim, push_ready),
        AnimOwner::Root | AnimOwner::Detached => {
            // Resolve keyframes against current base styles. The new effect
            // invalidates the animation sample, which checks geometry itself.
            if h.has_rendered_once { h.update_animated_styles(); }
            let vp = h.media_ctx();
            h.animations.add_js_animation(js_anim, &h.page.dom, &h.base_styles, &h.styles, &h.engine, vp, h.config.max_animations);
            crate::anim_patch::seed_base_styles(h, id);
            if push_ready { h.animations.pending_ready.push(id); }
            if !h.has_rendered_once || push_ready {
                mark_anim_owner_dirty(h, AnimOwner::Root, !h.has_rendered_once);
            }
        }
    }
}

pub(crate) fn wrap_animation(vm: &mut Vm, h: &mut WebHost, anim_id: u64, kind: AnimKind) -> JsValue {
    let owner = h.anim_owner(anim_id);
    if let Some(e) = h.anim_engine_mut(owner) { e.observed.insert(anim_id); }
    if let Some(&(_, obj)) = h.web_anim.anim_to_target.get(&anim_id) {
        return JsValue::from_obj(obj);
    }
    let proto_name = match kind {
        AnimKind::CssAnimation => "CSSAnimation",
        AnimKind::CssTransition => "CSSTransition",
        AnimKind::WebAnimation => "Animation",
    };
    let target_id = h.fresh_id();
    h.host_event_targets.insert(target_id, Vec::new());
    let val = h.alloc_with_proto(vm, HostClass::EventTargetObj, h.proto(vm, proto_name), target_id, Vec::new());
    let obj = val.as_obj().unwrap();
    h.web_anim.anim_to_target.insert(anim_id, (target_id, obj));
    h.web_anim.target_to_anim.insert(target_id, anim_id);
    val
}

fn anim_id_of(vm: &mut Vm, h: &WebHost, t: JsValue) -> JsResult<u64> {
    let tid = h.try_id(vm, t, HostClass::EventTargetObj)
        .ok_or_else(|| vm.type_error("Incompatible Animation receiver"))?;
    h.web_anim.target_to_anim.get(&tid).copied()
        .ok_or_else(|| vm.type_error("Incompatible Animation receiver"))
}

fn wrap_effect_for_anim(vm: &mut Vm, h: &mut WebHost, anim_id: u64) -> JsValue {
    if let Some(&obj) = h.web_anim.anim_to_effect.get(&anim_id) {
        return JsValue::from_obj(obj);
    }
    let now = h.clock.anim_now();
    let owner = h.anim_owner(anim_id);
    let Some(snap) = h.anim_engine(owner).and_then(|e| e.snapshot(anim_id, now)) else { return JsValue::NULL };
    let of_transition = h.vt_target(owner, snap.node);
    let eid = h.fresh_id();
    h.web_anim.effects.insert(eid, EffectRecord {
        anim_id: Some(anim_id),
        target: Some(of_transition.as_ref().map_or(snap.node, |t| t.0)),
        pseudo_element: of_transition.map(|t| t.1).or_else(|| snap.target.pseudo().map(str::to_owned)),
        composite: "replace".into(),
        iteration_composite: CompositeOp::Replace,
        keyframes: Vec::new(),
        raw_keyframes: snap.raw_keyframes,
        spec: snap.spec,
    });
    let composite = h.anim_engine(owner).map_or("replace", |e| e.composite_of(anim_id));
    // Only the rule's own keyframes stay with an effect that leaves the animation.
    let frames = css_keyframes(h, anim_id, false);
    if let Some(rec) = h.web_anim.effects.get_mut(&eid) {
        rec.composite = composite.into();
        if let Some(frames) = frames { rec.raw_keyframes = frames; }
    }
    let val = h.alloc_with_proto(vm, HostClass::KeyframeEffect, h.proto(vm, "KeyframeEffect"), eid, Vec::new());
    h.web_anim.anim_to_effect.insert(anim_id, val.as_obj().unwrap());
    val
}

// ----- Document / Element entrypoints -----

fn doc_timeline(cx: &mut JsContext, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let rid = vm.current_realm();
    if let Some(&obj) = h.web_anim.timeline_objs.get(&rid) { return Ok(JsValue::from_obj(obj)); }
    let obj = vm.alloc_ordinary(Some(h.proto(vm, "DocumentTimeline")));
    h.web_anim.timeline_objs.insert(rid, obj);
    Ok(JsValue::from_obj(obj))
}

fn collect_animations_array(vm: &mut Vm, h: &mut WebHost, doc: NodeId, target: Option<NodeId>, subtree: bool) -> JsValue {
    let owner = h.anim_owner_of_doc(doc);
    match owner {
        AnimOwner::Frame(iframe) => h.ensure_frame_styled(iframe),
        AnimOwner::Root | AnimOwner::ViewTransition(_) => flush_page(h),
        AnimOwner::Detached => return JsValue::from_obj(vm.new_array(Vec::new())),
    }
    let of_transition = h.vt_animation_ids(doc, target, subtree);
    let now = h.clock.anim_now();
    let Some(engine) = h.anim_engine(owner) else {
        return JsValue::from_obj(vm.new_array(Vec::new()));
    };
    let ids = engine.all_ids(target, subtree, &h.page.dom, now);
    let kinds: Vec<(u64, AnimKind)> = ids.into_iter()
        .filter_map(|id| engine.snapshot(id, now).map(|s| (id, s.kind)))
        .collect();
    let of_transition = of_transition.into_iter().filter_map(|(scope, id)| Some((id, h.vt_engine(scope)?.snapshot(id, now)?.kind)));
    let kinds: Vec<(u64, AnimKind)> = kinds.into_iter().chain(of_transition).collect();
    let mut vals = Vec::with_capacity(kinds.len());
    for (id, kind) in kinds {
        vals.push(wrap_animation(vm, h, id, kind));
    }
    JsValue::from_obj(vm.new_array(vals))
}

fn doc_get_animations(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h, doc) = node_parts(cx, t)?;
    Ok(collect_animations_array(vm, h, doc, None, true))
}

fn elem_get_animations(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let opt = arg(a, 0);
    let subtree = if opt.is_object() {
        let v = prop(cx, opt, "subtree")?;
        cx.vm.truthy(v)
    } else {
        false
    };
    let (vm, h, n) = node_parts(cx, t)?;
    let doc = h.owner_document(n);
    Ok(collect_animations_array(vm, h, doc, Some(n), subtree))
}

fn elem_animate(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let node = node_receiver(cx, t)?;
    let (keyframes, raw_keyframes) = parse_keyframes(cx, arg(a, 0))?;
    let mut spec = default_web_spec();
    let mut anim_id_str = String::new();
    let opt = arg(a, 1);
    parse_timing(cx, opt, &mut spec, Some(&mut anim_id_str))?;
    let composite = if opt.is_object() {
        let v = prop(cx, opt, "composite")?;
        if v.is_undefined() { CompositeOp::Replace } else { parse_composite_str(&cx.to_string(v)?).unwrap_or(CompositeOp::Replace) }
    } else {
        CompositeOp::Replace
    };
    let iteration_composite = iteration_composite_option(cx, opt)?;
    let pseudo = pseudo_option(cx, opt)?;
    let (vm, h) = host_parts(cx)?;
    let now = h.clock.anim_now();
    let (owner, node, keyframes) = effect_owner(h, node, pseudo.as_deref(), keyframes);
    let id = if let Some(e) = h.anim_engine_mut(owner) { e.fresh_id() } else { h.animations.fresh_id() };
    let js_anim = JsAnimation {
        id, anim_id_str, node, untargeted: false, keyframes, raw_keyframes, spec, composite, iteration_composite,
        start_time: Some(now), hold_time: None, playback_rate: 1.0,
        paused: false, canceled: false, finished: false, tracks: Vec::new(), custom_tracks: Vec::new(),
    };
    add_js_animation_for_owner(h, owner, js_anim, true);
    h.update_animated_styles();
    Ok(wrap_animation(vm, h, id, AnimKind::WebAnimation))
}

/// The `pseudoElement` member of an effect's options.
fn pseudo_option(cx: &mut JsContext, opt: JsValue) -> JsResult<Option<String>> {
    let v = if opt.is_object() { prop(cx, opt, "pseudoElement")? } else { JsValue::UNDEFINED };
    Ok(if v.is_nullish() { None } else { Some(cx.to_string(v)?.to_string()) })
}

/// Whose animation an effect on `pseudo` of `node` is, and the node it runs on there. One on a
/// view transition pseudo-element that is not generated has nothing to change.
fn effect_owner(h: &WebHost, node: NodeId, pseudo: Option<&str>, keyframes: Vec<JsKeyframe>) -> (AnimOwner, NodeId, Vec<JsKeyframe>) {
    match pseudo.and_then(|p| h.vt_pseudo(node, p)) {
        Some(Some((scope, part))) => (AnimOwner::ViewTransition(scope), part, keyframes),
        Some(None) => (h.anim_owner_of_node(node), node, Vec::new()),
        None => (h.anim_owner_of_node(node), node, keyframes),
    }
}

/// The `iterationComposite` member of an effect's options (Web Animations 2 §6.6).
fn iteration_composite_option(cx: &mut JsContext, opt: JsValue) -> JsResult<CompositeOp> {
    let v = if opt.is_object() { prop(cx, opt, "iterationComposite")? } else { JsValue::UNDEFINED };
    Ok(if !v.is_undefined() && &*cx.to_string(v)? == "accumulate" { CompositeOp::Accumulate } else { CompositeOp::Replace })
}

// ----- Constructors -----

pub(crate) fn new_document_timeline(cx: &mut JsContext, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx, |vm, h| Ok(JsValue::from_obj(vm.alloc_ordinary(Some(h.proto(vm, "DocumentTimeline"))))))
}

pub(crate) fn new_playback_event(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let kind = cx.to_string(arg(a, 0))?.to_string();
    let init = arg(a, 1);
    let ct = if init.is_object() { prop(cx, init, "currentTime")? } else { JsValue::NULL };
    let tt = if init.is_object() { prop(cx, init, "timelineTime")? } else { JsValue::NULL };
    let (vm, h) = host_parts(cx)?;
    let (_, ev) = h.new_event(vm, "AnimationPlaybackEvent", LiveEvent::new(&kind, false, false, JsValue::NULL));
    let obj = ev.as_obj().unwrap();
    field(vm, obj, "currentTime", if ct.is_undefined() { JsValue::NULL } else { ct });
    field(vm, obj, "timelineTime", if tt.is_undefined() { JsValue::NULL } else { tt });
    Ok(ev)
}

pub(crate) fn new_keyframe_effect(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let target_v = arg(a, 0);
    let target = if target_v.is_nullish() { None } else { Some(node_receiver(cx, target_v)?) };
    let (keyframes, raw_keyframes) = parse_keyframes(cx, arg(a, 1))?;
    let mut spec = default_web_spec();
    let opt = arg(a, 2);
    parse_timing(cx, opt, &mut spec, None)?;
    let pseudo_element = pseudo_option(cx, opt)?;
    let composite = if opt.is_object() {
        let v = prop(cx, opt, "composite")?;
        if v.is_undefined() { "replace".into() } else { cx.to_string(v)?.to_string() }
    } else { "replace".into() };
    let iteration_composite = iteration_composite_option(cx, opt)?;
    let (vm, h) = host_parts(cx)?;
    let eid = h.fresh_id();
    h.web_anim.effects.insert(eid, EffectRecord {
        anim_id: None, target, pseudo_element, composite, iteration_composite, keyframes, raw_keyframes, spec,
    });
    Ok(h.alloc_with_proto(vm, HostClass::KeyframeEffect, h.proto(vm, "KeyframeEffect"), eid, Vec::new()))
}

pub(crate) fn new_animation(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let eff_val = arg(a, 0);
    let (vm, h) = host_parts(cx)?;
    let eff_id = h.try_id(vm, eff_val, HostClass::KeyframeEffect);
    let target = eff_id.and_then(|eid| h.web_anim.effects.get(&eid)).and_then(|r| Some((r.target?, r.pseudo_element.clone(), r.keyframes.clone())));
    let (owner, node, keyframes) = target.map_or((AnimOwner::Root, None, Vec::new()), |(node, pseudo, keyframes)| {
        let (owner, node, keyframes) = effect_owner(h, node, pseudo.as_deref(), keyframes);
        (owner, Some(node), keyframes)
    });
    let id = if let Some(e) = h.anim_engine_mut(owner) { e.fresh_id() } else { h.animations.fresh_id() };
    if let Some(eid) = eff_id {
        let pending = h.web_anim.effects.get_mut(&eid).and_then(|rec| {
            rec.anim_id = Some(id);
            let node = node?;
            let composite = parse_composite_str(&rec.composite).unwrap_or(CompositeOp::Replace);
            Some(JsAnimation {
                id, anim_id_str: String::new(), node, untargeted: false,
                keyframes, raw_keyframes: rec.raw_keyframes.clone(),
                spec: rec.spec.clone(), composite, iteration_composite: rec.iteration_composite, start_time: None, hold_time: None,
                playback_rate: 1.0, paused: true, canceled: false, finished: false, tracks: Vec::new(), custom_tracks: Vec::new(),
            })
        });
        if let Some(js_anim) = pending {
            add_js_animation_for_owner(h, owner, js_anim, false);
        }
        if let Some(eo) = eff_val.as_obj() { h.web_anim.anim_to_effect.insert(id, eo); }
    }
    Ok(wrap_animation(vm, h, id, AnimKind::WebAnimation))
}

// ----- Animation methods & accessors -----

fn anim_get_id(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let id = anim_id_of(vm, h, t)?;
    let owner = h.anim_owner(id);
    let s = h.web_anim.ids.get(&id).cloned()
        .or_else(|| h.anim_engine(owner).and_then(|e| e.snapshot(id, h.clock.anim_now())).map(|s| s.anim_id_str))
        .unwrap_or_default();
    Ok(vm.new_string(&s))
}

fn anim_set_id(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let s = cx.to_string(arg(a, 0))?.to_string();
    let (vm, h) = host_parts(cx)?;
    let id = anim_id_of(vm, h, t)?;
    let owner = h.anim_owner(id);
    h.web_anim.ids.insert(id, s.clone());
    if let Some(e) = h.anim_engine_mut(owner) { e.set_anim_id_str(id, s); }
    Ok(JsValue::UNDEFINED)
}

fn anim_get_effect(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let id = anim_id_of(vm, h, t)?;
    Ok(wrap_effect_for_anim(vm, h, id))
}

fn anim_set_effect(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let id = anim_id_of(vm, h, t)?;
    let eff = arg(a, 0);
    let replacement = match eff.as_obj() {
        Some(eo) => {
            let eid = h.receiver_id(vm, eff, HostClass::KeyframeEffect)?;
            // The effect the animation already has keeps following style.
            if h.web_anim.anim_to_effect.insert(id, eo) == Some(eo) { return Ok(JsValue::UNDEFINED); }
            let Some(rec) = h.web_anim.effects.get_mut(&eid) else { return Ok(JsValue::UNDEFINED) };
            rec.anim_id = Some(id);
            Some(ReplacementEffect {
                keyframes: rec.keyframes.clone(), spec: rec.spec.clone(),
                composite: parse_composite_str(&rec.composite).unwrap_or(CompositeOp::Replace),
            })
        }
        None => {
            if h.web_anim.anim_to_effect.remove(&id).is_some() {
                for rec in h.web_anim.effects.values_mut().filter(|r| r.anim_id == Some(id)) { rec.anim_id = None; }
            }
            None
        }
    };
    replace_effect(h, id, replacement);
    Ok(JsValue::UNDEFINED)
}

fn replace_effect(h: &mut WebHost, id: u64, effect: Option<ReplacementEffect>) {
    let owner = h.anim_owner(id);
    match owner {
        AnimOwner::Root | AnimOwner::Detached => {
            h.update_animated_styles();
            let vp = h.media_ctx();
            h.animations.replace_effect(id, effect, &h.page.dom, &h.base_styles, &h.styles, &h.engine, vp);
            crate::anim_patch::seed_base_styles(h, id);
        }
        AnimOwner::Frame(iframe) => {
            h.ensure_frame_styled(iframe);
            let size = h.frame_viewport_size(iframe);
            let vp = ViewportCtx { width: size.width, height: size.height, dpi: h.dpi, dark_mode: h.prefers_dark_in(Some(iframe)) };
            let dom = &h.page.dom;
            if let Some(frame) = h.frames.by_iframe.get_mut(&iframe) {
                let r = &mut frame.render;
                r.animations.replace_effect(id, effect, dom, &r.base_styles, &r.styles, &r.style_engine, vp);
                crate::anim_patch::seed_base_styles_in(dom, &r.animations, &mut r.base_styles, &r.styles, id);
            }
        }
        AnimOwner::ViewTransition(scope) => {
            h.vt_with(scope, |v, engine, vp| {
                v.anim.replace_effect(id, effect, &v.dom, &v.base, &v.styles, engine, vp);
                crate::anim_patch::seed_base_styles_in(&v.dom, &v.anim, &mut v.base, &v.styles, id);
            });
        }
    }
    mark_anim_owner_dirty(h, owner, false);
    h.update_animated_styles();
}

/// Makes a transition that script is about to replay restorable by later samples.
fn revive(h: &mut WebHost, id: u64) {
    let owner = h.anim_owner(id);
    let Some(e) = h.anim_engine_mut(owner) else { return };
    e.unretire(id);
    match owner {
        AnimOwner::Root => crate::anim_patch::seed_base_styles(h, id),
        AnimOwner::Frame(iframe) => {
            let dom = &h.page.dom;
            if let Some(frame) = h.frames.by_iframe.get_mut(&iframe) {
                let r = &mut frame.render;
                crate::anim_patch::seed_base_styles_in(dom, &r.animations, &mut r.base_styles, &r.styles, id);
            }
        }
        AnimOwner::ViewTransition(scope) => {
            h.vt_with(scope, |v, _, _| crate::anim_patch::seed_base_styles_in(&v.dom, &v.anim, &mut v.base, &v.styles, id));
        }
        AnimOwner::Detached => {}
    }
}

/// Style changes apply before script reads an animation's state.
fn flushed(h: &mut WebHost, id: u64) -> AnimOwner {
    let owner = h.anim_owner(id);
    flush_styles(h, owner);
    owner
}

fn flushed_id(cx: &mut JsContext, t: JsValue) -> JsResult<u64> {
    let (vm, h) = host_parts(cx)?;
    let id = anim_id_of(vm, h, t)?;
    flushed(h, id);
    Ok(id)
}

/// A style that queries the size of a container is only up to date after layout.
fn flush_page(h: &mut WebHost) {
    if h.styles.containers.is_empty() { h.update_animated_styles(); } else { h.ensure_layout_for_js(); }
}

fn flush_styles(h: &mut WebHost, owner: AnimOwner) {
    match owner {
        AnimOwner::Root => flush_page(h),
        AnimOwner::Frame(iframe) => h.ensure_frame_styled(iframe),
        AnimOwner::ViewTransition(_) => {
            flush_page(h);
            h.vt_sync();
        }
        AnimOwner::Detached => {}
    }
}

fn anim_get_timeline(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let detached = with_host(cx, |vm, h| {
        let id = anim_id_of(vm, h, t)?;
        Ok(h.web_anim.detached.contains(&id))
    })?;
    if detached { Ok(JsValue::NULL) } else { doc_timeline(cx, t, a) }
}

/// Without a timeline the current time is unresolved: the effect is idle, its
/// cancel event fires, and its promises stay as they are.
fn anim_set_timeline(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let detach = arg(a, 0).is_nullish();
    let (vm, h) = host_parts(cx)?;
    let id = anim_id_of(vm, h, t)?;
    let owner = flushed(h, id);
    let now = h.clock.anim_now();
    if !detach {
        h.web_anim.detached.remove(&id);
        return Ok(JsValue::UNDEFINED);
    }
    if h.web_anim.detached.insert(id) {
        if let Some(e) = h.anim_engine_mut(owner) { e.control(id, "cancel", now); }
        h.update_animated_styles();
        mark_anim_owner_dirty(h, owner, false);
    }
    Ok(JsValue::UNDEFINED)
}

fn anim_get_pending(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let id = anim_id_of(vm, h, t)?;
    let owner = flushed(h, id);
    let pending = h.anim_engine(owner).is_some_and(|e| e.is_pending(id));
    Ok(if pending { JsValue::TRUE } else { JsValue::FALSE })
}

fn anim_get_start_time(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let id = anim_id_of(vm, h, t)?;
    let owner = flushed(h, id);
    Ok(h.anim_engine(owner).and_then(|e| e.snapshot(id, h.clock.anim_now())).and_then(|s| s.start_time).map_or(JsValue::NULL, JsValue::number))
}

fn anim_set_start_time(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let v = arg(a, 0);
    let val = if v.is_nullish() { None } else { Some(cx.to_number(v)?) };
    let (vm, h) = host_parts(cx)?;
    let id = anim_id_of(vm, h, t)?;
    let owner = h.anim_owner(id);
    let now = h.clock.anim_now();
    revive(h, id);
    // The next style update shows it, with the style changes made until then.
    if let Some(e) = h.anim_engine_mut(owner) { e.set_start_time(id, val, now); }
    mark_anim_owner_dirty(h, owner, false);
    Ok(JsValue::UNDEFINED)
}

fn anim_get_current_time(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let id = anim_id_of(vm, h, t)?;
    let owner = h.anim_owner(id);
    Ok(h.anim_engine(owner).and_then(|e| e.snapshot(id, h.clock.anim_now())).and_then(|s| s.current_time).map_or(JsValue::NULL, JsValue::number))
}

fn anim_set_current_time(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let v = arg(a, 0);
    let val = if v.is_nullish() { None } else { Some(cx.to_number(v)?) };
    let (vm, h) = host_parts(cx)?;
    let id = anim_id_of(vm, h, t)?;
    let owner = h.anim_owner(id);
    let now = h.clock.anim_now();
    // A resolved current time cannot be made unresolved.
    if val.is_none() {
        if h.anim_engine(owner).and_then(|e| e.snapshot(id, now)).is_some_and(|s| s.current_time.is_some()) {
            return Err(vm.type_error("currentTime cannot be unresolved"));
        }
        return Ok(JsValue::UNDEFINED);
    }
    revive(h, id);
    let finished = |h: &WebHost| h.anim_engine(owner).and_then(|e| e.snapshot(id, now)).is_some_and(|s| s.play_state == "finished");
    let was_finished = finished(h);
    if let Some(e) = h.anim_engine_mut(owner) { e.set_current_time(id, val, now); }
    if was_finished && !finished(h) { h.web_anim.finished_caps.remove(&id); }
    mark_anim_owner_dirty(h, owner, false);
    Ok(JsValue::UNDEFINED)
}

fn anim_get_playback_rate(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let id = anim_id_of(vm, h, t)?;
    let owner = h.anim_owner(id);
    Ok(JsValue::number(h.anim_engine(owner).and_then(|e| e.snapshot(id, h.clock.anim_now())).map_or(1.0, |s| s.playback_rate)))
}

fn anim_set_playback_rate(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let rate = cx.to_number(arg(a, 0))?;
    if !rate.is_finite() { return Err(cx.vm.type_error("Invalid playbackRate")); }
    let (vm, h) = host_parts(cx)?;
    let id = anim_id_of(vm, h, t)?;
    let owner = h.anim_owner(id);
    let now = h.clock.anim_now();
    if let Some(e) = h.anim_engine_mut(owner) { e.set_playback_rate(id, rate, now); }
    h.update_animated_styles();
    mark_anim_owner_dirty(h, owner, false);
    Ok(JsValue::UNDEFINED)
}

fn anim_get_play_state(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let id = anim_id_of(vm, h, t)?;
    let owner = flushed(h, id);
    let st = h.anim_engine(owner).and_then(|e| e.snapshot(id, h.clock.anim_now())).map_or("idle", |s| s.play_state);
    Ok(vm.new_string(st))
}

fn anim_get_ready(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let id = flushed_id(cx, t)?;
    reject_canceled(cx, id)?;
    let (cached, pending) = with_host(cx, |_, h| {
        let owner = h.anim_owner(id);
        if h.anim_engine_mut(owner).is_some_and(|e| e.ready_stale.remove(&id)) {
            h.web_anim.ready_promises.remove(&id);
        }
        let pending = h.anim_engine(owner).is_some_and(|e| e.is_pending(id));
        Ok((h.web_anim.ready_promises.get(&id).copied(), pending))
    })?;
    if let Some(cap) = cached { return Ok(cap.value()); }
    let cap = Capability::new(cx)?;
    if !pending { cap.settle(cx, Ok(t))?; }
    let (_, h) = host_parts(cx)?;
    h.web_anim.ready_promises.insert(id, cap);
    Ok(cap.value())
}

fn anim_get_finished(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let id = with_host(cx, |vm, h| anim_id_of(vm, h, t))?;
    reject_canceled(cx, id)?;
    let (existing, already_finished) = with_host(cx, |_, h| {
        let owner = h.anim_owner(id);
        let existing = h.web_anim.finished_caps.get(&id).copied();
        let fin = h.anim_engine(owner).and_then(|e| e.snapshot(id, h.clock.anim_now())).is_some_and(|s| s.play_state == "finished");
        Ok((existing, fin))
    })?;
    if let Some(cap) = existing { return Ok(cap.value()); }
    let cap = Capability::new(cx)?;
    if already_finished { cap.settle(cx, Ok(t))?; }
    with_host(cx, |_, h| { h.web_anim.finished_caps.insert(id, cap); Ok(cap.value()) })
}

fn anim_control(cx: &mut JsContext, t: JsValue, action: &str) -> JsResult<JsValue> {
    // `finish()` and the style change pending now take effect together (CSS Animations 2 §2.1).
    let id = if action == "finish" { with_host(cx, |vm, h| anim_id_of(vm, h, t))? } else { flushed_id(cx, t)? };
    reject_canceled(cx, id)?;
    let (outcome, settled_ready) = with_host(cx, |vm, h| {
        let owner = h.anim_owner(id);
        let now = h.clock.anim_now();
        let snap = h.anim_engine(owner).and_then(|e| e.snapshot(id, now));
        let backwards = |rate: f64| match action { "play" => rate < 0.0, "reverse" => rate > 0.0, _ => false };
        if snap.as_ref().is_some_and(|s| backwards(s.playback_rate)
            && s.spec.iteration_count == AnimationIterationCount::Infinite && s.spec.duration_ms > 0.0
            && s.current_time.is_none_or(|t| t <= 0.0)) {
            return Err(h.dom_exception(vm, "InvalidStateError", "Cannot play a reversed infinite animation."));
        }
        let prior = snap.map(|s| s.play_state);
        if action != "cancel" { revive(h, id); }
        let outcome = h.anim_engine_mut(owner).and_then(|e| e.control(id, action, now));
        let mut settled_ready = None;
        if outcome.is_some() {
            let mut cleared_pending = false;
            let mut pushed_pending = false;
            if let Some(e) = h.anim_engine_mut(owner) {
                if matches!(action, "cancel" | "finish") && e.pending_ready.contains(&id) {
                    e.pending_ready.retain(|&pending| pending != id);
                    cleared_pending = true;
                } else if (action == "play" && prior != Some("running") || action == "pause" && prior != Some("paused")
                    || action == "reverse") && !e.pending_ready.contains(&id) {
                    e.pending_ready.push(id);
                    pushed_pending = true;
                }
            }
            if cleared_pending {
                settled_ready = h.web_anim.ready_promises.get(&id).copied();
                if action == "cancel" { h.web_anim.ready_promises.remove(&id); }
            } else if pushed_pending {
                h.web_anim.ready_promises.remove(&id);
            }
        }
        // Only a promise that has resolved is replaced (Web Animations 1, updating the finished state).
        if matches!(action, "play" | "reverse") && prior == Some("finished") {
            h.web_anim.finished_caps.remove(&id);
        }
        h.update_animated_styles();
        mark_anim_owner_dirty(h, owner, false);
        Ok((outcome, settled_ready))
    })?;
    if let Some(cap) = settled_ready {
        cap.root(cx);
        if action == "cancel" {
            let err = with_host(cx, |vm, h| Ok(h.dom_exception(vm, "AbortError", "The animation was aborted.")))?;
            cap.settle(cx, Err(err))?;
        } else { cap.settle(cx, Ok(t))?; }
    }
    if let Some((finished_now, canceled_now)) = outcome {
        if finished_now || canceled_now {
            settle_one_in_cx(cx, id, canceled_now)?;
        }
    }
    Ok(JsValue::UNDEFINED)
}

fn anim_commit_styles(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let id = anim_id_of(vm, h, t)?;
    let owner = h.anim_owner(id);
    h.update_animated_styles();
    let now = h.clock.anim_now();
    let Some(snap) = h.anim_engine(owner).and_then(|e| e.snapshot(id, now)) else { return Ok(JsValue::UNDEFINED) };
    let (style, vp) = match owner {
        AnimOwner::Root => (h.styles.elements.get(&snap.node), h.viewport),
        AnimOwner::Frame(iframe) => (
            h.frames.by_iframe.get(&iframe).and_then(|f| f.render.styles.elements.get(&snap.node)),
            h.frame_viewport_size(iframe),
        ),
        AnimOwner::ViewTransition(_) | AnimOwner::Detached => (None, h.viewport),
    };
    let Some(style) = style else { return Ok(JsValue::UNDEFINED) };
    let props: Vec<String> = snap.raw_keyframes.iter()
        .flat_map(|(_, pairs)| pairs.iter().filter_map(|(k, _)| keyframe_css_prop(k)))
        .collect();
    if !props.is_empty() {
        let mut decls = Vec::new();
        for p in props {
            let functions = if p == "transform" { h.anim_engine(owner).and_then(|e| e.transform_text(snap.node, &style.box_style.fx.transform)) } else { None };
            let v = functions.unwrap_or_else(|| makepad_web_css::serialize_computed_property(style, None, None, vp, &p));
            if !v.is_empty() { decls.push(format!("{p}: {v}")); }
        }
        if !decls.is_empty() {
            let existing = h.page.dom.get_attr(snap.node, "style").unwrap_or("").to_string();
            let next = if existing.trim().is_empty() { decls.join("; ") } else { format!("{existing}; {}", decls.join("; ")) };
            h.page.dom.set_attr(snap.node, "style", &next);
            mark_anim_owner_dirty(h, owner, true);
        }
    }
    Ok(JsValue::UNDEFINED)
}

fn css_anim_name(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let id = anim_id_of(vm, h, t)?;
    let owner = h.anim_owner(id);
    let name = h.anim_engine(owner).and_then(|e| e.snapshot(id, h.clock.anim_now())).map(|s| s.name).unwrap_or_default();
    Ok(vm.new_string(&name))
}

fn css_tr_prop(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let id = anim_id_of(vm, h, t)?;
    let owner = h.anim_owner(id);
    let name = h.anim_engine(owner).and_then(|e| e.snapshot(id, h.clock.anim_now())).map(|s| s.name).unwrap_or_default();
    Ok(vm.new_string(&name))
}

// ----- KeyframeEffect methods & accessors -----

/// The base styles of the animated elements of `owner`, and the shown styles.
fn styles_of(h: &WebHost, owner: AnimOwner) -> Option<(&Styles, &Styles)> {
    match owner {
        AnimOwner::Root => Some((&h.base_styles, &h.styles)),
        AnimOwner::Frame(iframe) => h.frames.by_iframe.get(&iframe).map(|f| (&f.render.base_styles, &f.render.styles)),
        AnimOwner::ViewTransition(scope) => h.vt_styles(scope),
        AnimOwner::Detached => None,
    }
}

fn css_keyframes(h: &WebHost, id: u64, implicit: bool) -> Option<Keyframes> {
    let owner = h.anim_owner(id);
    let engine = h.anim_engine(owner)?;
    let (node, target) = engine.css_target(id)?;
    let holder = h.anim_owner_of_node(node);
    if !matches!(owner, AnimOwner::ViewTransition(_)) && holder != owner {
        let (base, shown) = styles_of(h, holder)?;
        let styles = if base.elements.contains_key(&node) { base } else { shown };
        let (rules, vp) = match owner {
            AnimOwner::Frame(iframe) => (&h.frames.by_iframe.get(&iframe)?.render.style_engine, h.frame_viewport_size(iframe)),
            _ => (&h.engine, h.viewport),
        };
        let vp = ViewportCtx { width: vp.width, height: vp.height, dpi: h.dpi, dark_mode: h.dark_mode };
        return engine.foreign_keyframes(id, node, styles, &h.page.dom, rules, &h.shadow.shadow_engines, vp);
    }
    let (base, shown) = styles_of(h, owner)?;
    // A pseudo-element's shown style is its own; an element's base style is kept apart while animating.
    let underlying = match target {
        AnimTarget::Element => base.elements.get(&node).or_else(|| shown.elements.get(&node)),
        _ => target.styles(shown).get(&node),
    };
    engine.css_keyframes(id, underlying.filter(|_| implicit))
}

fn eff_get_target(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let eid = h.receiver_id(vm, t, HostClass::KeyframeEffect)?;
    Ok(h.web_anim.effects.get(&eid).and_then(|e| e.target).map_or(JsValue::NULL, |n| h.wrap_node(vm, n)))
}

fn eff_set_target(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let eid = h.receiver_id(vm, t, HostClass::KeyframeEffect)?;
    let v = arg(a, 0);
    let n = if v.is_nullish() { None } else { Some(h.node(vm, v, HostClass::Node)?) };
    let Some(rec) = h.web_anim.effects.get_mut(&eid) else { return Ok(JsValue::UNDEFINED) };
    let moved = std::mem::replace(&mut rec.target, n) != n;
    if let Some(id) = rec.anim_id.filter(|_| moved) {
        let owner = h.anim_owner(id);
        // The pseudo-elements of a view transition are in a tree of their own.
        if !matches!(owner, AnimOwner::ViewTransition(_)) {
            if let Some(e) = h.anim_engine_mut(owner) { e.set_target(id, n); }
            mark_anim_owner_dirty(h, owner, true);
        }
    }
    Ok(JsValue::UNDEFINED)
}

fn eff_get_pseudo(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let eid = h.receiver_id(vm, t, HostClass::KeyframeEffect)?;
    Ok(h.web_anim.effects.get(&eid).and_then(|e| e.pseudo_element.as_deref())
        .map_or(JsValue::NULL, |s| vm.new_string(s)))
}

fn eff_set_pseudo(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let v = arg(a, 0);
    let ps = if v.is_nullish() { None } else { Some(cx.to_string(v)?.to_string()) };
    let (vm, h) = host_parts(cx)?;
    let eid = h.receiver_id(vm, t, HostClass::KeyframeEffect)?;
    if let Some(rec) = h.web_anim.effects.get_mut(&eid) { rec.pseudo_element = ps; }
    Ok(JsValue::UNDEFINED)
}

fn eff_get_composite(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let eid = h.receiver_id(vm, t, HostClass::KeyframeEffect)?;
    let s = h.web_anim.effects.get(&eid).map_or("replace", |e| e.composite.as_str()).to_string();
    Ok(vm.new_string(&s))
}

fn eff_set_composite(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let s = cx.to_string(arg(a, 0))?.to_string();
    let (vm, h) = host_parts(cx)?;
    let eid = h.receiver_id(vm, t, HostClass::KeyframeEffect)?;
    let aid = h.web_anim.effects.get(&eid).and_then(|e| e.anim_id);
    let op = parse_composite_str(&s).unwrap_or(CompositeOp::Replace);
    if let Some(rec) = h.web_anim.effects.get_mut(&eid) { rec.composite = s; }
    if let Some(id) = aid {
        let owner = h.anim_owner(id);
        if let Some(e) = h.anim_engine_mut(owner) { e.update_js_composite(id, op); }
        h.update_animated_styles();
        mark_anim_owner_dirty(h, owner, false);
    }
    Ok(JsValue::UNDEFINED)
}

fn timing_object(vm: &mut Vm, spec: &AnimationSpec, computed: bool, current_time: Option<f64>) -> JsValue {
    let o = vm.new_object();
    field(vm, o, "delay", JsValue::number(spec.delay_ms));
    field(vm, o, "endDelay", JsValue::number(0.0));
    let fill = match spec.fill_mode {
        AnimationFillMode::None if computed => "none",
        AnimationFillMode::None => "auto",
        AnimationFillMode::Forwards => "forwards",
        AnimationFillMode::Backwards => "backwards",
        AnimationFillMode::Both => "both",
    };
    let fill_v = vm.new_string(fill);
    field(vm, o, "fill", fill_v);
    field(vm, o, "iterationStart", JsValue::number(0.0));
    let iters = match spec.iteration_count {
        AnimationIterationCount::Finite(n) => f64::from(n),
        AnimationIterationCount::Infinite => f64::INFINITY,
    };
    field(vm, o, "iterations", JsValue::number(iters));
    field(vm, o, "duration", JsValue::number(spec.duration_ms));
    let dir = match spec.direction {
        AnimationDirection::Normal => "normal",
        AnimationDirection::Reverse => "reverse",
        AnimationDirection::Alternate => "alternate",
        AnimationDirection::AlternateReverse => "alternate-reverse",
    };
    let dir_v = vm.new_string(dir);
    field(vm, o, "direction", dir_v);
    let easing_v = vm.new_string(&spec.timing.css_text());
    field(vm, o, "easing", easing_v);
    if computed {
        let mut t = computed_timing(spec, iters, current_time);
        if let Some(progress) = t.progress.filter(|_| spec.timing != TimingFunction::Linear) {
            let before = current_time.is_some_and(|t| t < spec.delay_ms);
            t.progress = Some(f64::from(eval_timing(spec.timing, progress as f32, before)));
        }
        field(vm, o, "endTime", JsValue::number(t.end_time));
        field(vm, o, "activeDuration", JsValue::number(t.active_duration));
        field(vm, o, "localTime", current_time.map_or(JsValue::NULL, JsValue::number));
        field(vm, o, "progress", t.progress.map_or(JsValue::NULL, JsValue::number));
        field(vm, o, "currentIteration", t.current_iteration.map_or(JsValue::NULL, JsValue::number));
    }
    JsValue::from_obj(o)
}

struct ComputedTiming { end_time: f64, active_duration: f64, progress: Option<f64>, current_iteration: Option<f64> }

/// Web Animations 1 §4.8 at local time `local` (forward playback, iteration start 0, no
/// end delay): the active duration and end time, then the phase, active time, iteration
/// progress, current iteration and directed progress. The effect's own easing is linear.
fn computed_timing(spec: &AnimationSpec, iterations: f64, local: Option<f64>) -> ComputedTiming {
    let (delay, duration) = (spec.delay_ms, spec.duration_ms);
    let active_duration = if duration == 0.0 || iterations == 0.0 { 0.0 } else { duration * iterations };
    let end_time = (delay + active_duration).max(0.0);
    let mut out = ComputedTiming { end_time, active_duration, progress: None, current_iteration: None };
    let Some(t) = local else { return out };
    let before_end = delay.min(end_time).max(0.0);
    let active_end = (delay + active_duration).min(end_time).max(0.0);
    let backwards = matches!(spec.fill_mode, AnimationFillMode::Backwards | AnimationFillMode::Both);
    let forwards = matches!(spec.fill_mode, AnimationFillMode::Forwards | AnimationFillMode::Both);
    let (before, after) = (t < before_end, t >= active_end && t >= before_end);
    let active_time = if before { backwards.then(|| (t - delay).max(0.0)) }
        else if after { forwards.then(|| (t - delay).min(active_duration).max(0.0)) }
        else { Some(t - delay) };
    let Some(active_time) = active_time else { return out };
    let overall = if duration == 0.0 { if before { 0.0 } else { iterations } } else { active_time / duration };
    let mut simple = if overall.is_infinite() { 0.0 } else { overall.rem_euclid(1.0) };
    if simple == 0.0 && !before && active_time == active_duration && iterations != 0.0 {
        simple = 1.0;
    }
    let iteration = if after && iterations.is_infinite() { f64::INFINITY }
        else if simple == 1.0 { overall.floor() - 1.0 } else { overall.floor() };
    let flips = match spec.direction {
        AnimationDirection::Normal => false,
        AnimationDirection::Reverse => true,
        AnimationDirection::Alternate => iteration.is_finite() && iteration.rem_euclid(2.0) == 1.0,
        AnimationDirection::AlternateReverse => iteration.is_finite() && iteration.rem_euclid(2.0) == 0.0,
    };
    out.progress = Some(if flips { 1.0 - simple } else { simple });
    out.current_iteration = Some(iteration);
    out
}

/// The effect's timing as its animation currently runs it, with the local time.
fn effect_timing(h: &mut WebHost, eid: u64, now: f64) -> (AnimationSpec, Option<f64>) {
    let Some((aid, own)) = h.web_anim.effects.get(&eid).map(|e| (e.anim_id, e.spec.clone())) else {
        return (default_web_spec(), None);
    };
    let snap = aid.and_then(|aid| {
        let owner = flushed(h, aid);
        h.anim_engine(owner).and_then(|eng| eng.snapshot(aid, now))
    });
    match snap {
        Some(s) => (s.spec, s.current_time),
        None => (own, None),
    }
}

fn eff_get_timing(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let eid = h.receiver_id(vm, t, HostClass::KeyframeEffect)?;
    let now = h.clock.anim_now();
    let (spec, _) = effect_timing(h, eid, now);
    Ok(timing_object(vm, &spec, false, None))
}

fn eff_get_computed_timing(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let eid = h.receiver_id(vm, t, HostClass::KeyframeEffect)?;
    let now = h.clock.anim_now();
    let (spec, ct) = effect_timing(h, eid, now);
    Ok(timing_object(vm, &spec, true, ct))
}

fn eff_get_keyframes(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let eid = h.receiver_id(vm, t, HostClass::KeyframeEffect)?;
    let (aid, target) = h.web_anim.effects.get(&eid).map_or((None, None), |e| (e.anim_id, e.target));
    let live = aid.and_then(|aid| {
        flushed(h, aid);
        // The target may be in another document.
        if let Some(n) = target { flush_styles(h, h.anim_owner_of_node(n)); }
        css_keyframes(h, aid, true)
    });
    let raw = live.or_else(|| h.web_anim.effects.get(&eid).map(|e| e.raw_keyframes.clone())).unwrap_or_default();
    let len = raw.len();
    let mut items = Vec::with_capacity(len);
    for (i, (off, pairs)) in raw.into_iter().enumerate() {
        let o = vm.new_object();
        let comp = off.unwrap_or(if len <= 1 { 1.0 } else { i as f32 / (len - 1) as f32 });
        field(vm, o, "offset", off.map_or(JsValue::NULL, |x| JsValue::number(f64::from(x))));
        field(vm, o, "computedOffset", JsValue::number(f64::from(comp)));
        // Every computed keyframe names its easing and composite operation.
        for (member, initial) in [("easing", "linear"), ("composite", "auto")] {
            if !pairs.iter().any(|(k, _)| k == member) {
                let s = vm.new_string(initial);
                field(vm, o, member, s);
            }
        }
        for (k, v) in pairs {
            let s = vm.new_string(&v);
            field(vm, o, &k, s);
        }
        items.push(JsValue::from_obj(o));
    }
    Ok(JsValue::from_obj(vm.new_array(items)))
}

fn eff_set_keyframes(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (kfs, raw) = parse_keyframes(cx, arg(a, 0))?;
    let (vm, h) = host_parts(cx)?;
    let eid = h.receiver_id(vm, t, HostClass::KeyframeEffect)?;
    let aid = h.web_anim.effects.get(&eid).and_then(|e| e.anim_id);
    if let Some(rec) = h.web_anim.effects.get_mut(&eid) {
        rec.keyframes = kfs.clone();
        rec.raw_keyframes = raw.clone();
    }
    if let Some(id) = aid {
        let owner = h.anim_owner(id);
        let kind = h.anim_engine(owner).and_then(|e| e.snapshot(id, h.clock.anim_now())).map(|s| (s.kind, s.spec));
        if let Some((AnimKind::CssAnimation | AnimKind::CssTransition, spec)) = kind {
            let composite = h.web_anim.effects.get(&eid)
                .and_then(|r| parse_composite_str(&r.composite)).unwrap_or(CompositeOp::Replace);
            replace_effect(h, id, Some(ReplacementEffect { keyframes: kfs, spec, composite }));
            return Ok(JsValue::UNDEFINED);
        }
        match owner {
            AnimOwner::Root => {
                let vp = h.media_ctx();
                h.animations.update_js_keyframes(id, kfs, raw, &h.page.dom, &h.base_styles, &h.styles, &h.engine, vp);
            }
            AnimOwner::Frame(iframe) => {
                h.ensure_frame_styled(iframe);
                let size = h.frame_viewport_size(iframe);
                let vp = ViewportCtx { width: size.width, height: size.height, dpi: h.dpi, dark_mode: h.prefers_dark_in(Some(iframe)) };
                let dom = &h.page.dom;
                if let Some(frame) = h.frames.by_iframe.get_mut(&iframe) {
                    let r = &mut frame.render;
                    r.animations.update_js_keyframes(id, kfs, raw, dom, &r.base_styles, &r.styles, &r.style_engine, vp);
                }
            }
            AnimOwner::ViewTransition(scope) => {
                h.vt_with(scope, |v, engine, vp| v.anim.update_js_keyframes(id, kfs, raw, &v.dom, &v.base, &v.styles, engine, vp));
            }
            AnimOwner::Detached => {}
        }
        mark_anim_owner_dirty(h, owner, true);
        h.update_animated_styles();
    }
    Ok(JsValue::UNDEFINED)
}

fn eff_update_timing(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let eid = with_host(cx, |vm, h| h.receiver_id(vm, t, HostClass::KeyframeEffect))?;
    let mut spec = with_host(cx, |_, h| {
        let now = h.clock.anim_now();
        Ok(effect_timing(h, eid, now).0)
    })?;
    let timing = arg(a, 0);
    parse_timing(cx, timing, &mut spec, None)?;
    let mut fields = SpecFields::default();
    if timing.is_object() {
        for (name, field) in [
            ("duration", SpecFields::DURATION), ("delay", SpecFields::DELAY), ("iterations", SpecFields::ITERATIONS),
            ("direction", SpecFields::DIRECTION), ("fill", SpecFields::FILL),
        ] {
            if !prop(cx, timing, name)?.is_undefined() { fields.insert(field); }
        }
    }
    let (_, h) = host_parts(cx)?;
    let aid = h.web_anim.effects.get(&eid).and_then(|e| e.anim_id);
    if let Some(rec) = h.web_anim.effects.get_mut(&eid) { rec.spec = spec.clone(); }
    if let Some(id) = aid {
        let owner = h.anim_owner(id);
        revive(h, id);
        if let Some(e) = h.anim_engine_mut(owner) {
            e.update_js_spec(id, spec, fields);
            e.force_resample();
        }
        h.update_animated_styles();
        mark_anim_owner_dirty(h, owner, false);
    }
    Ok(JsValue::UNDEFINED)
}

// ----- Settling finished / canceled Web Animations -----

/// The frame whose realm the promises and events of `owner`'s animations belong to.
fn frame_of(owner: AnimOwner) -> Option<Option<NodeId>> {
    match owner {
        AnimOwner::Frame(iframe) => Some(Some(iframe)),
        _ => None,
    }
}

/// Takes the promises that canceling `id` rejects: `finished`, and `ready` while it is pending.
fn take_canceled(h: &mut WebHost, id: u64) -> [Option<Capability>; 2] {
    let pending = h.anim_engine_mut(h.anim_owner(id)).is_some_and(|e| {
        let pending = e.is_pending(id);
        e.pending_ready.retain(|&p| p != id);
        pending
    });
    [h.web_anim.finished_caps.remove(&id), if pending { h.web_anim.ready_promises.remove(&id) } else { None }]
}

/// Resolves `caps` with the animation object, or rejects them as aborted without one.
fn settle_caps(cx: &mut JsContext, caps: [Option<Capability>; 2], with: Option<JsValue>) -> JsResult<()> {
    for cap in caps.into_iter().flatten() {
        let mark = cx.root_mark();
        cap.root(cx);
        let outcome = match with {
            Some(v) => Ok(v),
            None => Err(with_host(cx, |vm, h| Ok(h.dom_exception(vm, "AbortError", "The animation was aborted.")))?),
        };
        let res = cap.settle(cx, outcome);
        cx.root_reset(mark);
        res?;
    }
    Ok(())
}

/// Rejects the promises of `id` if a style change canceled it. Its `cancel` event waits for the
/// frame, and the promises script asks for until then are new ones (Web Animations 1 §4.4.14).
fn reject_canceled(cx: &mut JsContext, id: u64) -> JsResult<()> {
    let (frame, caps) = with_host(cx, |_, h| {
        let owner = h.anim_owner(id);
        let due = h.anim_engine(owner).is_some_and(|e| e.canceled_ids.contains(&id)) && h.web_anim.rejected.insert(id);
        Ok((frame_of(owner), if due { take_canceled(h, id) } else { [None; 2] }))
    })?;
    crate::frames::with_frame(cx, frame, |cx| settle_caps(cx, caps, None))
}

fn settle_one_in_cx(cx: &mut JsContext, id: u64, canceled: bool) -> JsResult<()> {
    let (owner_frame, obj, caps, ct, now) = with_host(cx, |_, h| {
        let owner = h.anim_owner(id);
        let obj = h.web_anim.anim_to_target.get(&id).map(|&(_, o)| o);
        let caps = if !canceled { [h.web_anim.finished_caps.get(&id).copied(), None] }
            else if h.web_anim.rejected.remove(&id) { [None; 2] }
            else { take_canceled(h, id) };
        let now = h.clock.anim_now();
        let ct = h.anim_engine(owner).and_then(|e| e.snapshot(id, now)).and_then(|s| s.current_time);
        Ok((frame_of(owner), obj, caps, ct, now))
    })?;
    crate::frames::with_frame(cx, owner_frame, |cx| {
        settle_caps(cx, caps, (!canceled).then(|| obj.map_or(JsValue::UNDEFINED, JsValue::from_obj)))?;
        if let Some(obj) = obj {
            let kind = if canceled { "cancel" } else { "finish" };
            let ev = with_host(cx, |vm, h| {
                let (_, ev) = h.new_event(vm, "AnimationPlaybackEvent", LiveEvent::new(kind, false, false, JsValue::NULL));
                let eo = ev.as_obj().unwrap();
                field(vm, eo, "currentTime", if canceled { JsValue::NULL } else { ct.map_or(JsValue::NULL, JsValue::number) });
                field(vm, eo, "timelineTime", JsValue::number(now));
                Ok(ev)
            })?;
            let _ = dispatch(cx, JsValue::from_obj(obj), ev)?;
        }
        Ok(())
    })
}

impl PageSession {
    pub(crate) fn settle_ready_animations(&mut self, events: &mut Events) {
        // A microtask of the cancellations just settled may have canceled another
        // pending effect; its promise waits to be rejected on the next step.
        let mut pending = Vec::new();
        let mut take = |engine: &mut AnimationEngine| {
            let canceled = &engine.canceled_ids;
            let (rejected, due): (Vec<u64>, Vec<u64>) = std::mem::take(&mut engine.pending_ready).into_iter()
                .partition(|id| canceled.contains(id));
            engine.pending_ready = rejected;
            pending.extend(due);
            pending.append(&mut engine.ready_due);
        };
        take(&mut self.host.animations);
        for e in self.host.vt_engines_mut() { take(e); }
        for frame in self.host.frames.by_iframe.values_mut() {
            if frame.active {
                take(&mut frame.render.animations);
            }
        }
        if pending.is_empty() { return; }
        if !pending.iter().any(|id| self.host.web_anim.ready_promises.contains_key(id)) { return; }
        self.host.ensure_layout_for_js();
        if self.js.is_none() { return; }
        self.run_js_task(events, |cx| {
            for id in pending {
                let (owner_frame, ready) = with_host(cx, |_, h| {
                    let owner_frame = match h.anim_owner(id) {
                        AnimOwner::Frame(iframe) => Some(Some(iframe)),
                        _ => None,
                    };
                    let ready = h.web_anim.ready_promises.get(&id).copied()
                        .zip(h.web_anim.anim_to_target.get(&id).map(|&(_, obj)| obj));
                    Ok((owner_frame, ready))
                })?;
                if let Some((cap, obj)) = ready {
                    crate::frames::with_frame(cx, owner_frame, |cx| cap.settle(cx, Ok(JsValue::from_obj(obj))))?;
                }
            }
            Ok(())
        });
    }

    pub(crate) fn settle_web_animations(&mut self, ids: Vec<u64>, canceled: bool, events: &mut Events) {
        if ids.is_empty() || self.js.is_none() { return; }
        self.run_js_task(events, |cx| {
            for id in ids {
                settle_one_in_cx(cx, id, canceled)?;
            }
            Ok(())
        });
        self.after_turn(events);
    }
}
