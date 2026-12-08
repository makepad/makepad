//! Web Animations JS bindings: `Document.prototype.timeline`, `Document/Element.prototype.getAnimations()`,
//! `Element.prototype.animate()`, `Animation`, `CSSAnimation`, `CSSTransition`, `KeyframeEffect`,
//! `DocumentTimeline`, and `AnimationPlaybackEvent`.
use crate::anim_extra::{parse_composite_str, CompositeOp};
use crate::anim_runtime::{AnimKind, JsAnimation, JsKeyframe};
use crate::events_js::{dispatch, idl as event_idl, LiveEvent};
use crate::fetch_js::Capability;
use crate::js_host::{accessor, arg, field, method, prop, with_host, HostClass, WebHost};
use crate::session::{Events, PageSession};
use crate::web_anim_engine::{default_web_spec, keyframe_css_prop, parse_keyframes, parse_timing};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{GcTracer, JsContext, JsValue, NativeCallback, ObjId, ObjectKind};
use makepad_web_css::{AnimationDirection, AnimationFillMode, AnimationIterationCount, AnimationSpec};
use makepad_web_dom::NodeId;
use std::collections::{HashMap, HashSet};

pub(crate) struct EffectRecord {
    pub anim_id: Option<u64>,
    pub target: Option<NodeId>,
    pub pseudo_element: Option<String>,
    pub composite: String,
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
    pub anim_to_effect: HashMap<u64, ObjId>,
    pub effects: HashMap<u64, EffectRecord>,
    pub timeline_obj: Option<ObjId>,
}

impl WebAnimState {
    pub fn trace(&self, tr: &mut GcTracer<'_>) {
        if let Some(tl) = self.timeline_obj { tr.mark_obj(tl); }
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
            self.ready_promises.remove(&anim_id);
            self.finished_caps.remove(&anim_id);
            self.anim_to_effect.remove(&anim_id);
        }
    }

    pub fn finalize_effect(&mut self, id: u64) {
        if let Some(rec) = self.effects.remove(&id) {
            if let Some(aid) = rec.anim_id {
                self.anim_to_effect.remove(&aid);
            }
        }
    }

    pub fn prune_nodes(&mut self, freed: &HashSet<NodeId>) {
        for rec in self.effects.values_mut() {
            if rec.target.is_some_and(|n| freed.contains(&n)) {
                rec.target = None;
            }
        }
    }
}

pub(crate) fn constructor(name: &str) -> Option<NativeCallback> {
    match name {
        "KeyframeEffect" => Some(new_keyframe_effect),
        "Animation" => Some(new_animation),
        "DocumentTimeline" => Some(new_document_timeline),
        "AnimationPlaybackEvent" => Some(new_playback_event),
        _ => None,
    }
}

