#[path = "anim_runtime_lists.rs"]
mod lists;

use crate::anim_composite::compose_property;
use crate::anim_extra::{
    each_transition_prop, extra_declared_props, interpolate_any, is_continuously_interpolable,
    keyframe_composite, prop_differs_any,
    CompositeOp,
};
use crate::events_js::EventInit;
use crate::session::{Events, PageSession};
use crate::tree_build::Styles;
use crate::anim_custom_interp::{apply_kf_custom_props, push_custom_stops, sample_custom_tracks, CustomTrack};
use crate::web_anim_engine::{ recompute_animated_custom_vars, AnimTarget};
use makepad_web_css::{
    eval_timing, keyframe_timing_function, AnimationDirection, AnimationFillMode,
    AnimationIterationCount, AnimationPlayState, AnimationSpec, ComputedStyle, Declaration,
    Display, PropId, StyleEngine, TimingFunction, TransitionSpec, ViewportCtx,
};
use makepad_web_dom::{Dom, NodeId};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AnimEventKind {
    TransitionRun,
    TransitionStart,
    TransitionEnd,
    TransitionCancel,
    AnimationStart,
    AnimationIteration,
    AnimationEnd,
    AnimationCancel,
}
use AnimEventKind::*;
impl AnimEventKind {
    fn name(self) -> &'static str {
        match self {
            TransitionRun => "transitionrun",
            TransitionStart => "transitionstart",
            TransitionEnd => "transitionend",
            TransitionCancel => "transitioncancel",
            AnimationStart => "animationstart",
            AnimationEnd => "animationend",
            AnimationIteration => "animationiteration",
            AnimationCancel => "animationcancel",
        }
    }
}
#[derive(Clone, Debug)]
pub(crate) struct PendingAnimEvent {
    pub target: AnimTarget,
    pub node: NodeId,
    pub kind: AnimEventKind,
    pub name: String,
    pub elapsed_secs: f64,
}
type Queue = VecDeque<PendingAnimEvent>;
fn enqueue(q: &mut Queue, node: NodeId, target: AnimTarget, kind: AnimEventKind, name: &str, elapsed: f64) {
    if q.len() < 512 {
        q.push_back(PendingAnimEvent { node, target, kind, name: name.into(), elapsed_secs: elapsed / 1000. });
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AnimKind {
    CssAnimation,
    CssTransition,
    WebAnimation,
}

#[derive(Clone)]
pub(crate) struct JsKeyframe {
    pub offset: Option<f32>,
    pub decls: Vec<Declaration>,
    pub timing: Option<TimingFunction>,
    pub composite: Option<CompositeOp>,
}

pub(crate) struct AnimSnapshot {
    pub target: AnimTarget,
    pub kind: AnimKind,
    pub node: NodeId,
    pub name: String,
    pub anim_id_str: String,
    pub start_time: Option<f64>,
    pub current_time: Option<f64>,
    pub playback_rate: f64,
    pub play_state: &'static str,
    pub spec: AnimationSpec,
    pub raw_keyframes: Vec<(Option<f32>, Vec<(String, String)>)>,
}

pub(crate) struct ActiveTransition {
    pub target: AnimTarget,
    pub id: u64,
    pub anim_id_str: String,
    pub node: NodeId,
    pub prop: PropId,
    from: ComputedStyle,
    to: ComputedStyle,
    reversing_start: ComputedStyle,
    pub start: f64,
    pub duration: f64,
    factor: f64,
    pub timing: TimingFunction,
    started: bool,
    pub delay: f64,
    pub playback_rate: f64,
    pub hold_time: Option<f64>,
    pub paused: bool,
    pub canceled: bool,
}
// PageClock originates in Duration. Recover its nanosecond resolution after
// subtracting floating-point timestamps so an exact boundary stays exact.
fn elapsed_ms(now: f64, start: f64) -> f64 {
    ((now - start) * 1_000_000.).round() / 1_000_000.
}
impl ActiveTransition {
    pub fn current_time(&self, now: f64) -> f64 {
        if let Some(h) = self.hold_time {
            h
        } else {
            elapsed_ms(now, self.start - self.delay) * self.playback_rate
        }
    }
    fn progress(&self, now: f64) -> f32 {
        let elapsed = self.current_time(now) - self.delay;
        if elapsed < 0. {
            0.
        } else if self.duration == 0. {
            1.
        } else {
            (elapsed / self.duration).clamp(0., 1.) as f32
        }
    }
    fn cancel(&self, q: &mut Queue, now: f64) {
        enqueue(q, self.node, self.target, TransitionCancel, self.prop.name(), elapsed_ms(now, self.start).clamp(0., self.duration));
    }
}
struct Stop {
    offset: f32,
    style: Arc<ComputedStyle>,
    timing: Option<TimingFunction>,
    composite: Option<CompositeOp>,
}
pub(crate) struct Track {
    pub property: PropId,
    stops: Vec<Stop>,
}
pub(crate) struct ActiveAnimation {
    pub target: AnimTarget,
    pub id: u64,
    pub anim_id_str: String,
    pub node: NodeId,
    pub spec: AnimationSpec,
    pub spec_override: bool,
    pub composite: CompositeOp,
    pub start: f64,
    pub paused_at: Option<f64>,
    pub hold_time: Option<f64>,
    pub playback_rate: f64,
    pub canceled: bool,
    started: bool,
    pub finished: bool,
    last_iteration: f64,
    pub tracks: Vec<Track>,
    pub custom_tracks: Vec<CustomTrack>,
}

pub(crate) struct JsAnimation {
    pub id: u64,
    pub anim_id_str: String,
    pub node: NodeId,
    pub keyframes: Vec<JsKeyframe>,
    pub raw_keyframes: Vec<(Option<f32>, Vec<(String, String)>)>,
    pub spec: AnimationSpec,
    pub composite: CompositeOp,
    pub start_time: Option<f64>,
    pub hold_time: Option<f64>,
    pub playback_rate: f64,
    pub paused: bool,
    pub canceled: bool,
    pub finished: bool,
    pub tracks: Vec<Track>,
    pub custom_tracks: Vec<CustomTrack>,
}

fn tracks(
    dom: &Dom,
    node: NodeId,
    engine: &StyleEngine,
    spec: &AnimationSpec,
    base: &ComputedStyle,
    parent: Option<&ComputedStyle>,
    vp: ViewportCtx,
) -> Option<(Vec<Track>, Vec<CustomTrack>)> {
    let rule = engine.keyframes(&spec.name)?;
    // Merge equal offsets in declaration order before selecting per-property endpoints.
    let mut groups = Vec::new();
    for frame in &rule.keyframes {
        for &offset in &frame.offsets {
            groups.push((offset, &frame.declarations));
        }
    }
    groups.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut tracks: Vec<Track> = vec![];
    let mut custom_tracks: Vec<CustomTrack> = vec![];
    let mut i = 0;
    while i < groups.len() {
        let offset = groups[i].0;
        let mut decls = vec![];
        while i < groups.len() && groups[i].0 == offset {
            decls.extend_from_slice(groups[i].1);
            i += 1;
        }
        if let Some(resolved) = crate::cssom_runtime::resolve_tree_counting_decls(dom, node, &decls) {
            decls = resolved;
        }
        let timing = keyframe_timing_function(&decls, base);
        let composite = keyframe_composite(&decls);
        let kf_custom = apply_kf_custom_props(base, &decls);
        let effective_base = kf_custom.as_ref().map_or(base, |(b, _)| b);
        let (style, mut props) = engine.compute_keyframe_style(effective_base, parent, &decls, vp);
        for extra in extra_declared_props(&decls, effective_base) {
            if !props.contains(&extra) { props.push(extra); }
        }
        let style = Arc::new(style);
        for prop in props {
            let idx = tracks.iter().position(|t| t.property == prop).unwrap_or_else(|| {
                tracks.push(Track { property: prop, stops: vec![] });
                tracks.len() - 1
            });
            tracks[idx].stops.push(Stop { offset, style: style.clone(), timing, composite });
        }
        if let Some((_, resolved)) = kf_custom {
            push_custom_stops(&mut custom_tracks, offset, resolved, timing, &style, engine);
        }
    }
    Some((tracks, custom_tracks))
}
pub(crate) fn js_tracks(
    dom: &Dom,
    node: NodeId,
    engine: &StyleEngine,
    keyframes: &[JsKeyframe],
    base: &ComputedStyle,
    parent: Option<&ComputedStyle>,
    vp: ViewportCtx,
) -> (Vec<Track>, Vec<CustomTrack>) {
    if keyframes.is_empty() { return (Vec::new(), Vec::new()); }
    let len = keyframes.len();
    let mut offsets: Vec<Option<f32>> = keyframes.iter().map(|k| k.offset).collect();
    if len == 1 {
        offsets[0].get_or_insert(1.0);
    } else {
        offsets[0].get_or_insert(0.0);
        offsets[len - 1].get_or_insert(1.0);
        let mut last_idx = 0usize;
        for i in 1..len {
            if let Some(hi) = offsets[i] {
                let lo = offsets[last_idx].unwrap_or(0.0);
                let span = (i - last_idx) as f32;
                for j in (last_idx + 1)..i {
                    offsets[j] = Some(lo + (hi - lo) * ((j - last_idx) as f32 / span));
                }
                last_idx = i;
            }
        }
    }
    let mut tracks: Vec<Track> = Vec::new();
    let mut custom_tracks: Vec<CustomTrack> = Vec::new();
    for (kf, off) in keyframes.iter().zip(offsets) {
        let offset = off.unwrap_or(1.0).clamp(0.0, 1.0);
        let resolved_tc = crate::cssom_runtime::resolve_tree_counting_decls(dom, node, &kf.decls);
        let decls = resolved_tc.as_deref().unwrap_or(&kf.decls);
        let kf_custom = apply_kf_custom_props(base, decls);
        let effective_base = kf_custom.as_ref().map_or(base, |(b, _)| b);
        let (style, mut props) = engine.compute_keyframe_style(effective_base, parent, decls, vp);
        for extra in extra_declared_props(decls, effective_base) {
            if !props.contains(&extra) { props.push(extra); }
        }
        let style = Arc::new(style);
        for prop in props {
            let idx = tracks.iter().position(|t| t.property == prop).unwrap_or_else(|| {
                tracks.push(Track { property: prop, stops: vec![] });
                tracks.len() - 1
            });
            tracks[idx].stops.push(Stop { offset, style: style.clone(), timing: kf.timing, composite: kf.composite });
        }
        if let Some((_, resolved)) = kf_custom {
            push_custom_stops(&mut custom_tracks, offset, resolved, kf.timing, &style, engine);
        }
    }
    for t in &mut tracks { t.stops.sort_by(|a, b| a.offset.total_cmp(&b.offset)); }
    for t in &mut custom_tracks { t.stops.sort_by(|a, b| a.offset.total_cmp(&b.offset)); }
    (tracks, custom_tracks)
}

fn apply_tracks(
    spec: &AnimationSpec, effect_composite: CompositeOp, tracks: &[Track],
    position: SamplePosition, out: &mut ComputedStyle,
) {
    let SamplePosition { value, before_flag, .. } = position;
    for track in tracks {
        let idx = track.stops.partition_point(|stop| stop.offset <= value);
        let left = idx.checked_sub(1).map(|i| &track.stops[i]);
        let right = track.stops.get(idx);
        let low = left.map_or(0., |s| s.offset);
        let high = right.map_or(1., |s| s.offset);
        let timing = left.and_then(|s| s.timing).unwrap_or(spec.timing);
        let (right, progress) = if high == low {
            (left, 0.)
        } else {
            (right, eval_timing(timing, (value - low) / (high - low), before_flag))
        };
        let lop = left.map(|s| s.composite.unwrap_or(effect_composite));
        let rop = right.map(|s| s.composite.unwrap_or(effect_composite));
        let needs_underlying = left.is_none() || right.is_none()
            || lop != Some(CompositeOp::Replace) || rop != Some(CompositeOp::Replace);
        if needs_underlying {
            let underlying = out.clone();
            let eff_l = left.map_or_else(
                || underlying.clone(),
                |s| compose_property(track.property, &underlying, &s.style, s.composite.unwrap_or(effect_composite)),
            );
            let eff_r = right.map_or_else(
                || underlying.clone(),
                |s| compose_property(track.property, &underlying, &s.style, s.composite.unwrap_or(effect_composite)),
            );
            interpolate_any(track.property, &eff_l, &eff_r, progress, out);
        } else {
            interpolate_any(track.property, &left.unwrap().style, &right.unwrap().style, progress, out);
        }
    }
}

#[derive(Clone, Copy)]
struct SamplePosition {
    iteration: f64,
    value: f32,
    before_flag: bool,
    in_effect: bool,
}

fn sample_position(spec: &AnimationSpec, elapsed: f64, total: f64) -> SamplePosition {
    let before = elapsed < 0.;
    let after = elapsed >= total;
    let mut cycles = if spec.duration_ms > 0. { elapsed.clamp(0., total) / spec.duration_ms } else { 0. };
    if after {
        if let AnimationIterationCount::Finite(n) = spec.iteration_count {
            cycles = n.into();
        }
    }
    let mut iteration = cycles.floor();
    let mut value = cycles.fract() as f32;
    if after && cycles > 0. && value == 0. {
        iteration -= 1.;
        value = 1.;
    }
    let reverse = match spec.direction {
        AnimationDirection::Normal => false,
        AnimationDirection::Reverse => true,
        AnimationDirection::Alternate => iteration % 2. == 1.,
        AnimationDirection::AlternateReverse => iteration % 2. == 0.,
    };
    if reverse {
        value = 1. - value;
    }
    let in_effect = (!before || matches!(spec.fill_mode, AnimationFillMode::Backwards | AnimationFillMode::Both))
        && (!after || matches!(spec.fill_mode, AnimationFillMode::Forwards | AnimationFillMode::Both));
    SamplePosition { iteration, value, before_flag: before && !reverse || after && reverse, in_effect }
}

impl JsAnimation {
    pub fn current_time(&self, now: f64) -> Option<f64> {
        if self.canceled { return None; }
        if let Some(h) = self.hold_time {
            Some(h)
        } else {
            self.start_time.map(|s| elapsed_ms(now, s) * self.playback_rate)
        }
    }
    pub fn duration(&self) -> f64 {
        match self.spec.iteration_count {
            AnimationIterationCount::Finite(n) => f64::from(n) * self.spec.duration_ms,
            AnimationIterationCount::Infinite if self.spec.duration_ms > 0. => f64::INFINITY,
            _ => 0.,
        }
    }
    pub fn end_time(&self) -> f64 {
        (self.spec.delay_ms + self.duration()).max(0.0)
    }
    fn sample(&mut self, now: f64, out: &mut ComputedStyle) -> (bool, bool) {
        let Some(ct) = self.current_time(now) else { return (false, false) };
        let total = self.duration();
        let end = self.end_time();
        let was_finished = self.finished;
        if self.playback_rate > 0.0 && ct >= end && !self.paused {
            self.hold_time = Some(end);
            self.finished = true;
        } else if self.playback_rate < 0.0 && ct <= 0.0 && !self.paused {
            self.hold_time = Some(0.0);
            self.finished = true;
        } else {
            self.finished = false;
        }
        let eff_ct = self.hold_time.unwrap_or(ct);
        let elapsed = eff_ct - self.spec.delay_ms;
        let position = sample_position(&self.spec, elapsed, total);
        if position.in_effect { apply_tracks(&self.spec, self.composite, &self.tracks, position, out); }
        (position.in_effect, self.finished && !was_finished)
    }
}

impl ActiveAnimation {
    pub fn current_time(&self, now: f64) -> f64 {
        if let Some(h) = self.hold_time {
            h
        } else {
            elapsed_ms(self.paused_at.unwrap_or(now), self.start) * self.playback_rate
        }
    }
    fn elapsed(&self, now: f64) -> f64 {
        self.current_time(now) - self.spec.delay_ms
    }
    pub fn duration(&self) -> f64 {
        match self.spec.iteration_count {
            AnimationIterationCount::Finite(n) => f64::from(n) * self.spec.duration_ms,
            AnimationIterationCount::Infinite if self.spec.duration_ms > 0. => f64::INFINITY,
            _ => 0.,
        }
    }
    fn cancel(&self, q: &mut Queue, now: f64) {
        if !self.finished {
            enqueue(q, self.node, self.target, AnimationCancel, &self.spec.name, self.elapsed(now).clamp(0., self.duration()));
        }
    }
    fn sample(&mut self, now: f64, out: &mut ComputedStyle, q: &mut Queue) -> bool {
        if self.canceled { return false; }
        let elapsed = self.elapsed(now);
        let total = self.duration();
        let before = elapsed < 0.;
        let after = elapsed >= total;
        let position = sample_position(&self.spec, elapsed, total);
        let iteration = position.iteration;
        let skipped = total > 0. && -self.spec.delay_ms >= total;
        if !before && !self.started {
            if !skipped {
                enqueue(q, self.node, self.target, AnimationStart, &self.spec.name, (-self.spec.delay_ms).clamp(0., total));
            }
            self.started = true;
            self.last_iteration = if self.spec.duration_ms > 0. {
                ((-self.spec.delay_ms).max(0.) / self.spec.duration_ms).floor()
            } else {
                0.
            };
        }
        // Every crossed boundary has one event, bounded even when the clock jumps billions of iterations.
        let mut boundary = self.last_iteration + 1.;
        while boundary <= iteration && boundary * self.spec.duration_ms < total && q.len() < 512 {
            enqueue(q, self.node, self.target, AnimationIteration, &self.spec.name, boundary * self.spec.duration_ms);
            boundary += 1.;
        }
        self.last_iteration = iteration;
        if after && !self.finished && !skipped {
            enqueue(q, self.node, self.target, AnimationEnd, &self.spec.name, total);
        }
        self.finished = after;
        if position.in_effect { apply_tracks(&self.spec, self.composite, &self.tracks, position, out); }
        position.in_effect
    }
}

#[derive(Default)]
pub(crate) struct AnimationEngine {
    next_id: u64,
    pub transitions: Vec<ActiveTransition>,
    pub animations: Vec<ActiveAnimation>,
    pub js_animations: Vec<JsAnimation>,
    pub last_sampled_ms: Option<f64>,
    pub animated_nodes: HashSet<NodeId>,
    pub pending_events: Queue,
    pseudo_base: HashMap<(NodeId, AnimTarget), ComputedStyle>,
    pub pending_ready: Vec<u64>,
    pub newly_finished: Vec<u64>,
}
impl AnimationEngine {
    pub fn fresh_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }
    pub fn has_effects(&self) -> bool {
        !self.transitions.is_empty() || !self.animations.is_empty() || self.js_animations.iter().any(|a| !a.canceled)
    }

    pub fn has_active(&self) -> bool {
        !self.pending_ready.is_empty() || self.transitions.iter().any(|t| !t.canceled && !t.paused && t.playback_rate != 0.0)
            || self.animations.iter().any(|a| !a.canceled && !a.finished && a.paused_at.is_none() && a.playback_rate != 0.0)
            || self.js_animations.iter().any(|a| !a.canceled && !a.finished && !a.paused && a.playback_rate != 0.0)
    }
    pub fn needs_sample(&self, now: f64) -> bool {
        self.last_sampled_ms.is_none() || self.last_sampled_ms != Some(now) && self.has_active()
    }
    pub fn force_resample(&mut self) {
        self.last_sampled_ms = None;
    }
    pub fn animated_props_for(&self, node: NodeId) -> Vec<&'static str> {
        if !self.animated_nodes.contains(&node) {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut push = |p: PropId| {
            let name = p.name();
            if !out.contains(&name) {
                out.push(name);
            }
        };
        for a in &self.animations {
            if !a.canceled && a.target == AnimTarget::Element && a.node == node {
                for t in &a.tracks { push(t.property); }
            }
        }
        for t in &self.transitions {
            if !t.canceled && t.target == AnimTarget::Element && t.node == node { push(t.prop); }
        }
        for a in &self.js_animations {
            if !a.canceled && a.node == node {
                for t in &a.tracks { push(t.property); }
            }
        }
        out
    }
    pub fn prune_nodes(&mut self, freed: &HashSet<NodeId>) {
        self.transitions.retain(|t| !freed.contains(&t.node));
        self.animations.retain(|a| !freed.contains(&a.node));
        self.js_animations.retain(|a| !freed.contains(&a.node));
        self.animated_nodes.retain(|n| !freed.contains(n));
        self.pending_events.retain(|e| !freed.contains(&e.node));
        self.pseudo_base.retain(|&(n, _), _| !freed.contains(&n));
    }
    pub fn reconcile(
        &mut self,
        dom: &Dom,
        old: &Styles,
        new: &Styles,
        current: &Styles,
        engine: &StyleEngine,
        shadow_engines: &HashMap<NodeId, StyleEngine>,
        vp: ViewportCtx,
        now: f64,
        allow_transitions: bool,
        limit: usize,
    ) {
        let old_pseudos = std::mem::take(&mut self.pseudo_base);
        let mut prev_t: HashMap<_, _> = self.transitions.drain(..).map(|t| ((t.node, t.target, t.prop), t)).collect();
        let mut prev_a: HashMap<(NodeId, AnimTarget, String), Vec<ActiveAnimation>> = HashMap::new();
        for a in self.animations.drain(..) {
            prev_a.entry((a.node, a.target, a.spec.name.clone())).or_default().push(a);
        }
        let mut nodes = Vec::new();
        for target in [AnimTarget::Element, AnimTarget::Before, AnimTarget::After] {
            for (&node, style) in target.styles(new) {
                if style.box_style.anim.is_some() {
                    nodes.push((node, target, style));
                }
            }
        }
        nodes.sort_unstable_by_key(|&(node, target, _)| (node.0, target));
        for (node, target, base) in nodes {
            let shown = target.styles(current).get(&node);
            let prior = if target == AnimTarget::Element { old.elements.get(&node) }
                else { old_pseudos.get(&(node, target)).or(shown) };
            if base.box_style.display == Display::None && !shown.is_some_and(|s| s.box_style.display != Display::None)
                && !prior.is_some_and(|s| s.box_style.display != Display::None) { continue; }
            let anim = base.box_style.anim.as_ref().unwrap();
            let parent = if target == AnimTarget::Element { dom.parent(node).and_then(|n| new.elements.get(&n)) }
                else { new.elements.get(&node) };
            if base.box_style.display != Display::None {
                let mut active = Vec::new();
                let resolved_anims = anim.resolved_animations();
                for (layer_idx, spec) in resolved_anims.into_iter().enumerate().rev() {
                    if active.len() + self.animations.len() + self.transitions.len() >= limit {
                        break;
                    }
                    let root = dom.subtree_root(node);
                    let node_engine = if dom.shadow_host(root).is_some() { shadow_engines.get(&root).unwrap_or(engine) } else { engine };
                    let Some((tracks, custom_tracks)) = tracks(dom, node, node_engine, &spec, base, parent, vp) else { continue };
                    let composite = lists::composition(anim, layer_idx);
                    let old = prev_a.get_mut(&(node, target, spec.name.clone())).and_then(Vec::pop);
                    let mut a = old.unwrap_or_else(|| {
                        self.next_id += 1;
                        self.pending_ready.push(self.next_id);
                        ActiveAnimation {
                            target,
                            id: self.next_id, anim_id_str: String::new(), node, start: now,
                            paused_at: None, hold_time: None, playback_rate: 1.0, canceled: false,
                            started: false, finished: false, last_iteration: 0., spec: spec.clone(),
                            spec_override: false, composite, tracks: vec![], custom_tracks: vec![],
                        }
                    });
                    if spec.play_state == AnimationPlayState::Paused {
                        a.paused_at.get_or_insert(now);
                    } else if let Some(pause) = a.paused_at.take() {
                        if a.hold_time.is_none() { a.start += now - pause; }
                    }
                    if !a.spec_override {
                        a.spec = spec;
                    }
                    a.composite = composite;
                    a.tracks = tracks;
                    a.custom_tracks = custom_tracks;
                    active.push(a);
                }
                self.animations.extend(active.into_iter().rev());
            }
            let (Some(prior), Some(shown)) = (prior, shown) else { continue };
            if !allow_transitions || (prior.box_style.display == Display::None && shown.box_style.display == Display::None) {
                continue;
            }
            let specs = anim.resolved_transitions();
            // While display itself transitions to none, the element still
            // generates a box and its other transitioning properties stay live.
            let exits_with_display = base.box_style.display == Display::None
                && specs.iter().enumerate().rev().find(|(_, s)| s.property.matches(PropId::Display))
                    .is_some_and(|(i, s)| lists::allows_discrete(anim, i)
                        && s.duration_ms + s.delay_ms > 0.);
            let mut next_transitions = Vec::new();
            each_transition_prop(|prop| {
                let Some((spec_idx, spec)) = specs.iter().enumerate().rev().find(|(_, s)| s.property.matches(prop)) else {
                    return;
                };
                let allow_discrete = lists::allows_discrete(anim, spec_idx);
                if base.box_style.display == Display::None && !exits_with_display {
                    return;
                }
                let old_t = prev_t.remove(&(node, target, prop));
                if let Some(tr) = old_t.as_ref() {
                    if !prop_differs_any(prop, &tr.to, base) {
                        if self.animations.len() + self.transitions.len() + next_transitions.len() < limit {
                            next_transitions.push(old_t.unwrap());
                        }
                        return;
                    }
                    tr.cancel(&mut self.pending_events, now);
                }
                if self.animations.len() + self.transitions.len() + next_transitions.len() >= limit
                    || spec.duration_ms + spec.delay_ms <= 0.
                    || !prop_differs_any(prop, prior, base)
                    || !prop_differs_any(prop, shown, base)
                    || (!allow_discrete && !is_continuously_interpolable(prop, prior, base))
                {
                    return;
                }
                next_transitions.push(self.make_transition(node, target, prop, shown, base, old_t, spec, now));
            });
            self.transitions.extend(next_transitions);
        }
        for (node, target) in self.animations.iter().map(|a| (a.node, a.target))
            .chain(self.transitions.iter().map(|t| (t.node, t.target))) {
            if target != AnimTarget::Element {
                self.pseudo_base.entry((node, target)).or_insert_with(|| target.styles(new)[&node].clone());
            }
        }
        for t in prev_t.into_values() {
            t.cancel(&mut self.pending_events, now);
        }
        for a in prev_a.into_values().flatten() {
            a.cancel(&mut self.pending_events, now);
        }
        for a in &mut self.js_animations {
            if a.canceled { continue; }
            if let Some(base) = new.elements.get(&a.node) {
                let parent = dom.parent(a.node).and_then(|n| new.elements.get(&n));
                let (tracks, custom_tracks) = js_tracks(dom, a.node, engine, &a.keyframes, base, parent, vp);
                a.tracks = tracks;
                a.custom_tracks = custom_tracks;
            }
        }
        self.last_sampled_ms = None;
    }
    fn make_transition(
        &mut self,
        node: NodeId,
        target: AnimTarget,
        prop: PropId,
        shown: &ComputedStyle,
        base: &ComputedStyle,
        old: Option<ActiveTransition>,
        spec: &TransitionSpec,
        now: f64,
    ) -> ActiveTransition {
        let reversed = old.filter(|t| !prop_differs_any(prop, &t.reversing_start, base));
        let (factor, reversing_start) = reversed.map_or_else(
            || (1., shown.clone()),
            |t| {
                let progress = f64::from(eval_timing(t.timing, t.progress(now), false));
                ((progress * t.factor).clamp(0.0001, 1.), t.to)
            },
        );
        let delay = if spec.delay_ms < 0. { spec.delay_ms * factor } else { spec.delay_ms };
        let duration = spec.duration_ms * factor;
        enqueue(&mut self.pending_events, node, target, TransitionRun, prop.name(), (-delay).clamp(0., duration));
        self.next_id += 1;
        self.pending_ready.push(self.next_id);
        ActiveTransition {
            target, id: self.next_id,
            anim_id_str: String::new(),
            node,
            prop,
            from: shown.clone(),
            to: base.clone(),
            reversing_start,
            start: now + delay,
            duration,
            factor,
            timing: spec.timing,
            started: false,
            delay,
            playback_rate: 1.0,
            hold_time: None,
            paused: false,
            canceled: false,
        }
    }

    pub fn sample(
        &mut self,
        dom: &Dom,
        base: &Styles,
        out: &mut Styles,
        engine: &StyleEngine,
        vp: ViewportCtx,
        now: f64,
    ) -> bool {
        self.last_sampled_ms = Some(now);
        let mut changed = false;
        for node in self.animated_nodes.drain() {
            if let Some(style) = base.elements.get(&node) {
                out.elements.insert(node, style.clone());
                changed = true;
            }
        }
        for (&(node, target), style) in &self.pseudo_base {
            if let Some(shown) = target.styles_mut(out).get_mut(&node) {
                *shown = style.clone();
            }
        }
        let mut inherited = HashSet::new();
        let mut own = HashSet::new();
        let mut lh_nodes = HashSet::new();
        // Cascade custom properties first, so that re-cascading a descendant
        // cannot overwrite its independent transition or additive effect.
        let mut changed_custom = HashMap::new();
        let css = self.animations.iter().filter(|a| !a.canceled && !a.custom_tracks.is_empty())
            .map(|a| (a.node, a.target, &a.custom_tracks, &a.spec, a.elapsed(now), a.duration()));
        let js = self.js_animations.iter().filter(|a| !a.custom_tracks.is_empty()).filter_map(|a| {
            let ct = a.current_time(now)?;
            Some((a.node, AnimTarget::Element, &a.custom_tracks, &a.spec, ct - a.spec.delay_ms, a.duration()))
        });
        for (node, target, tracks, spec, elapsed, total) in css.chain(js) {
            let position = sample_position(spec, elapsed, total);
            if !position.in_effect { continue; }
            let Some(style) = target.styles_mut(out).get_mut(&node) else { continue };
            let overrides = sample_custom_tracks(spec, tracks, position.value, position.before_flag, style);
            if target == AnimTarget::Element && !overrides.is_empty() {
                changed_custom.entry(node).or_insert_with(Vec::new).extend(overrides);
            }
        }
        if !changed_custom.is_empty() {
            recompute_animated_custom_vars(dom, out, engine, vp, changed_custom, &mut self.animated_nodes);
        }
        for a in &mut self.animations {
            let Some(o) = a.target.styles_mut(out).get_mut(&a.node) else { continue };
            let was_fin = a.finished;
            let applied = a.sample(now, o, &mut self.pending_events);
            if applied {
                changed = true;
                self.animated_nodes.insert(a.node);
            }
            if applied && a.target == AnimTarget::Element {
                for t in &a.tracks {
                    if matches!(t.property, PropId::Color | PropId::FontSize) {
                        own.insert((a.node, t.property));
                        inherited.insert((a.node, t.property));
                    }
                }
            }
            if a.finished && !was_fin { self.newly_finished.push(a.id); }
        }
        self.transitions.retain_mut(|t| {
            if t.canceled { return false; }
            let Some(o) = t.target.styles_mut(out).get_mut(&t.node) else { return false };
            let progress = t.progress(now);
            let elapsed = t.current_time(now) - t.delay;
            if elapsed >= 0. && !t.started {
                enqueue(
                    &mut self.pending_events,
                    t.node, t.target,
                    TransitionStart,
                    t.prop.name(),
                    (-t.delay).clamp(0., t.duration),
                );
                t.started = true;
            }
            changed = true;
            self.animated_nodes.insert(t.node);
            if t.target == AnimTarget::Element && matches!(t.prop, PropId::Color | PropId::FontSize) {
                own.insert((t.node, t.prop));
                inherited.insert((t.node, t.prop));
            } else if t.target == AnimTarget::Element && t.prop == PropId::LineHeight {
                lh_nodes.insert(t.node);
            }
            let p = eval_timing(t.timing, progress, elapsed < 0.);
            if !crate::anim_interp::nonfinite_length(t.prop, &t.from, &t.to, p, true, o) {
                interpolate_any(t.prop, &t.from, &t.to, p, o);
            }
            if progress >= 1. && !t.paused && t.playback_rate > 0.0 {
                enqueue(&mut self.pending_events, t.node, t.target, TransitionEnd, t.prop.name(), t.duration);
                self.newly_finished.push(t.id);
                false
            } else {
                true
            }
        });
        for a in &mut self.js_animations {
            let Some(o) = out.elements.get_mut(&a.node) else { continue };
            let (applied, just_finished) = a.sample(now, o);
            if just_finished { self.newly_finished.push(a.id); }
            if applied {
                changed = true;
                self.animated_nodes.insert(a.node);
                for t in &a.tracks {
                    if matches!(t.property, PropId::Color | PropId::FontSize) {
                        own.insert((a.node, t.property));
                        inherited.insert((a.node, t.property));
                    }
                }
            }
        }
        if !lh_nodes.is_empty() {
            crate::web_anim_engine::recompute_animated_line_height(dom, out, engine, vp, &lh_nodes, &mut self.animated_nodes);
        }
        let mut stack: Vec<_> = inherited.into_iter().collect();
        while let Some((parent, prop)) = stack.pop() {
            if prop == PropId::Color {
                crate::web_anim_engine::refresh_currentcolor(out.elements.get_mut(&parent).unwrap(), engine, vp);
            }
            let inherited = out.elements[&parent].inherited.clone();
            for n in dom.children(parent) {
                if own.contains(&(n, prop)) {
                    continue;
                }
                let Some(s) = out.elements.get_mut(&n) else { continue };
                match prop {
                    PropId::Color if s.box_style.inherits_color => {
                        let child = Arc::make_mut(&mut s.inherited);
                        child.color = inherited.color;
                        if let Some(ext) = child.ext.as_mut() {
                            Arc::make_mut(ext).color_css = inherited.ext.as_ref().and_then(|e| e.color_css.clone());
                        }
                    }
                    PropId::FontSize if s.box_style.inherits_font_size => {
                        Arc::make_mut(&mut s.inherited).font_size = inherited.font_size
                    }
                    _ => continue,
                }
                self.animated_nodes.insert(n);
                stack.push((n, prop));
            }
        }
        changed
    }

    pub fn add_js_animation(
        &mut self,
        mut anim: JsAnimation,
        dom: &Dom,
        base_styles: &Styles,
        engine: &StyleEngine,
        vp: ViewportCtx,
        limit: usize,
    ) -> u64 {
        if let Some(base) = base_styles.elements.get(&anim.node) {
            let parent = dom.parent(anim.node).and_then(|n| base_styles.elements.get(&n));
            let (tracks, custom_tracks) = js_tracks(dom, anim.node, engine, &anim.keyframes, base, parent, vp);
            anim.tracks = tracks;
            anim.custom_tracks = custom_tracks;
        }
        let id = anim.id;
        if self.animations.len() + self.transitions.len() + self.js_animations.len() < limit {
            self.js_animations.push(anim);
        }
        self.last_sampled_ms = None;
        id
    }
}

impl PageSession {
    pub(crate) fn step_animations(&mut self, events: &mut Events) {
        self.host.update_animated_styles();
        self.settle_ready_animations(events);
        let finished_ids = std::mem::take(&mut self.host.animations.newly_finished);
        if !finished_ids.is_empty() {
            self.settle_web_animations(finished_ids, false, events);
        }
        let doc = self.document;
        let queue = std::mem::take(&mut self.host.animations.pending_events);
        for e in queue {
            let (class, key) = match e.kind {
                TransitionRun | TransitionStart | TransitionEnd | TransitionCancel => {
                    ("TransitionEvent", "propertyName")
                }
                _ => ("AnimationEvent", "animationName"),
            };
            self.fire(
                Some(e.node),
                e.kind.name(),
                class,
                true,
                false,
                EventInit {
                    strings: &[(key, &e.name), ("pseudoElement", e.target.pseudo().unwrap_or(""))],
                    numbers: &[("elapsedTime", e.elapsed_secs)],
                    ..Default::default()
                },
                events,
            );
            if self.document != doc {
                break;
            }
        }
    }
}