pub(crate) fn install(vm: &mut Vm, h: &WebHost) {
    let doc = h.protos["Document"];
    accessor(vm, doc, "timeline", Some(doc_timeline), None);
    method(vm, doc, "getAnimations", 0, doc_get_animations);

    let el = h.protos["Element"];
    method(vm, el, "getAnimations", 0, elem_get_animations);
    method(vm, el, "animate", 1, elem_animate);

    let tl = h.protos["DocumentTimeline"];
    accessor(vm, tl, "currentTime", Some(|cx, _, _| with_host(cx, |_, h| Ok(JsValue::number(h.clock.anim_now())))), None);

    let anim = h.protos["Animation"];
    accessor(vm, anim, "id", Some(anim_get_id), Some(anim_set_id));
    accessor(vm, anim, "effect", Some(anim_get_effect), Some(anim_set_effect));
    accessor(vm, anim, "timeline", Some(doc_timeline), Some(|_, _, _| Ok(JsValue::UNDEFINED)));
    accessor(vm, anim, "startTime", Some(anim_get_start_time), Some(anim_set_start_time));
    accessor(vm, anim, "currentTime", Some(anim_get_current_time), Some(anim_set_current_time));
    accessor(vm, anim, "playbackRate", Some(anim_get_playback_rate), Some(anim_set_playback_rate));
    accessor(vm, anim, "playState", Some(anim_get_play_state), None);
    accessor(vm, anim, "replaceState", Some(|cx, _, _| Ok(cx.vm.new_string("active"))), None);
    accessor(vm, anim, "pending", Some(|_, _, _| Ok(JsValue::FALSE)), None);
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
    accessor(vm, anim, "onfinish", Some(|cx, t, _| event_idl(cx, t, "finish", None)), Some(|cx, t, a| event_idl(cx, t, "finish", Some(arg(a, 0)))));
    accessor(vm, anim, "oncancel", Some(|cx, t, _| event_idl(cx, t, "cancel", None)), Some(|cx, t, a| event_idl(cx, t, "cancel", Some(arg(a, 0)))));
    accessor(vm, anim, "onremove", Some(|cx, t, _| event_idl(cx, t, "remove", None)), Some(|cx, t, a| event_idl(cx, t, "remove", Some(arg(a, 0)))));

    let css_anim = h.protos["CSSAnimation"];
    accessor(vm, css_anim, "animationName", Some(css_anim_name), None);

    let css_tr = h.protos["CSSTransition"];
    accessor(vm, css_tr, "transitionProperty", Some(css_tr_prop), None);

    let eff = h.protos["KeyframeEffect"];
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

fn wrap_animation(vm: &mut Vm, h: &mut WebHost, anim_id: u64, kind: AnimKind) -> JsValue {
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
    let val = h.alloc_with_proto(vm, HostClass::EventTargetObj, h.protos[proto_name], target_id, Vec::new());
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
    let Some(snap) = h.animations.snapshot(anim_id, now) else { return JsValue::NULL };
    let eid = h.fresh_id();
    h.web_anim.effects.insert(eid, EffectRecord {
        anim_id: Some(anim_id),
        target: Some(snap.node),
        pseudo_element: snap.target.pseudo().map(str::to_owned),
        composite: "replace".into(),
        keyframes: Vec::new(),
        raw_keyframes: snap.raw_keyframes,
        spec: snap.spec,
    });
    let val = h.alloc_with_proto(vm, HostClass::KeyframeEffect, h.protos["KeyframeEffect"], eid, Vec::new());
    h.web_anim.anim_to_effect.insert(anim_id, val.as_obj().unwrap());
    val
}

// ----- Document / Element entrypoints -----

fn doc_timeline(cx: &mut JsContext, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        if let Some(obj) = h.web_anim.timeline_obj { return Ok(JsValue::from_obj(obj)); }
        let obj = vm.alloc_object(Some(h.protos["DocumentTimeline"]), ObjectKind::Ordinary);
        h.web_anim.timeline_obj = Some(obj);
        Ok(JsValue::from_obj(obj))
    })
}

fn collect_animations_array(vm: &mut Vm, h: &mut WebHost, target: Option<NodeId>, subtree: bool) -> JsValue {
    h.update_animated_styles();
    let now = h.clock.anim_now();
    let ids = h.animations.all_ids(target, subtree, &h.page.dom);
    let mut vals = Vec::with_capacity(ids.len());
    for id in ids {
        if let Some(snap) = h.animations.snapshot(id, now) {
            vals.push(wrap_animation(vm, h, id, snap.kind));
        }
    }
    JsValue::from_obj(vm.new_array(vals))
}

fn doc_get_animations(cx: &mut JsContext, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx, |vm, h| Ok(collect_animations_array(vm, h, None, true)))
}

fn elem_get_animations(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let opt = arg(a, 0);
    let subtree = if opt.is_object() {
        let v = prop(cx, opt, "subtree")?;
        cx.vm.truthy(v)
    } else {
        false
    };
    with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::Node)?;
        Ok(collect_animations_array(vm, h, Some(n), subtree))
    })
}

fn elem_animate(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let node = with_host(cx, |vm, h| h.node(vm, t, HostClass::Node))?;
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
    with_host(cx, |vm, h| {
        let now = h.clock.anim_now();
        let id = h.animations.fresh_id();
        let vp = h.media_ctx();
        let js_anim = JsAnimation {
            id, anim_id_str, node, keyframes, raw_keyframes, spec, composite,
            start_time: Some(now), hold_time: None, playback_rate: 1.0,
            paused: false, canceled: false, finished: false, tracks: Vec::new(), custom_tracks: Vec::new(),
        };
        h.animations.add_js_animation(js_anim, &h.page.dom, &h.base_styles, &h.styles, &h.engine, vp, h.config.max_animations);
        crate::anim_patch::seed_base_styles(h, id);
        h.animations.pending_ready.push(id);
        h.dirty.style = true;
        h.dirty.layout = true;
        h.update_animated_styles();
        Ok(wrap_animation(vm, h, id, AnimKind::WebAnimation))
    })
}

// ----- Constructors -----

fn new_document_timeline(cx: &mut JsContext, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx, |vm, h| Ok(JsValue::from_obj(vm.alloc_object(Some(h.protos["DocumentTimeline"]), ObjectKind::Ordinary))))
}

fn new_playback_event(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let kind = cx.to_string(arg(a, 0))?.to_string();
    let init = arg(a, 1);
    let ct = if init.is_object() { prop(cx, init, "currentTime")? } else { JsValue::NULL };
    let tt = if init.is_object() { prop(cx, init, "timelineTime")? } else { JsValue::NULL };
    with_host(cx, |vm, h| {
        let (_, ev) = h.new_event(vm, "AnimationPlaybackEvent", LiveEvent::new(&kind, false, false, JsValue::NULL));
        let obj = ev.as_obj().unwrap();
        field(vm, obj, "currentTime", if ct.is_undefined() { JsValue::NULL } else { ct });
        field(vm, obj, "timelineTime", if tt.is_undefined() { JsValue::NULL } else { tt });
        Ok(ev)
    })
}

fn new_keyframe_effect(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let target_v = arg(a, 0);
    let target = if target_v.is_nullish() { None } else { Some(with_host(cx, |vm, h| h.node(vm, target_v, HostClass::Node))?) };
    let (keyframes, raw_keyframes) = parse_keyframes(cx, arg(a, 1))?;
    let mut spec = default_web_spec();
    let opt = arg(a, 2);
    parse_timing(cx, opt, &mut spec, None)?;
    let pseudo_element = if opt.is_object() {
        let v = prop(cx, opt, "pseudoElement")?;
        if v.is_nullish() { None } else { Some(cx.to_string(v)?.to_string()) }
    } else { None };
    let composite = if opt.is_object() {
        let v = prop(cx, opt, "composite")?;
        if v.is_undefined() { "replace".into() } else { cx.to_string(v)?.to_string() }
    } else { "replace".into() };
    with_host(cx, |vm, h| {
        let eid = h.fresh_id();
        h.web_anim.effects.insert(eid, EffectRecord {
            anim_id: None, target, pseudo_element, composite, keyframes, raw_keyframes, spec,
        });
        Ok(h.alloc_with_proto(vm, HostClass::KeyframeEffect, h.protos["KeyframeEffect"], eid, Vec::new()))
    })
}

fn new_animation(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let eff_val = arg(a, 0);
    with_host(cx, |vm, h| {
        let id = h.animations.fresh_id();
        let vp = h.media_ctx();
        if let Some(eid) = h.try_id(vm, eff_val, HostClass::KeyframeEffect) {
            if let Some(rec) = h.web_anim.effects.get_mut(&eid) {
                rec.anim_id = Some(id);
                if let Some(node) = rec.target {
                    let composite = parse_composite_str(&rec.composite).unwrap_or(CompositeOp::Replace);
                    let js_anim = JsAnimation {
                        id, anim_id_str: String::new(), node,
                        keyframes: rec.keyframes.clone(), raw_keyframes: rec.raw_keyframes.clone(),
                        spec: rec.spec.clone(), composite, start_time: None, hold_time: None,
                        playback_rate: 1.0, paused: true, canceled: false, finished: false, tracks: Vec::new(), custom_tracks: Vec::new(),
                    };
                    h.animations.add_js_animation(js_anim, &h.page.dom, &h.base_styles, &h.styles, &h.engine, vp, h.config.max_animations);
                    crate::anim_patch::seed_base_styles(h, id);
                    h.dirty.style = true;
                }
                if let Some(eo) = eff_val.as_obj() { h.web_anim.anim_to_effect.insert(id, eo); }
            }
        }
        Ok(wrap_animation(vm, h, id, AnimKind::WebAnimation))
    })
}

// ----- Animation methods & accessors -----

fn anim_get_id(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let id = anim_id_of(vm, h, t)?;
        let s = h.animations.snapshot(id, h.clock.anim_now()).map(|s| s.anim_id_str).unwrap_or_default();
        Ok(vm.new_string(&s))
    })
}

fn anim_set_id(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let s = cx.to_string(arg(a, 0))?.to_string();
    with_host(cx, |vm, h| {
        let id = anim_id_of(vm, h, t)?;
        h.animations.set_anim_id_str(id, s);
        Ok(JsValue::UNDEFINED)
    })
}

fn anim_get_effect(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let id = anim_id_of(vm, h, t)?;
        Ok(wrap_effect_for_anim(vm, h, id))
    })
}

fn anim_set_effect(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let id = anim_id_of(vm, h, t)?;
        let eff = arg(a, 0);
        if let Some(eo) = eff.as_obj() { h.web_anim.anim_to_effect.insert(id, eo); }
        else { h.web_anim.anim_to_effect.remove(&id); }
        Ok(JsValue::UNDEFINED)
    })
}

fn anim_get_start_time(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let id = anim_id_of(vm, h, t)?;
        Ok(h.animations.snapshot(id, h.clock.anim_now()).and_then(|s| s.start_time).map_or(JsValue::NULL, JsValue::number))
    })
}

fn anim_set_start_time(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let v = arg(a, 0);
    let val = if v.is_nullish() { None } else { Some(cx.to_number(v)?) };
    with_host(cx, |vm, h| {
        let id = anim_id_of(vm, h, t)?;
        h.animations.set_start_time(id, val, h.clock.anim_now());
        h.update_animated_styles();
        h.dirty.layout = true;
        Ok(JsValue::UNDEFINED)
    })
}

fn anim_get_current_time(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let id = anim_id_of(vm, h, t)?;
        Ok(h.animations.snapshot(id, h.clock.anim_now()).and_then(|s| s.current_time).map_or(JsValue::NULL, JsValue::number))
    })
}

fn anim_set_current_time(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let v = arg(a, 0);
    let val = if v.is_nullish() { None } else { Some(cx.to_number(v)?) };
    with_host(cx, |vm, h| {
        let id = anim_id_of(vm, h, t)?;
        h.animations.set_current_time(id, val, h.clock.anim_now());
        h.update_animated_styles();
        h.dirty.layout = true;
        Ok(JsValue::UNDEFINED)
    })
}

fn anim_get_playback_rate(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let id = anim_id_of(vm, h, t)?;
        Ok(JsValue::number(h.animations.snapshot(id, h.clock.anim_now()).map_or(1.0, |s| s.playback_rate)))
    })
}

fn anim_set_playback_rate(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let rate = cx.to_number(arg(a, 0))?;
    if !rate.is_finite() { return Err(cx.vm.type_error("Invalid playbackRate")); }
    with_host(cx, |vm, h| {
        let id = anim_id_of(vm, h, t)?;
        h.animations.set_playback_rate(id, rate, h.clock.anim_now());
        h.update_animated_styles();
        h.dirty.layout = true;
        Ok(JsValue::UNDEFINED)
    })
}

fn anim_get_play_state(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let id = anim_id_of(vm, h, t)?;
        let st = h.animations.snapshot(id, h.clock.anim_now()).map_or("idle", |s| s.play_state);
        Ok(vm.new_string(st))
    })
}

fn anim_get_ready(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (id, cached, pending) = with_host(cx, |vm, h| {
        let id = anim_id_of(vm, h, t)?;
        Ok((id, h.web_anim.ready_promises.get(&id).copied(), h.animations.pending_ready.contains(&id)))
    })?;
    if let Some(cap) = cached { return Ok(JsValue::from_obj(cap.promise())); }
    let cap = Capability::new(cx)?;
    if !pending { cap.settle(cx, Ok(t))?; }
    with_host(cx, |_, h| {
        h.web_anim.ready_promises.insert(id, cap);
        Ok(JsValue::from_obj(cap.promise()))
    })
}

fn anim_get_finished(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (id, existing, already_finished) = with_host(cx, |vm, h| {
        let id = anim_id_of(vm, h, t)?;
        let existing = h.web_anim.finished_caps.get(&id).copied();
        let fin = h.animations.snapshot(id, h.clock.anim_now()).is_some_and(|s| s.play_state == "finished");
        Ok((id, existing, fin))
    })?;
    if let Some(cap) = existing { return Ok(JsValue::from_obj(cap.promise())); }
    let cap = Capability::new(cx)?;
    if already_finished { cap.settle(cx, Ok(t))?; }
    with_host(cx, |_, h| { h.web_anim.finished_caps.insert(id, cap); Ok(JsValue::from_obj(cap.promise())) })
}

fn anim_control(cx: &mut JsContext, t: JsValue, action: &str) -> JsResult<JsValue> {
    let (id, outcome, settled_ready) = with_host(cx, |vm, h| {
        let id = anim_id_of(vm, h, t)?;
        let prior = h.animations.snapshot(id, h.clock.anim_now()).map(|s| s.play_state);
        let outcome = h.animations.control(id, action, h.clock.anim_now());
        let mut settled_ready = None;
        if outcome.is_some() {
            if matches!(action, "cancel" | "finish") && h.animations.pending_ready.contains(&id) {
                h.animations.pending_ready.retain(|&pending| pending != id);
                settled_ready = h.web_anim.ready_promises.get(&id).copied();
                if action == "cancel" { h.web_anim.ready_promises.remove(&id); }
            } else if (action == "play" && prior != Some("running") || action == "pause" && prior != Some("paused")
                || action == "reverse") && !h.animations.pending_ready.contains(&id) {
                h.web_anim.ready_promises.remove(&id);
                h.animations.pending_ready.push(id);
            }
        }
        if action == "play" || action == "reverse" {
            h.web_anim.finished_caps.remove(&id);
        }
        h.update_animated_styles();
        h.dirty.layout = true;
        Ok((id, outcome, settled_ready))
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
    with_host(cx, |vm, h| {
        let id = anim_id_of(vm, h, t)?;
        h.update_animated_styles();
        let now = h.clock.anim_now();
        let Some(snap) = h.animations.snapshot(id, now) else { return Ok(JsValue::UNDEFINED) };
        let Some(style) = h.styles.elements.get(&snap.node) else { return Ok(JsValue::UNDEFINED) };
        let props: Vec<String> = snap.raw_keyframes.iter()
            .flat_map(|(_, pairs)| pairs.iter().filter_map(|(k, _)| keyframe_css_prop(k)))
            .collect();
        if !props.is_empty() {
            let mut decls = Vec::new();
            for p in props {
                let v = makepad_web_css::serialize_computed_property(style, None, None, h.viewport, &p);
                if !v.is_empty() { decls.push(format!("{p}: {v}")); }
            }
            if !decls.is_empty() {
                let existing = h.page.dom.get_attr(snap.node, "style").unwrap_or("").to_string();
                let next = if existing.trim().is_empty() { decls.join("; ") } else { format!("{existing}; {}", decls.join("; ")) };
                h.page.dom.set_attr(snap.node, "style", &next);
                h.dirty.style = true;
                h.dirty.layout = true;
            }
        }
        Ok(JsValue::UNDEFINED)
    })
}

fn css_anim_name(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let id = anim_id_of(vm, h, t)?;
        let name = h.animations.snapshot(id, h.clock.anim_now()).map(|s| s.name).unwrap_or_default();
        Ok(vm.new_string(&name))
    })
}

fn css_tr_prop(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let id = anim_id_of(vm, h, t)?;
        let name = h.animations.snapshot(id, h.clock.anim_now()).map(|s| s.name).unwrap_or_default();
        Ok(vm.new_string(&name))
    })
}

// ----- KeyframeEffect methods & accessors -----

fn eff_get_target(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let eid = h.receiver_id(vm, t, HostClass::KeyframeEffect)?;
        Ok(h.web_anim.effects.get(&eid).and_then(|e| e.target).map_or(JsValue::NULL, |n| h.wrap_node(vm, n)))
    })
}

fn eff_set_target(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let eid = h.receiver_id(vm, t, HostClass::KeyframeEffect)?;
        let v = arg(a, 0);
        let n = if v.is_nullish() { None } else { Some(h.node(vm, v, HostClass::Node)?) };
        if let Some(rec) = h.web_anim.effects.get_mut(&eid) { rec.target = n; }
        Ok(JsValue::UNDEFINED)
    })
}

fn eff_get_pseudo(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let eid = h.receiver_id(vm, t, HostClass::KeyframeEffect)?;
        Ok(h.web_anim.effects.get(&eid).and_then(|e| e.pseudo_element.as_deref())
            .map_or(JsValue::NULL, |s| vm.new_string(s)))
    })
}

fn eff_set_pseudo(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let v = arg(a, 0);
    let ps = if v.is_nullish() { None } else { Some(cx.to_string(v)?.to_string()) };
    with_host(cx, |vm, h| {
        let eid = h.receiver_id(vm, t, HostClass::KeyframeEffect)?;
        if let Some(rec) = h.web_anim.effects.get_mut(&eid) { rec.pseudo_element = ps; }
        Ok(JsValue::UNDEFINED)
    })
}

fn eff_get_composite(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let eid = h.receiver_id(vm, t, HostClass::KeyframeEffect)?;
        let s = h.web_anim.effects.get(&eid).map_or("replace", |e| e.composite.as_str()).to_string();
        Ok(vm.new_string(&s))
    })
}

fn eff_set_composite(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let s = cx.to_string(arg(a, 0))?.to_string();
    with_host(cx, |vm, h| {
        let eid = h.receiver_id(vm, t, HostClass::KeyframeEffect)?;
        let aid = h.web_anim.effects.get(&eid).and_then(|e| e.anim_id);
        let op = parse_composite_str(&s).unwrap_or(CompositeOp::Replace);
        if let Some(rec) = h.web_anim.effects.get_mut(&eid) { rec.composite = s; }
        if let Some(id) = aid {
            h.animations.update_js_composite(id, op);
            h.update_animated_styles();
            h.dirty.layout = true;
        }
        Ok(JsValue::UNDEFINED)
    })
}

fn timing_object(vm: &mut Vm, spec: &AnimationSpec, computed: bool, current_time: Option<f64>) -> JsValue {
    let o = vm.new_object();
    field(vm, o, "delay", JsValue::number(spec.delay_ms));
    field(vm, o, "endDelay", JsValue::number(0.0));
    let fill = match spec.fill_mode {
        AnimationFillMode::None => "none",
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
    let easing_v = vm.new_string("linear");
    field(vm, o, "easing", easing_v);
    if computed {
        let active_dur = if iters.is_infinite() && spec.duration_ms > 0.0 { f64::INFINITY } else { iters * spec.duration_ms };
        let end_time = (spec.delay_ms + active_dur).max(0.0);
        field(vm, o, "endTime", JsValue::number(end_time));
        field(vm, o, "activeDuration", JsValue::number(active_dur));
        field(vm, o, "localTime", current_time.map_or(JsValue::NULL, JsValue::number));
        let progress = current_time.and_then(|ct| {
            let elapsed = ct - spec.delay_ms;
            if elapsed < 0.0 || elapsed >= active_dur { None }
            else if spec.duration_ms > 0.0 { Some((elapsed / spec.duration_ms).fract()) } else { Some(1.0) }
        });
        field(vm, o, "progress", progress.map_or(JsValue::NULL, JsValue::number));
    }
    JsValue::from_obj(o)
}

fn eff_get_timing(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let eid = h.receiver_id(vm, t, HostClass::KeyframeEffect)?;
        let now = h.clock.anim_now();
        let spec = h.web_anim.effects.get(&eid)
            .and_then(|e| e.anim_id.and_then(|aid| h.animations.snapshot(aid, now).map(|s| s.spec)).or_else(|| Some(e.spec.clone())))
            .unwrap_or_else(default_web_spec);
        Ok(timing_object(vm, &spec, false, None))
    })
}

fn eff_get_computed_timing(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let eid = h.receiver_id(vm, t, HostClass::KeyframeEffect)?;
        let now = h.clock.anim_now();
        let (spec, ct) = h.web_anim.effects.get(&eid).map(|e| {
            if let Some(snap) = e.anim_id.and_then(|aid| h.animations.snapshot(aid, now)) {
                (snap.spec, snap.current_time)
            } else {
                (e.spec.clone(), None)
            }
        }).unwrap_or_else(|| (default_web_spec(), None));
        Ok(timing_object(vm, &spec, true, ct))
    })
}

fn eff_get_keyframes(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let eid = h.receiver_id(vm, t, HostClass::KeyframeEffect)?;
        let raw = h.web_anim.effects.get(&eid).map(|e| e.raw_keyframes.clone()).unwrap_or_default();
        let len = raw.len();
        let mut items = Vec::with_capacity(len);
        for (i, (off, pairs)) in raw.into_iter().enumerate() {
            let o = vm.new_object();
            let comp = off.unwrap_or(if len <= 1 { 1.0 } else { i as f32 / (len - 1) as f32 });
            field(vm, o, "offset", off.map_or(JsValue::NULL, |x| JsValue::number(f64::from(x))));
            field(vm, o, "computedOffset", JsValue::number(f64::from(comp)));
            for (k, v) in pairs {
                let s = vm.new_string(&v);
                field(vm, o, &k, s);
            }
            items.push(JsValue::from_obj(o));
        }
        Ok(JsValue::from_obj(vm.new_array(items)))
    })
}

fn eff_set_keyframes(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (kfs, raw) = parse_keyframes(cx, arg(a, 0))?;
    with_host(cx, |vm, h| {
        let eid = h.receiver_id(vm, t, HostClass::KeyframeEffect)?;
        let aid = h.web_anim.effects.get(&eid).and_then(|e| e.anim_id);
        if let Some(rec) = h.web_anim.effects.get_mut(&eid) {
            rec.keyframes = kfs.clone();
            rec.raw_keyframes = raw.clone();
        }
        if let Some(id) = aid {
            let vp = h.media_ctx();
            h.animations.update_js_keyframes(id, kfs, raw, &h.page.dom, &h.base_styles, &h.styles, &h.engine, vp);
            h.dirty.style = true;
            h.dirty.layout = true;
            h.update_animated_styles();
        }
        Ok(JsValue::UNDEFINED)
    })
}

fn eff_update_timing(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let eid = with_host(cx, |vm, h| h.receiver_id(vm, t, HostClass::KeyframeEffect))?;
    let mut spec = with_host(cx, |_, h| {
        Ok(h.web_anim.effects.get(&eid).map(|e| e.spec.clone()).unwrap_or_else(default_web_spec))
    })?;
    parse_timing(cx, arg(a, 0), &mut spec, None)?;
    with_host(cx, |_, h| {
        let aid = h.web_anim.effects.get(&eid).and_then(|e| e.anim_id);
        if let Some(rec) = h.web_anim.effects.get_mut(&eid) { rec.spec = spec.clone(); }
        if let Some(id) = aid {
            h.animations.update_js_spec(id, spec);
            h.animations.force_resample();
            h.update_animated_styles();
            h.dirty.layout = true;
        }
        Ok(JsValue::UNDEFINED)
    })
}

// ----- Settling finished / canceled Web Animations -----

fn settle_one_in_cx(cx: &mut JsContext, id: u64, canceled: bool) -> JsResult<()> {
    let (obj, cap, ct, now) = with_host(cx, |_, h| {
        let obj = h.web_anim.anim_to_target.get(&id).map(|&(_, o)| o);
        let cap = h.web_anim.finished_caps.remove(&id);
        let now = h.clock.anim_now();
        let ct = h.animations.snapshot(id, now).and_then(|s| s.current_time);
        Ok((obj, cap, ct, now))
    })?;
    if let Some(cap) = cap {
        let mark = cx.root_mark();
        cap.root(cx);
        let res = if canceled {
            let err = with_host(cx, |vm, h| Ok(h.dom_exception(vm, "AbortError", "The animation was aborted.")))?;
            cap.settle(cx, Err(err))
        } else {
            let v = obj.map_or(JsValue::UNDEFINED, JsValue::from_obj);
            cap.settle(cx, Ok(v))
        };
        cx.root_reset(mark);
        res?;
    }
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
}

impl PageSession {
    pub(crate) fn settle_ready_animations(&mut self, events: &mut Events) {
        if self.host.animations.pending_ready.is_empty() { return; }
        let pending = std::mem::take(&mut self.host.animations.pending_ready);
        if !pending.iter().any(|id| self.host.web_anim.ready_promises.contains_key(id)) { return; }
        self.host.ensure_layout_for_js();
        if self.js.is_none() { return; }
        self.set_fuel(self.config.turn_ops_budget);
        let js = self.js.as_mut().unwrap();
        let result = js.with_context(Some(&mut self.host), |cx| {
            for id in pending {
                let ready = with_host(cx, |_, h| Ok(h.web_anim.ready_promises.get(&id).copied()
                    .zip(h.web_anim.anim_to_target.get(&id).map(|&(_, obj)| obj))))?;
                if let Some((cap, obj)) = ready { cap.settle(cx, Ok(JsValue::from_obj(obj)))?; }
            }
            Ok(())
        });
        self.record_ops();
        if let Err(e) = result { self.report_error(e); }
        self.microtasks(events);
    }

    pub(crate) fn settle_web_animations(&mut self, ids: Vec<u64>, canceled: bool, events: &mut Events) {
        if ids.is_empty() || self.js.is_none() { return; }
        self.set_fuel(self.config.turn_ops_budget);
        let result = self.js.as_mut().unwrap().with_context(Some(&mut self.host), |cx| {
            for id in ids {
                settle_one_in_cx(cx, id, canceled)?;
            }
            Ok(())
        });
        self.record_ops();
        if let Err(e) = result { self.report_error(e); }
        self.microtasks(events);
        self.after_turn(events);
    }
}
