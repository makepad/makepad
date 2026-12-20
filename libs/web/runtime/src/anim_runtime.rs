#![forbid(unsafe_code)]
#[path = "anim_runtime_lists.rs"]
mod lists;
pub(crate) use lists::allows_discrete;
#[path = "anim_timing.rs"]
mod timing;
#[path = "anim_lifecycle.rs"]
mod lifecycle;
pub(crate) use lifecycle::{Keyframes, ReplacementEffect, SpecFields, TransitionKeyframes};
pub(crate) use timing::{interval, AnimEventKind, SamplePosition};
use timing::{crossings, elapsed_ms, enqueue, sample_position, Edge, Phase, Queue};
use AnimEventKind::*;

use crate::anim_composite::compose_property;
use crate::anim_transform3d::{declared_functions, sampled_text, Functions};
use crate::anim_extra::{
    each_matching_transition, extend_keyframe_props, interpolate_any, is_continuously_interpolable,
    keyframe_composite, prop_differs_any,
    CompositeOp, Progress,
};
use crate::dom_adapter::DomElement;
use crate::paint_worklet_css::parse_inline_style;
use crate::tree_build::Styles;
use crate::anim_custom_interp::{apply_kf_custom_props, push_custom_stops,  recompute_animated_custom_vars_tainted,
    sample_custom_tracks, sample_custom_transitions, CustomEnds, CustomTrack};
use crate::web_anim_engine::{ marker_property, recompute_animated_custom_vars, AnimTarget, MARKER_ANIMATION};
use makepad_web_css::cssom::listed_longhands;
use makepad_web_css::{
    eval_timing, keyframe_timing_function, AnimProps, AnimationIterationCount, AnimationPlayState, AnimationSpec, ComputedStyle, Declaration,
    declared_longhands, serialize_computed_property, tokenize, ContainerScope, Display, FastSet, LineHeight, PropId, ShadowStyleCtx, StyleEngine, TimingFunction, Token, TransitionSpec,
    PseudoElement, ViewportCtx,
};
use makepad_web_dom::{Dom, NodeId};
use makepad_web_types::display_list::{CompositorAnimTrack, TimelineBinding};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AnimKind {
    CssAnimation,
    CssTransition,
    WebAnimation,
}

/// Work left for the site. Boundary times are absolute on the page clock,
/// even across intervening input.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum FrameDemand {
    Idle,
    Frame,
    Boundary(f64),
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

/// The property a transition runs on.
#[derive(Clone)]
pub(crate) enum Subject {
    Css(PropId),
    Custom(Arc<CustomEnds>),
}

/// The values and timing a new transition starts with.
pub(crate) struct TransitionEnds {
    pub from: ComputedStyle,
    pub to: ComputedStyle,
    pub reversing_start: ComputedStyle,
    pub factor: f64,
    pub duration: f64,
    pub delay: f64,
    pub timing: TimingFunction,
}

/// The element an effect shows on.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum EffectTarget {
    /// The one whose style started it.
    Owner,
    /// The one script set as its `target`.
    Element(NodeId),
    /// None: script cleared its `target`.
    Nothing,
}
impl EffectTarget {
    fn of(self, owner: NodeId) -> Option<NodeId> {
        match self {
            Self::Owner => Some(owner),
            Self::Element(node) => Some(node),
            Self::Nothing => None,
        }
    }
}

#[derive(Clone)]
pub(crate) struct ActiveTransition {
    pub target: AnimTarget,
    pub id: u64,
    pub anim_id_str: String,
    /// The element whose style started it, which its events go to.
    pub node: NodeId,
    pub effect_target: EffectTarget,
    pub subject: Subject,
    pub(crate) from: ComputedStyle,
    pub(crate) to: ComputedStyle,
    reversing_start: ComputedStyle,
    pub start: f64,
    pub duration: f64,
    factor: f64,
    pub timing: TimingFunction,
    /// The phase its events have told of.
    phase: Phase,
    /// The phase of the last sample.
    sampled: Phase,
    /// The style change event that started it, for composite ordering.
    pub generation: u64,
    /// Keyframes a script set in place of the `from` and `to` styles.
    pub keyframes: Option<TransitionKeyframes>,
    pub delay: f64,
    pub playback_rate: f64,
    pub hold_time: Option<f64>,
    pub paused: bool,
    pub canceled: bool,
}
impl ActiveTransition {
    pub(crate) fn shown_on(&self) -> Option<NodeId> { self.effect_target.of(self.node) }
    /// The longhand it runs on; `None` for a custom property.
    pub(crate) fn prop(&self) -> Option<PropId> {
        match self.subject {
            Subject::Css(prop) => Some(prop),
            Subject::Custom(_) => None,
        }
    }
    pub(crate) fn name(&self) -> &str {
        match &self.subject {
            Subject::Css(prop) => prop.name(),
            Subject::Custom(ends) => &ends.name,
        }
    }
    pub fn current_time(&self, now: f64) -> f64 {
        if let Some(h) = self.hold_time {
            h
        } else {
            elapsed_ms(now, self.start - self.delay) * self.playback_rate
        }
    }
    pub(crate) fn progress(&self, now: f64) -> f32 {
        let elapsed = self.current_time(now) - self.delay;
        if elapsed < 0. {
            0.
        } else if self.duration == 0. {
            1.
        } else {
            (elapsed / self.duration).clamp(0., 1.) as f32
        }
    }
    /// Writes a longhand's current value; custom properties cascade through `sample_custom_transitions`.
    fn apply(&self, now: f64, out: &mut ComputedStyle) {
        let Subject::Css(prop) = self.subject else { return };
        let p = eval_timing(self.timing, self.progress(now), self.current_time(now) - self.delay < 0.);
        if let Some(keyframes) = &self.keyframes {
            keyframes.apply(p, out);
        } else {
            interpolate_any(prop, &self.from, &self.to, Progress::Transition(p), out);
        }
    }
    pub(crate) fn cancel(&mut self, q: &mut Queue, now: f64) {
        let elapsed = (self.current_time(now) - self.delay).clamp(0., self.duration);
        self.sampled = Phase::Idle;
        self.enter(Phase::Idle, q, elapsed);
    }
    /// Queues the events between the phase they last told of and the sampled one.
    fn settle(&mut self, q: &mut Queue) {
        self.enter(self.sampled, q, 0.);
    }
    fn enter(&mut self, phase: Phase, q: &mut Queue, canceled_at: f64) {
        if self.phase == Phase::Idle && phase != Phase::Idle {
            enqueue(q, self.node, self.target, self.id, TransitionRun, self.name(), (-self.delay).clamp(0., self.duration), f64::NEG_INFINITY);
        }
        for &(edge, at_end) in crossings(self.phase, phase) {
            let interval = if at_end { self.duration } else { (-self.delay).clamp(0., self.duration) };
            let (kind, elapsed) = match edge {
                Edge::Start => (TransitionStart, interval),
                Edge::End => (TransitionEnd, interval),
                Edge::Cancel => (TransitionCancel, canceled_at),
            };
            enqueue(q, self.node, self.target, self.id, kind, self.name(), elapsed, f64::NEG_INFINITY);
        }
        self.phase = phase;
    }
}
struct Stop {
    offset: f32,
    style: Arc<ComputedStyle>,
    timing: Option<TimingFunction>,
    composite: Option<CompositeOp>,
    /// The functions a `transform` keyframe was written with, for script.
    functions: Option<Functions>,
}
pub(crate) struct Track {
    pub property: PropId,
    /// Parent used to resolve the stops, absent if they can also read the
    /// element's sibling position.
    pub local_parent: Option<NodeId>,
    stops: Vec<Stop>,
}

impl Track {
    pub(crate) fn local_to(tracks: &[Self], parent: NodeId) -> bool {
        !tracks.is_empty() && tracks.iter().all(|t|
            t.local_parent == Some(parent) && matches!(t.property, PropId::Opacity | PropId::Transform))
    }
}
/// A keyframe of an `@keyframes` rule: its offset, and the easing and composite operation it sets.
#[derive(Clone, Copy, PartialEq)]
pub(crate) struct Frame {
    pub offset: f32,
    pub timing: Option<TimingFunction>,
    pub composite: Option<CompositeOp>,
}
pub(crate) struct ActiveAnimation {
    pub target: AnimTarget,
    pub id: u64,
    pub anim_id_str: String,
    /// The element whose style names it, which its events go to.
    pub node: NodeId,
    pub effect_target: EffectTarget,
    /// The style's animation; its `timing` eases between keyframes that set none.
    pub spec: AnimationSpec,
    /// The easing of the whole effect, which only a script sets.
    pub effect_easing: TimingFunction,
    /// Timing fields a script set, which style no longer changes.
    pub spec_override: SpecFields,
    /// `play()`, `pause()` and friends override `animation-play-state`.
    pub play_state_override: bool,
    /// Keyframes a script set in place of the `@keyframes` rule.
    pub kf_override: Option<Vec<JsKeyframe>>,
    pub composite: CompositeOp,
    pub start: f64,
    pub paused_at: Option<f64>,
    pub hold_time: Option<f64>,
    pub playback_rate: f64,
    pub canceled: bool,
    /// The phase and iteration its events have told of.
    phase: Phase,
    last_iteration: f64,
    /// The phase and iteration of the last sample.
    sampled: (Phase, f64),
    pub finished: bool,
    pub tracks: Vec<Track>,
    pub custom_tracks: Vec<CustomTrack>,
    /// The keyframes of the rule, also those that set nothing to animate.
    pub frames: Vec<Frame>,
    /// The order script played it in since its element stopped naming it; 0 while it does.
    pub free: u64,
}

pub(crate) struct JsAnimation {
    pub id: u64,
    pub anim_id_str: String,
    pub node: NodeId,
    /// Whether script cleared the effect's `target`; it shows nowhere then.
    pub untargeted: bool,
    pub keyframes: Vec<JsKeyframe>,
    pub raw_keyframes: Vec<(Option<f32>, Vec<(String, String)>)>,
    /// The effect's timing; its `timing` eases the whole effect.
    pub spec: AnimationSpec,
    pub composite: CompositeOp,
    /// `iterationComposite`: `Accumulate` builds each iteration on the previous one.
    pub iteration_composite: CompositeOp,
    pub start_time: Option<f64>,
    pub hold_time: Option<f64>,
    pub playback_rate: f64,
    pub paused: bool,
    pub canceled: bool,
    pub finished: bool,
    pub tracks: Vec<Track>,
    pub custom_tracks: Vec<CustomTrack>,
}

impl JsAnimation {
    fn running(&self) -> bool {
        !self.canceled && !self.finished && !self.paused && self.playback_rate != 0.
    }

    /// Whether the effect's `pseudoElement` is `::marker`, not the element itself.
    fn on_marker(&self) -> bool {
        self.spec.name == MARKER_ANIMATION
    }

    /// Recomputes the tracks against the style of the box the effect targets.
    fn set_tracks(&mut self, dom: &Dom, engine: &StyleEngine, base: &ComputedStyle, parent: Option<&ComputedStyle>, vp: ViewportCtx) {
        (self.tracks, self.custom_tracks) = js_tracks(dom, self.node, engine, &self.keyframes, base, parent, vp);
        if self.on_marker() {
            keep_marker_tracks(&mut self.tracks, &mut self.custom_tracks);
        }
    }

    /// Only layout can refresh a transform that changes overflow or a containing block.
    pub(crate) fn refreshed_tracks(
        &self, dom: &Dom, engine: &StyleEngine, base: &ComputedStyle, parent: &ComputedStyle, vp: ViewportCtx, lays_out: bool,
    ) -> Option<Vec<Track>> {
        let p = dom.parent(self.node)?;
        let local = |tracks: &[Track]| Track::local_to(tracks, p)
            && (lays_out || matches!(tracks, [t] if t.property == PropId::Opacity));
        if self.untargeted || self.on_marker() || !self.custom_tracks.is_empty() || !local(&self.tracks) {
            return None;
        }
        let (tracks, custom) = js_tracks(dom, self.node, engine, &self.keyframes, base, Some(parent), vp);
        (custom.is_empty() && local(&tracks)).then_some(tracks)
    }
}

/// The boxes CSS animations and transitions run on.
const TARGETS: [AnimTarget; 4] = [AnimTarget::Element, AnimTarget::Marker, AnimTarget::Before, AnimTarget::After];

/// Drops the tracks of properties a `::marker` does not take; custom properties do not apply to it.
fn keep_marker_tracks(tracks: &mut Vec<Track>, custom_tracks: &mut Vec<CustomTrack>) {
    tracks.retain(|t| marker_property(t.property.name()));
    custom_tracks.clear();
}

/// The style a `::marker` without rules of its own draws with: the list item's inherited values.
fn unstyled_marker(item: &ComputedStyle) -> ComputedStyle {
    ComputedStyle {
        inherited: item.inherited.clone(),
        box_style: Default::default(),
        custom_properties: item.custom_properties.clone(),
    }
}

/// Adds the keyframe `stop`, whose `decls` set `props`, to the track of each of them.
fn push_stops(tracks: &mut Vec<Track>, props: Vec<PropId>, decls: &[Declaration], stop: Stop) {
    for prop in props {
        let idx = tracks.iter().position(|t| t.property == prop).unwrap_or_else(|| {
            tracks.push(Track { property: prop, local_parent: None, stops: vec![] });
            tracks.len() - 1
        });
        let functions = if prop == PropId::Transform { declared_functions(decls) } else { None };
        tracks[idx].stops.push(Stop { style: stop.style.clone(), functions, ..stop });
    }
}

/// Keyframes use sibling position both for tree-counting functions and
/// for the per-element random seed. Either may arrive through a variable.
fn resolve_stop_position(
    dom: &Dom, node: NodeId, base: &ComputedStyle, decls: &[Declaration], local_parent: &mut Option<NodeId>,
) -> Option<Vec<Declaration>> {
    if base.custom_properties.has_sibling_fn_value() {
        *local_parent = None;
    }
    if !decls.iter().any(|d| makepad_web_css::tree_count::needs_element(&d.value)) { return None; }
    *local_parent = None;
    crate::cssom_runtime::resolve_tree_counting_decls(dom, node, decls)
}

fn tracks(
    dom: &Dom,
    node: NodeId,
    engine: &StyleEngine,
    spec: &AnimationSpec,
    base: &ComputedStyle,
    parent: Option<&ComputedStyle>,
    vp: ViewportCtx,
) -> Option<(Vec<Track>, Vec<CustomTrack>, Vec<Frame>)> {
    let rule = engine.keyframes(&spec.name)?;
    // Merge equal offsets in declaration order before selecting per-property endpoints.
    let mut groups = Vec::new();
    for frame in &rule.keyframes {
        for &offset in &frame.offsets {
            let set = Frame { offset, timing: keyframe_easing(&frame.declarations, base), composite: keyframe_composite(&frame.declarations) };
            groups.push((set, &frame.declarations));
        }
    }
    groups.sort_by(|a, b| a.0.offset.total_cmp(&b.0.offset));
    let mut tracks: Vec<Track> = vec![];
    let mut custom_tracks: Vec<CustomTrack> = vec![];
    let mut local_parent = dom.parent(node);
    for group in groups.chunk_by(|a, b| a.0.offset == b.0.offset) {
        let offset = group[0].0.offset;
        let mut decls = vec![];
        for (_, declarations) in group {
            decls.extend_from_slice(declarations);
        }
        if let Some(resolved) = resolve_stop_position(dom, node, base, &decls, &mut local_parent) {
            decls = resolved;
        }
        crate::anim_custom_interp::resolve_keyframe_revert(dom, node, engine, parent, vp, &mut decls);
        if let Some(resolved) = crate::anim_custom_interp::resolve_keyframe_keywords(engine, parent, &decls) {
            decls = resolved;
        }
        let kf_custom = apply_kf_custom_props(dom, node, base, &decls);
        let effective_base = kf_custom.as_ref().map_or(base, |(b, _)| b);
        let compute = |decls: &[Declaration]| {
            let (style, mut props) = engine.compute_keyframe_style(effective_base, parent, decls, vp);
            extend_keyframe_props(&mut props, decls, effective_base);
            (style, props)
        };
        let (style, mut props) = compute(&decls);
        let style = Arc::new(style);
        let mut push = |set: Frame, props| push_stops(&mut tracks, props, &decls,
            Stop { offset, style: style.clone(), timing: set.timing, composite: set.composite, functions: None });
        if group.iter().all(|(set, _)| *set == group[0].0) {
            push(group[0].0, props);
        } else {
            // A property eases and composes as the last keyframe that declares it says.
            let mut declared: Vec<Vec<PropId>> = vec![];
            for (_, declarations) in group.iter().rev() {
                let (mine, rest) = std::mem::take(&mut props).into_iter().partition({
                    let set = compute(declarations).1;
                    move |p| set.contains(p)
                });
                declared.push(mine);
                props = rest;
            }
            for ((set, _), mine) in group.iter().zip(declared.into_iter().rev()) {
                push(*set, mine);
            }
        }
        if let Some((_, resolved)) = kf_custom {
            let set = group.iter().rev().find(|(_, d)| d.iter().any(|d| d.name.starts_with("--"))).unwrap_or(&group[0]).0;
            push_custom_stops(&mut custom_tracks, offset, resolved, set.timing, set.composite, &style, engine);
        }
    }
    for track in &mut tracks { track.local_parent = local_parent; }
    Some((tracks, custom_tracks, groups.into_iter().map(|(set, _)| set).collect()))
}

/// Recomputes the keyframes of `a` against `base`, keeping them when their rule is gone; `false`
/// when the box it runs on has no style there.
fn resolve_animation(
    a: &mut ActiveAnimation, dom: &Dom, base: &Styles, engine: &StyleEngine, shadow_engines: &crate::shadow_engines::ShadowEngines, vp: ViewportCtx,
) -> bool {
    let (owner, target) = (a.node, a.target);
    let Some(node) = a.shown_on() else { return true };
    let Some(style) = target.styles(base).get(&node) else { return node != owner };
    let parent_node = if target == AnimTarget::Element { dom.parent(node) } else { Some(node) };
    let parent = parent_node.and_then(|n| base.elements.get(&n));
    if let Some(keyframes) = &a.kf_override {
        (a.tracks, a.custom_tracks) = js_tracks(dom, node, engine, keyframes, style, parent, vp);
    } else {
        let node_engine = keyframes_engine(dom, owner, &a.spec.name, engine, shadow_engines,
            || names_animation(dom, owner, target, &a.spec.name, engine, base, vp));
        if let Some(resolved) = tracks(dom, node, node_engine, &a.spec, style, parent, vp) {
            (a.tracks, a.custom_tracks, a.frames) = resolved;
        }
    }
    if target == AnimTarget::Marker {
        keep_marker_tracks(&mut a.tracks, &mut a.custom_tracks);
    }
    true
}

/// The easing a keyframe sets. One that `var()` supplies counts as unset in every browser.
fn keyframe_easing(decls: &[Declaration], base: &ComputedStyle) -> Option<TimingFunction> {
    let set = decls.iter().rev().find(|d| !d.important && d.name.ends_with("animation-timing-function"))?;
    let substituted = set.value.iter().any(|t| matches!(t, Token::Function(f) if f.eq_ignore_ascii_case("var")));
    if substituted { None } else { keyframe_timing_function(std::slice::from_ref(set), base) }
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
    let mut local_parent = dom.parent(node);
    for (kf, off) in keyframes.iter().zip(offsets) {
        let offset = off.unwrap_or(1.0).clamp(0.0, 1.0);
        let resolved_tc = resolve_stop_position(dom, node, base, &kf.decls, &mut local_parent);
        let decls = resolved_tc.as_deref().unwrap_or(&kf.decls);
        let keywords = crate::anim_custom_interp::resolve_keyframe_keywords(engine, parent, decls);
        let decls = keywords.as_deref().unwrap_or(decls);
        let kf_custom = apply_kf_custom_props(dom, node, base, decls);
        let effective_base = kf_custom.as_ref().map_or(base, |(b, _)| b);
        let (style, mut props) = engine.compute_keyframe_style(effective_base, parent, decls, vp);
        extend_keyframe_props(&mut props, decls, effective_base);
        let style = Arc::new(style);
        push_stops(&mut tracks, props, decls, Stop { offset, style: style.clone(), timing: kf.timing, composite: kf.composite, functions: None });
        if let Some((_, resolved)) = kf_custom {
            push_custom_stops(&mut custom_tracks, offset, resolved, kf.timing, kf.composite, &style, engine);
        }
    }
    for t in &mut tracks {
        t.local_parent = local_parent;
        t.stops.sort_by(|a, b| a.offset.total_cmp(&b.offset));
    }
    for t in &mut custom_tracks { t.stops.sort_by(|a, b| a.offset.total_cmp(&b.offset)); }
    (tracks, custom_tracks)
}

/// Writes the value of every track at `position`; `easing` runs between keyframes that set none.
fn apply_tracks(
    easing: TimingFunction, effect_composite: CompositeOp, tracks: &[Track],
    position: SamplePosition, out: &mut ComputedStyle,
) {
    let SamplePosition { value, before_flag, .. } = position;
    for track in tracks {
        let (left, right) = interval(&track.stops, |s| s.offset, value);
        let low = left.map_or(0., |s| s.offset);
        let high = right.map_or(1., |s| s.offset);
        let timing = left.and_then(|s| s.timing).unwrap_or(easing);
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
            interpolate_any(track.property, &eff_l, &eff_r, Progress::Keyframe(progress), out);
        } else {
            interpolate_any(track.property, &left.unwrap().style, &right.unwrap().style, Progress::Keyframe(progress), out);
        }
        if track.property == PropId::Opacity { out.box_style.fx_mut().animated_opacity = true; }
    }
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
    /// Where the effect is at `now`, before the sample there settles whether it finished.
    fn position(&self, now: f64) -> Option<SamplePosition> {
        let time = self.current_time(now)?;
        let time = if self.paused || self.playback_rate == 0.0 { time }
            else if self.playback_rate > 0.0 { time.min(self.end_time()) }
            else { time.max(0.0) };
        Some(sample_position(&self.spec, time - self.spec.delay_ms, self.duration()).eased(self.spec.timing))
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
        if position.in_effect {
            apply_tracks(TimingFunction::Linear, self.composite, &self.tracks, position.eased(self.spec.timing), out);
        }
        (position.in_effect, self.finished && !was_finished)
    }
}

impl ActiveAnimation {
    fn running(&self) -> bool {
        !self.canceled && !self.finished && self.paused_at.is_none() && self.playback_rate != 0.
    }

    /// Next start, iteration or finish, measured from the last sample so a
    /// boundary crossed during a long script is due immediately.
    fn next_boundary(&self) -> f64 {
        let (phase, iteration) = self.sampled;
        if self.playback_rate > 0. {
            let edge = if phase == Phase::Before { 0. }
                else if self.free != 0 { self.duration() }
                else { ((iteration + 1.) * self.spec.duration_ms).min(self.duration()) };
            return self.scheduled_at(edge);
        }
        // Backwards, the lower edge still belongs to this iteration. Wake
        // one page-clock tick beyond it, or exactly at playback completion.
        let edge = match phase {
            Phase::After => self.duration(),
            Phase::Active => iteration * self.spec.duration_ms,
            _ => return self.start,
        };
        (self.start + (edge + self.spec.delay_ms) / self.playback_rate + 0.000001).min(self.start)
    }

    pub(crate) fn shown_on(&self) -> Option<NodeId> { self.effect_target.of(self.node) }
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
    /// The easing between keyframes that set none: `animation-timing-function`, which does not
    /// reach keyframes a script put in place.
    fn keyframe_easing(&self) -> TimingFunction {
        if self.kf_override.is_some() { TimingFunction::Linear } else { self.spec.timing }
    }
    pub fn duration(&self) -> f64 {
        match self.spec.iteration_count {
            AnimationIterationCount::Finite(n) => f64::from(n) * self.spec.duration_ms,
            AnimationIterationCount::Infinite if self.spec.duration_ms > 0. => f64::INFINITY,
            _ => 0.,
        }
    }
    /// The timeline time the animation reaches `elapsed` ms of its active time.
    fn scheduled_at(&self, elapsed: f64) -> f64 {
        let rate = if self.playback_rate == 0. { 1. } else { self.playback_rate.abs() };
        self.start + (self.spec.delay_ms + elapsed) / rate
    }

    /// Whether nothing is left in the direction it plays in.
    fn is_over(&self, now: f64) -> bool {
        if self.playback_rate < 0. { self.current_time(now) <= 0. } else { self.elapsed(now) >= self.duration() }
    }
    fn cancel(&mut self, q: &mut Queue, now: f64) {
        let elapsed = self.elapsed(now).clamp(0., self.duration());
        self.sampled.0 = Phase::Idle;
        self.enter(Phase::Idle, q, elapsed, now);
    }
    /// Queues the events between the phase and iteration they last told of and the sampled ones.
    fn settle(&mut self, q: &mut Queue, now: f64) {
        let (phase, iteration) = self.sampled;
        if (self.phase, phase) == (Phase::Active, Phase::Active) && iteration != self.last_iteration {
            // One event for however many iterations went by, at the boundary it came to this one through.
            let boundary = if iteration > self.last_iteration { iteration } else { iteration + 1. } * self.spec.duration_ms;
            self.tell(q, AnimationIteration, boundary, self.scheduled_at(boundary));
        }
        // A negative delay that skips the whole animation fires nothing.
        if self.phase == Phase::Idle && self.duration() > 0. && -self.spec.delay_ms >= self.duration() {
            self.phase = phase;
        } else {
            self.enter(phase, q, 0., now);
        }
        self.last_iteration = iteration;
    }
    fn enter(&mut self, phase: Phase, q: &mut Queue, canceled_at: f64, now: f64) {
        let total = self.duration();
        for &(edge, at_end) in crossings(self.phase, phase) {
            let interval = if at_end { total } else { (-self.spec.delay_ms).clamp(0., total) };
            let (kind, elapsed) = match edge {
                Edge::Start => (AnimationStart, interval),
                Edge::End => (AnimationEnd, interval),
                Edge::Cancel => (AnimationCancel, canceled_at),
            };
            let at = if edge == Edge::Cancel { now } else { self.scheduled_at(elapsed) };
            self.tell(q, kind, elapsed, at);
        }
        self.phase = phase;
    }
    /// Queues an event, unless the animation has no owning element to fire it at (CSS Animations 2 §4.1).
    fn tell(&self, q: &mut Queue, kind: AnimEventKind, elapsed: f64, at: f64) {
        if self.free == 0 { enqueue(q, self.node, self.target, self.id, kind, &self.spec.name, elapsed, at); }
    }
    fn phase_moved(&self) -> bool { self.sampled != (self.phase, self.last_iteration) }
    fn sample(&mut self, now: f64, out: &mut ComputedStyle, q: &mut Queue) -> bool {
        if self.canceled {
            self.cancel(q, now);
            return false;
        }
        let elapsed = self.elapsed(now);
        let total = self.duration();
        let before = elapsed < 0.;
        let after = elapsed >= total;
        let position = sample_position(&self.spec, elapsed, total);
        self.sampled = (if before { Phase::Before } else if after { Phase::After } else { Phase::Active }, position.iteration);
        self.finished = self.is_over(now);
        if position.in_effect {
            apply_tracks(self.keyframe_easing(), self.composite, &self.tracks, position.eased(self.effect_easing), out);
        }
        position.in_effect
    }
}

/// True when an element's `prop` matches its parent's both before and after a change and
/// it inherits it. While the parent transitions `prop`, the element's after-change style
/// takes the parent's animated value, so it starts no transition of its own (CSS
/// Transitions 1 §3). A non-inherited property that matches inherits only when the cascade
/// says `inherit` (`declared`); otherwise it was set and keeps its own transition.
/// `child` and `parent` are (before, after) pairs.
pub(crate) fn inherits_value(prop: PropId, child: (&ComputedStyle, &ComputedStyle), parent: (&ComputedStyle, &ComputedStyle),
    declared: impl FnOnce() -> bool) -> bool {
    !prop_differs_any(prop, child.0, parent.0) && !prop_differs_any(prop, child.1, parent.1)
        && (prop.is_inherited() || declared())
}

/// Whether other values of an element resolve against `p`: an effect on it cascades the element
/// and what is below it anew.
fn basis(p: PropId) -> bool {
    matches!(p, PropId::FontSize | PropId::LineHeight | PropId::ColorScheme | PropId::AccentColor)
}

/// Whether the sample hands an animated `p` down to the elements that inherit it.
fn passes_on(p: PropId) -> bool {
    matches!(p, PropId::Color | PropId::FontSize) || p.is_inherited() && !basis(p)
}

/// Whether a declaration or an attribute of `node` itself sets `prop`. Costs one cascade
/// collection. The rules of shadow trees, which `engine` does not have, count as setting nothing.
fn declares(dom: &Dom, node: NodeId, prop: PropId, engine: &StyleEngine, vp: ViewportCtx) -> bool {
    if dom.get_attr(node, prop.name()).is_some() { return true; }
    if dom.shadow_host(dom.subtree_root(node)).is_some() { return false; }
    let inline = dom.get_attr(node, "style").map(parse_inline_style).unwrap_or_default();
    let shadow = ShadowStyleCtx { parts: &[], host_engine: None, slotted_engine: None };
    let (inline, rules) = engine.inspect_matched_rules(DomElement::scoped(dom, node), &inline, vp, None, shadow, ContainerScope::EMPTY);
    inline.iter().chain(rules.iter().flat_map(|r| &r.declarations))
        .filter(|d| !["inherit", "unset"].iter().any(|word| d.value.eq_ignore_ascii_case(word)))
        .any(|d| d.name == prop.name() || match listed_longhands(&d.name) {
            Some(mut names) => names.any(|name| name == prop.name()),
            None => declared_longhands(&format!("{}: initial", d.name)).iter().any(|name| name == prop.name()),
        })
}

/// The longhands whose winning declaration for `node` is `inherit`. Costs one cascade
/// collection, so callers ask only for an element that may be following its parent.
pub(crate) fn declared_inherit(dom: &Dom, node: NodeId, engine: &StyleEngine, shadow_engines: &crate::shadow_engines::ShadowEngines,
    vp: ViewportCtx) -> HashSet<String> {
    let root = dom.subtree_root(node);
    let engine = if dom.shadow_host(root).is_some() { shadow_engines.get(&root).unwrap_or(engine) } else { engine };
    let inline = dom.get_attr(node, "style").map(parse_inline_style).unwrap_or_default();
    let shadow = ShadowStyleCtx { parts: &[], host_engine: None, slotted_engine: None };
    let (inline, rules) = engine.inspect_matched_rules(DomElement::scoped(dom, node), &inline, vp, None, shadow, ContainerScope::EMPTY);
    inline.into_iter().chain(rules.into_iter().flat_map(|r| r.declarations))
        .filter(|d| !d.overridden && d.value.eq_ignore_ascii_case("inherit"))
        .map(|d| d.name)
        .collect()
}

/// A border side or decoration whose computed color is `currentcolor` on both sides of a
/// style change did not change, whatever the text color it resolves to did (CSS Color 4 §10).
pub(crate) fn stays_current_color(prop: PropId, a: &ComputedStyle, b: &ComputedStyle) -> bool {
    let (a, b) = (&a.box_style.paint, &b.box_style.paint);
    let side = match prop {
        PropId::BorderTopColor => 1, PropId::BorderRightColor => 2,
        PropId::BorderBottomColor => 4, PropId::BorderLeftColor => 8,
        PropId::OutlineColor => return a.outline_color_current && b.outline_color_current,
        PropId::TextDecorationColor => return a.text_decoration_color.is_none() && b.text_decoration_color.is_none(),
        _ => return false,
    };
    a.border_color_current & b.border_color_current & side != 0
}

/// Whether any of these transitions can follow an ancestor's `font-size` through `em`.
pub(crate) fn transitions_beyond_font_size(specs: &[TransitionSpec]) -> bool {
    specs.iter().any(|s| s.duration_ms + s.delay_ms > 0.
        && !matches!(s.property, makepad_web_css::TransitionProp::Property(PropId::FontSize)))
}

/// The after-change style of an element below `top`, whose `font-size` is transitioning,
/// cascaded from the size `top` shows now: an `em` value that only follows that size
/// starts no transition of its own (CSS Transitions 1 §3).
fn under_font_of(
    dom: &Dom, node: NodeId, top: NodeId, new: &Styles, current: &Styles, engine: &StyleEngine, vp: ViewportCtx,
) -> Option<ComputedStyle> {
    // The re-cascade uses the document's style engine, which shadow trees do not.
    if dom.shadow_host(dom.subtree_root(node)).is_some() {
        return None;
    }
    let size = current.elements.get(&top)?.inherited.font_size;
    let mut path: Vec<_> = std::iter::once(node).chain(dom.ancestors(node).take_while(|&n| n != top)).collect();
    path.push(top);
    let mut style: Option<ComputedStyle> = None;
    for &n in path.iter().rev() {
        let mut inline = dom.get_attr(n, "style").map(parse_inline_style).unwrap_or_default();
        if n == top {
            inline.push(Declaration { raw: None, name: "font-size".into(), value: tokenize(&format!("{size}px")), important: true });
        }
        let parent = style.as_ref().or_else(|| dom.parent(n).and_then(|p| new.elements.get(&p)));
        style = Some(engine.compute_style(DomElement::new(dom, n), parent, &inline, vp));
    }
    style
}

/// Gives each element or `::before` / `::after` that starts being rendered its
/// `@starting-style` values as the style it shows, so the reconciliation that follows
/// transitions from them (CSS Transitions 2 §3). Returns whether any was added.
/// Cost: nothing without such a rule; otherwise a lookup per element with a transition,
/// and one cascade per newly rendered one.
/// The engine whose `@keyframes name` applies to `node`: its own tree's, then the trees
/// outward. A `:host` or `::slotted()` rule declares from the shadow tree of the node or of
/// its parent, so those are looked in last, and only when `declared_outside` says the node's
/// own tree did not name the animation.
fn keyframes_engine<'a>(
    dom: &Dom, node: NodeId, name: &str, engine: &'a StyleEngine, shadow_engines: &'a crate::shadow_engines::ShadowEngines,
    declared_outside: impl FnOnce() -> bool,
) -> &'a StyleEngine {
    let defines = |e: &&StyleEngine| e.keyframes(name).is_some();
    let outward = std::iter::successors(Some(dom.subtree_root(node)), |&root| dom.shadow_host(root).map(|h| dom.subtree_root(h)));
    outward
        .filter_map(|root| if dom.shadow_host(root).is_some() { shadow_engines.get(&root) } else { Some(engine) })
        .find(defines)
        .or_else(|| {
            [Some(node), dom.parent(node)].into_iter().flatten()
                .filter_map(|n| shadow_engines.get(&dom.shadow_root(n)?))
                .find(defines)
                .filter(|_| !declared_outside())
        })
        .unwrap_or(engine)
}

/// Whether the document's own rules give `target` of `node` an animation called `name`.
fn names_animation(
    dom: &Dom, node: NodeId, target: AnimTarget, name: &str, engine: &StyleEngine, styles: &Styles, vp: ViewportCtx,
) -> bool {
    if dom.shadow_host(dom.subtree_root(node)).is_some() { return false; }
    let el = DomElement::new(dom, node);
    let inline = dom.get_attr(node, "style").map(parse_inline_style).unwrap_or_default();
    let own = styles.elements.get(&node);
    let style = match target {
        AnimTarget::Element => Some(engine.compute_style(el, dom.parent(node).and_then(|p| styles.elements.get(&p)), &inline, vp)),
        AnimTarget::Marker => own.and_then(|own| engine.compute_pseudo_style(el, PseudoElement::Marker, own, vp)),
        AnimTarget::Before => own.and_then(|own| engine.compute_pseudo_style(el, PseudoElement::Before, own, vp)),
        AnimTarget::After => own.and_then(|own| engine.compute_pseudo_style(el, PseudoElement::After, own, vp)),
    };
    style.and_then(|s| s.box_style.anim.as_deref().map(|a| a.resolved_animations().iter().any(|a| a.name == name)))
        .unwrap_or(false)
}

pub(crate) fn seed_starting_styles(
    dom: &Dom, styles: &mut Styles, new: &Styles, engine: &StyleEngine,
    shadow_engines: &crate::shadow_engines::ShadowEngines, vp: ViewportCtx,
) -> bool {
    if !engine.has_starting_styles() && !shadow_engines.values().any(StyleEngine::has_starting_styles) {
        return false;
    }
    let rendered = |map: &Styles, n: NodeId| map.elements.get(&n).is_some_and(|s| s.box_style.display != Display::None)
        && !crate::shadow_js::flat_ancestors(dom, n)
            .any(|p| map.elements.get(&p).is_some_and(|s| s.box_style.display == Display::None));
    let mut starting: Vec<(NodeId, AnimTarget, ComputedStyle)> = Vec::new();
    for target in TARGETS {
        for (node, base) in target.styles(new).iter() {
            if base.box_style.anim.as_deref().is_none_or(|a| a.resolved_transitions().is_empty())
                || base.box_style.display == Display::None
                || rendered(styles, node) && target.styles(styles).get(&node).is_some_and(|s| s.box_style.display != Display::None)
            {
                continue;
            }
            let engine = starting_engine(dom, node, engine, shadow_engines);
            if !engine.has_starting_styles() {
                continue;
            }
            // The parent's after-change style is the one inherited from. `@container` rules
            // inside the starting style ask the same containers, at the sizes of the last layout.
            let parent = crate::shadow_js::flat_parent_element(dom, node).and_then(|p| new.elements.get(&p));
            let dynamic = engine.has_dynamic_container_queries();
            let mut ancestors = crate::tree_build::container_ancestors_in(new, new, dom, node, dynamic);
            let element_style = new.elements.get(&node).unwrap_or(base);
            // A pseudo-element can query its originating element, as in the ordinary cascade.
            if target != AnimTarget::Element {
                if let Some(container) = new.containers.get(&node) {
                    let tree = dynamic.then(|| makepad_web_css::TreeCountCtx::for_element(DomElement::scoped(dom, node)));
                    ancestors.push(container.entry(element_style, tree));
                }
            }
            starting.extend(starting_style(dom, node, target, base, element_style, parent, engine, &ancestors, vp).map(|s| (node, target, s)));
        }
    }
    let added = !starting.is_empty();
    for (node, target, style) in starting {
        target.styles_mut(styles).insert(node, style);
    }
    added
}

/// The engine whose `@starting-style` rules apply to `node`: its shadow tree's, or the document's.
pub(crate) fn starting_engine<'a>(
    dom: &Dom, node: NodeId, engine: &'a StyleEngine, shadow_engines: &'a crate::shadow_engines::ShadowEngines,
) -> &'a StyleEngine {
    let root = dom.subtree_root(node);
    if dom.shadow_host(root).is_some() { shadow_engines.get(&root).unwrap_or(engine) } else { engine }
}

/// The style `target` of `node` starts its transitions from when it starts being rendered
/// (CSS Transitions 2 §3): its cascade with the `@starting-style` rules of `engine` in force,
/// inheriting from `parent`'s after-change style and asking the query containers `ancestors`.
/// `base` is the after-change style of the box and `element_style` that of its element. One
/// cascade; `None` when `target` has no box.
#[allow(clippy::too_many_arguments)]
pub(crate) fn starting_style(
    dom: &Dom, node: NodeId, target: AnimTarget, base: &ComputedStyle, element_style: &ComputedStyle,
    parent: Option<&ComputedStyle>, engine: &StyleEngine, ancestors: &[makepad_web_css::ContainerEntry], vp: ViewportCtx,
) -> Option<ComputedStyle> {
    let el = DomElement::new(dom, node);
    let _starting = makepad_web_css::StartingStyleGuard::enter();
    let inline = dom.get_attr(node, "style").map(parse_inline_style).unwrap_or_default();
    let containers = ContainerScope { ancestors };
    let shadow = ShadowStyleCtx::default();
    let style = match target {
        AnimTarget::Element => Some(engine.compute_style_scoped_cq(el, parent, &inline, vp, None, shadow, containers)),
        AnimTarget::Marker => engine.compute_pseudo_style_scoped_cq(el, PseudoElement::Marker, element_style, vp, shadow, containers),
        AnimTarget::Before => engine.compute_pseudo_style_scoped_cq(el, PseudoElement::Before, element_style, vp, shadow, containers),
        AnimTarget::After => engine.compute_pseudo_style_scoped_cq(el, PseudoElement::After, element_style, vp, shadow, containers),
    };
    style.map(|mut s| {
        // This cascade skips the box fix-ups (blockification), so a box it does not
        // hide keeps the display it renders with.
        if s.box_style.display != Display::None {
            s.box_style.display = base.box_style.display;
        }
        s
    })
}

#[derive(Default)]
pub(crate) struct AnimationEngine {
    /// High-32-bit ownership tag (`0` for top-level document, unique nonzero per child frame document)
    /// so animation IDs are unique across root and all child browsing contexts within a host.
    id_prefix: u64,
    next_id: u64,
    pub transitions: Vec<ActiveTransition>,
    pub animations: Vec<ActiveAnimation>,
    pub js_animations: Vec<JsAnimation>,
    pub last_sampled_ms: Option<f64>,
    pub animated_nodes: HashSet<NodeId>,
    pub pending_events: Queue,
    /// A sample found an effect in another phase or iteration than its events told of.
    phases_moved: bool,
    /// Script set a time of an effect since the last sample.
    pub(crate) seeked: bool,
    /// As `phases_moved`, for effects in skipped contents: their events wait until those show.
    phases_held: bool,
    /// As `newly_finished`, for effects in skipped contents.
    finished_held: Vec<u64>,
    pub(crate) pseudo_base: HashMap<(NodeId, AnimTarget), Arc<ComputedStyle>>,
    /// The `::marker` styles the last sample wrote over, `None` where the item had none.
    marker_base: HashMap<NodeId, Option<Arc<ComputedStyle>>>,
    /// Whether the last sample wrote or restored a marker style. A paint patch compares
    /// element and `::before`/`::after` styles only, so such a sample lays out again.
    pub(crate) markers_changed: bool,
    pub pending_ready: Vec<u64>,
    pub newly_finished: Vec<u64>,
    /// Ids script holds an object for; only these outlive their effect.
    pub(crate) observed: HashSet<u64>,
    /// Finished or canceled transitions script can still query and replay.
    pub(crate) retired: Vec<ActiveTransition>,
    /// The subtree roots that left their parent since the last sample.
    pub(crate) removed: FastSet<NodeId>,
    /// The canceled animations script holds that their elements no longer name.
    pub(crate) retired_animations: Vec<ActiveAnimation>,
    /// Observed animations a style change canceled, for their promises and events.
    pub canceled_ids: Vec<u64>,
    /// Animations whose pending task a script seek completed.
    pub(crate) ready_due: Vec<u64>,
    /// Animations a style change paused or resumed: their `ready` promise is new.
    pub(crate) ready_stale: HashSet<u64>,
    pub(crate) generation: u64,
    /// (child, parent, property): an element that inherits a property its parent
    /// transitions; it shows the parent's animated value instead of transitioning itself.
    pub(crate) inherit_links: Vec<(NodeId, NodeId, PropId)>,
    /// The boxes the style change under way renders first, on a page with query containers.
    pub(crate) first_rendered: FastSet<(NodeId, AnimTarget)>,
    /// What [`declares`] answered since the last restyle, for the elements below an effect on an
    /// inherited property.
    declares: HashMap<NodeId, HashMap<PropId, bool>>,
}
impl AnimationEngine {
    pub fn with_tag(tag: u32) -> Self {
        Self { id_prefix: u64::from(tag) << 32, ..Self::default() }
    }
    pub fn id_tag(&self) -> u32 {
        (self.id_prefix >> 32) as u32
    }
    pub fn fresh_id(&mut self) -> u64 {
        self.next_id = self.next_id.wrapping_add(1);
        if (self.next_id & 0xFFFF_FFFF) == 0 {
            self.next_id = 1;
        }
        self.id_prefix | (self.next_id & 0xFFFF_FFFF)
    }
    pub fn has_effects(&self) -> bool {
        !self.transitions.is_empty() || !self.animations.is_empty()
            || self.js_animations.iter().any(|a| !a.canceled)
    }

    pub(crate) fn has_pending_tasks(&self) -> bool {
        !self.pending_ready.is_empty() || !self.ready_due.is_empty() || !self.canceled_ids.is_empty() || !self.newly_finished.is_empty()
    }
    pub fn has_active(&self) -> bool {
        self.has_pending_tasks()
            || self.transitions.iter().any(|t| !t.canceled && !t.paused && t.playback_rate != 0.0)
            || self.animations.iter().any(ActiveAnimation::running)
            || self.js_animations.iter().any(JsAnimation::running)
    }

    /// One script fade whose effect easing holds every keyframe input constant
    /// between jumps. Changes to its base, time or keyframes force a new sample.
    fn stepped_opacity(&self) -> Option<(&JsAnimation, f64)> {
        if !self.animations.is_empty() || !self.transitions.is_empty() || self.seeked
            || self.has_pending_tasks() || self.has_events() { return None; }
        let mut running = self.js_animations.iter().filter(|a| a.running());
        let a = running.next()?;
        let TimingFunction::Steps(n, _) = a.spec.timing else { return None };
        let [track] = a.tracks.as_slice() else { return None };
        if track.property != PropId::Opacity || !a.custom_tracks.is_empty() || a.on_marker() || a.untargeted
            || a.hold_time.is_some() || a.playback_rate != 1. || a.spec.delay_ms != 0.
            || a.spec.iteration_count != AnimationIterationCount::Finite(1.)
            || a.spec.direction != makepad_web_css::AnimationDirection::Normal
            || n == 0 || !a.spec.duration_ms.is_finite() || !self.animated_nodes.contains(&a.node) || running.next().is_some()
        { return None; }
        Some((a, f64::from(n)))
    }

    /// Input and timers also advance the page clock. Reuse an identical sample
    /// through the rest of the turn, but always let sampling settle the finish.
    pub(crate) fn advance_held_step(&mut self, now: f64) -> bool {
        let Some(last) = self.last_sampled_ms else { return false };
        let Some((a, _)) = self.stepped_opacity() else { return false };
        if now < last || a.current_time(now).is_none_or(|t| t >= a.end_time()) { return false; }
        let position = |at| a.position(at).map(|p| (p.in_effect, p.before_flag, p.value));
        if position(last) != position(now) { return false; }
        self.last_sampled_ms = Some(now);
        true
    }

    /// Absolute deadline of the next jump or finish, and the step period in ms.
    pub(crate) fn next_opacity_step(&self) -> Option<(f64, f64)> {
        let sampled = self.last_sampled_ms?;
        let (a, count) = self.stepped_opacity()?;
        // As in sample_position and eval_timing, progress is f32 before multiplying
        // by the step count. Round up to a progress that actually takes the step.
        let elapsed = a.current_time(sampled)?;
        let duration = a.spec.duration_ms;
        if !(0.0..duration).contains(&elapsed) { return None; }
        let progress = (elapsed / duration) as f32;
        let step = (f64::from(progress) * count).floor() + 1.;
        let mut edge = (step / count) as f32;
        if f64::from(edge) * count < step { edge = edge.next_up(); }
        let at = a.start_time? + duration * f64::from(edge.min(1.));
        (at.is_finite() && at > sampled).then_some((at, duration / count))
    }

    /// Require every running property on the committed list, in composite
    /// order. Missing slots, partial promotions and stale tracks stay on site.
    pub(crate) fn compositor_demand(&self, tracks: &[CompositorAnimTrack]) -> FrameDemand {
        if tracks.is_empty() || self.was_seeked() || self.last_sampled_ms.is_none() || !self.transitions.is_empty() {
            return FrameDemand::Frame;
        }
        let mut tracks = tracks.iter();
        let mut timeline = |id, n, count| {
            let node = crate::tree_build::layout_id(n).0;
            let first = tracks.as_slice().first()?;
            (count > 0 && (0..count).all(|_| tracks.next().is_some_and(|t| t.id == id && t.node == node)))
                .then_some(first.timeline)
        };
        let mut next = f64::INFINITY;
        for a in self.animations.iter().filter(|a| a.running()) {
            if !a.custom_tracks.is_empty() { return FrameDemand::Frame; }
            let Some(binding) = a.shown_on().and_then(|n| timeline(a.id, n, a.tracks.len())) else {
                return FrameDemand::Frame;
            };
            if matches!(binding, TimelineBinding::DocumentTime) { next = next.min(a.next_boundary()); }
        }
        for a in self.js_animations.iter().filter(|a| a.running()) {
            if !a.custom_tracks.is_empty() || timeline(a.id, a.node, a.tracks.len()).is_none() {
                return FrameDemand::Frame;
            }
            let Some(start) = a.start_time else { return FrameDemand::Frame };
            // WAAPI has a finish notification but no per-iteration event.
            next = next.min(if a.playback_rate > 0. { start + a.end_time() / a.playback_rate } else { start });
        }
        if tracks.next().is_some() { FrameDemand::Frame }
        else if next.is_finite() { FrameDemand::Boundary(next) }
        else { FrameDemand::Idle }
    }
    /// Whether the next frame has events to fire.
    pub fn has_events(&self) -> bool {
        self.phases_moved || !self.pending_events.is_empty()
    }
    /// Queues the events of what changed phase since the last frame (Web Animations 1 §4.4.18).
    /// A seek that script takes back before the frame fires nothing.
    /// The effects of the elements in `held` wait. Returns the animations that finished.
    pub fn settle_phases(&mut self, now: f64, held: &[NodeId]) -> Vec<u64> {
        let mut finished = std::mem::take(&mut self.newly_finished);
        if std::mem::take(&mut self.phases_moved) | std::mem::take(&mut self.phases_held) {
            for a in &mut self.animations {
                if a.free == 0 && held.contains(&a.node) { self.phases_held |= a.phase_moved(); }
                else { a.settle(&mut self.pending_events, now); }
            }
            for t in self.transitions.iter_mut().chain(&mut self.retired) {
                if held.contains(&t.node) { self.phases_held |= t.sampled != t.phase; }
                else { t.settle(&mut self.pending_events); }
            }
        }
        finished.append(&mut self.finished_held);
        if !held.is_empty() {
            (self.finished_held, finished) = finished.into_iter().partition(|&id| self.owner(id).is_some_and(|n| held.contains(&n)));
        }
        finished
    }
    /// The elements whose CSS effects changed phase or finished and did not tell script yet.
    pub(crate) fn moved_owners(&self) -> Vec<NodeId> {
        let mut nodes: Vec<NodeId> = self.newly_finished.iter().chain(&self.finished_held).filter_map(|&id| self.owner(id)).collect();
        if self.phases_moved || self.phases_held {
            nodes.extend(self.animations.iter().filter(|a| a.free == 0 && a.phase_moved()).map(|a| a.node));
            nodes.extend(self.transitions.iter().chain(&self.retired).filter(|t| t.sampled != t.phase).map(|t| t.node));
        }
        nodes
    }
    /// The owning element of the CSS animation or transition `id`.
    fn owner(&self, id: u64) -> Option<NodeId> {
        self.animations.iter().find(|a| a.id == id && a.free == 0).map(|a| a.node).or_else(|| self.transition(id).map(|t| t.node))
    }
    /// Whether script moved an effect that the shown styles do not reflect yet.
    pub(crate) fn was_seeked(&self) -> bool { self.seeked }
    pub fn needs_sample(&self, now: f64) -> bool {
        self.last_sampled_ms.is_none() || self.last_sampled_ms != Some(now) && self.has_active()
    }
    pub fn force_resample(&mut self) {
        self.last_sampled_ms = None;
    }
    /// Elements are styled anew: those below an effect may come to declare what they inherited.
    pub(crate) fn forget_declared(&mut self) {
        if !self.declares.is_empty() {
            self.declares.clear();
            self.last_sampled_ms = None;
        }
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
            if !a.canceled && a.target == AnimTarget::Element && a.shown_on() == Some(node) {
                for t in &a.tracks { push(t.property); }
            }
        }
        for t in &self.transitions {
            if !t.canceled && t.target == AnimTarget::Element && t.shown_on() == Some(node) {
                if let Some(prop) = t.prop() { push(prop); }
            }
        }
        for a in &self.js_animations {
            if !a.canceled && !a.on_marker() && a.node == node {
                for t in &a.tracks { push(t.property); }
            }
        }
        out
    }
    pub fn prune_nodes(&mut self, freed: &FastSet<NodeId>) {
        for target in self.transitions.iter_mut().chain(&mut self.retired).map(|t| &mut t.effect_target)
            .chain(self.animations.iter_mut().chain(&mut self.retired_animations).map(|a| &mut a.effect_target)) {
            if matches!(target, EffectTarget::Element(n) if freed.contains(n)) { *target = EffectTarget::Nothing; }
        }
        self.transitions.retain(|t| !freed.contains(&t.node));
        self.retired.retain(|t| !freed.contains(&t.node));
        self.retired_animations.retain(|a| !freed.contains(&a.node));
        self.removed.retain(|n| !freed.contains(n));
        self.declares.retain(|n, _| !freed.contains(n));
        self.animations.retain(|a| !freed.contains(&a.node));
        self.inherit_links.retain(|(child, parent, _)| !freed.contains(child) && !freed.contains(parent));
        self.js_animations.retain(|a| !freed.contains(&a.node));
        self.animated_nodes.retain(|n| !freed.contains(n));
        self.pending_events.retain(|e| !freed.contains(&e.node));
        self.pseudo_base.retain(|&(n, _), _| !freed.contains(&n));
        self.marker_base.retain(|n, _| !freed.contains(n));
    }
    pub fn reconcile(
        &mut self,
        dom: &Dom,
        old: &Styles,
        old_fallback: &Styles,
        new: &Styles,
        current: &Styles,
        engine: &StyleEngine,
        shadow_engines: &crate::shadow_engines::ShadowEngines,
        vp: ViewportCtx,
        now: f64,
        allow_transitions: bool,
        limit: usize,
    ) {
        self.generation += 1;
        self.declares.clear();
        let old_pseudos = std::mem::take(&mut self.pseudo_base);
        // The restyle computed the marker styles anew.
        self.marker_base.clear();
        let mut prev_t = HashMap::new();
        let mut prev_custom = Vec::new();
        for t in self.transitions.drain(..) {
            match t.prop() {
                Some(prop) => { prev_t.insert((t.node, t.target, prop), t); }
                None => prev_custom.push(t),
            }
        }
        let mut prev_a: HashMap<(NodeId, AnimTarget, String), Vec<(usize, ActiveAnimation)>> = HashMap::new();
        let mut free = Vec::new();
        for (order, a) in self.animations.drain(..).enumerate() {
            if a.free != 0 {
                if a.canceled { self.retired_animations.push(a); } else { free.push(a); }
                continue;
            }
            prev_a.entry((a.node, a.target, a.spec.name.clone())).or_default().push((order, a));
        }
        let mut nodes = Vec::new();
        for target in TARGETS {
            for (node, style) in target.styles(new).iter() {
                if style.box_style.anim.is_some() {
                    nodes.push((node, target, style));
                }
            }
        }
        // A running transition is still judged once `transition` is unset.
        for &(node, target, _) in prev_t.keys() {
            if let Some(style) = target.styles(new).get(&node).filter(|s| s.box_style.anim.is_none()) {
                nodes.push((node, target, style));
            }
        }
        // An element goes after those it inherits from, whose node ids may be above its own.
        nodes.sort_by_cached_key(|&(node, target, _)| {
            let (top, depth) = dom.ancestors(node).fold((node.0, 0u32), |(top, depth), a| (top.max(a.0), depth + 1));
            (top, depth, node.0, target)
        });
        nodes.dedup_by_key(|&mut (node, target, _)| (node, target));
        let unset = AnimProps::default();
        let idle = prev_t.is_empty() && prev_custom.is_empty() && self.inherit_links.is_empty();
        let mut active_elem_t: HashMap<NodeId, Vec<PropId>> = HashMap::new();
        let prev_t_nodes: HashSet<(NodeId, AnimTarget)> = prev_t.keys().map(|&(n, t, _)| (n, t)).collect();
        for (node, target, base) in nodes {
            let shown = target.styles(current).get(&node);
            let prior = if target == AnimTarget::Element { old.elements.get(&node).or_else(|| old_fallback.elements.get(&node)) }
                else { old_pseudos.get(&(node, target)).map(|s| &**s).or(shown) };
            if base.box_style.display == Display::None && !shown.is_some_and(|s| s.box_style.display != Display::None)
                && !prior.is_some_and(|s| s.box_style.display != Display::None) { continue; }
            let anim = base.box_style.anim.as_deref().unwrap_or(&unset);
            // Only a changed style starts a transition. While no transition runs anywhere, an
            // element with the same style and no keyframes needs no property comparison.
            if idle && anim.animation_name.iter().all(Option::is_none)
                && prior.is_some_and(|p| p.inherited == base.inherited && p.box_style == base.box_style
                    && (Arc::ptr_eq(&p.custom_properties, &base.custom_properties) || !crate::anim_custom_interp::transitions_custom(anim, engine)
                        || p.custom_properties == base.custom_properties)) { continue; }
            let parent = if target == AnimTarget::Element { dom.parent(node).and_then(|n| new.elements.get(&n)) }
                else { new.elements.get(&node) };
            let hidden = lifecycle::in_hidden_subtree(dom, node, target, new, current);
            let engine_of = |name: &str| keyframes_engine(dom, node, name, engine, shadow_engines,
                || names_animation(dom, node, target, name, engine, new, vp));
            let resolved_anims = if hidden { Vec::new() } else { anim.resolved_animations() };
            // A box that goes keeps its animations while the keyframes of one of them display it.
            let displays = |spec: &AnimationSpec| engine_of(&spec.name).keyframes(&spec.name)
                .is_some_and(|rule| rule.keyframes.iter().flat_map(|k| &k.declarations).any(|d| !d.important && d.name == "display"));
            if base.box_style.display != Display::None || resolved_anims.iter().any(displays) {
                let mut active = Vec::new();
                for (layer_idx, spec) in resolved_anims.into_iter().enumerate().rev() {
                    if active.len() + self.animations.len() + self.transitions.len() >= limit {
                        break;
                    }
                    let Some((tracks, custom_tracks, frames)) = tracks(dom, node, engine_of(&spec.name), &spec, base, parent, vp) else { continue };
                    let composite = lists::composition(anim, layer_idx);
                    let old = prev_a.get_mut(&(node, target, spec.name.clone())).and_then(Vec::pop).map(|(_, a)| a);
                    let created = old.is_none();
                    let mut a = old.unwrap_or_else(|| {
                        let id = self.fresh_id();
                        self.pending_ready.push(id);
                        ActiveAnimation {
                            target,
                            id, anim_id_str: String::new(), node, effect_target: EffectTarget::Owner, start: now,
                            paused_at: None, hold_time: None, playback_rate: 1.0, canceled: false,
                            phase: Phase::Idle, last_iteration: 0., sampled: (Phase::Idle, 0.), finished: false, spec: spec.clone(),
                            effect_easing: TimingFunction::Linear,
                            spec_override: SpecFields::default(), play_state_override: false, kf_override: None,
                            composite, tracks: vec![], custom_tracks: vec![], frames: vec![], free: 0,
                        }
                    });
                    if !a.play_state_override && (created || a.spec.play_state != spec.play_state) {
                        let was_paused = a.paused_at.is_some();
                        self.apply_play_state(&mut a, spec.play_state, now);
                        if !created && was_paused != a.paused_at.is_some() {
                            self.restart_ready(a.id);
                        }
                    }
                    a.spec_override.merge(&mut a.spec, spec);
                    if a.kf_override.is_none() {
                        a.composite = composite;
                        a.tracks = tracks;
                        a.custom_tracks = custom_tracks;
                        a.frames = frames;
                    } else if let Some(keyframes) = &a.kf_override {
                        (a.tracks, a.custom_tracks) = js_tracks(dom, node, engine, keyframes, base, parent, vp);
                    }
                    if target == AnimTarget::Marker {
                        keep_marker_tracks(&mut a.tracks, &mut a.custom_tracks);
                    }
                    if a.effect_target != EffectTarget::Owner { resolve_animation(&mut a, dom, new, engine, shadow_engines, vp); }
                    active.push(a);
                }
                self.animations.extend(active.into_iter().rev());
            }
            if hidden {
                continue;
            }
            let (Some(prior), Some(shown)) = (prior, shown) else { continue };
            if !allow_transitions || (prior.box_style.display == Display::None && shown.box_style.display == Display::None) {
                continue;
            }
            if target == AnimTarget::Element {
                self.reconcile_custom_transitions(&mut prev_custom, node, anim, prior, shown, base, engine, now);
            }
            let specs = anim.resolved_transitions();
            if specs.is_empty()
                || (!prev_t_nodes.contains(&(node, target))
                    && specs.iter().all(|s| s.duration_ms + s.delay_ms <= 0.
                        || matches!(s.property, makepad_web_css::TransitionProp::None | makepad_web_css::TransitionProp::Unsupported)))
            {
                continue;
            }
            // While display itself transitions to none, the element still
            // generates a box and its other transitioning properties stay live.
            let exits_with_display = base.box_style.display == Display::None
                && specs.iter().enumerate().rev().find(|(_, s)| s.property.matches(PropId::Display))
                    .is_some_and(|(i, s)| lists::allows_discrete(anim, i)
                        && s.duration_ms + s.delay_ms > 0.);
            let mut next_transitions = Vec::new();
            let parent_node = if target == AnimTarget::Element { dom.parent(node) } else { Some(node) };
            let parent_old = parent_node.and_then(|n| old.elements.get(&n).or_else(|| old_fallback.elements.get(&n)));
            let parent_props: &[PropId] = parent_node.and_then(|p| active_elem_t.get(&p)).map_or(&[], Vec::as_slice);
            let declared = std::cell::OnceCell::new();
            let font_size_changed = prior.inherited.font_size != base.inherited.font_size
                || prior.inherited.root_font_size != base.inherited.root_font_size;
            let under_old_font = if target == AnimTarget::Element && font_size_changed && transitions_beyond_font_size(&specs) {
                let sizing = |n: &NodeId| active_elem_t.get(n).is_some_and(|p| p.contains(&PropId::FontSize));
                dom.ancestors(node).find(sizing)
                    .and_then(|top| under_font_of(dom, node, top, new, current, engine, vp))
            } else { None };
            let inherited = |prop: PropId| parent_props.contains(&prop) && parent.zip(parent_old)
                .is_some_and(|(pnew, pold)| inherits_value(prop, (prior, base), (pold, pnew), || target == AnimTarget::Element
                    && declared.get_or_init(|| declared_inherit(dom, node, engine, shadow_engines, vp)).contains(prop.name())));
            each_matching_transition(&specs, |prop, spec_idx, spec| {
                let allow_discrete = lists::allows_discrete(anim, spec_idx);
                if (base.box_style.display == Display::None && !exits_with_display)
                    || (target == AnimTarget::Marker && !marker_property(prop.name())) {
                    return;
                }
                let mut old_t = prev_t.remove(&(node, target, prop));
                if let Some(tr) = old_t.as_mut() {
                    if !prop_differs_any(prop, &tr.to, base) {
                        if self.animations.len() + self.transitions.len() + next_transitions.len() < limit {
                            next_transitions.push(old_t.unwrap());
                        }
                        return;
                    }
                    tr.cancel(&mut self.pending_events, now);
                    self.retire_canceled(tr);
                }
                let changed = prop_differs_any(prop, prior, base) && !stays_current_color(prop, prior, base)
                    && (prop == PropId::FontSize
                        || under_old_font.as_ref().is_none_or(|after| prop_differs_any(prop, prior, after)));
                if changed && target == AnimTarget::Element {
                    self.inherit_links.retain(|&(child, _, p)| (child, p) != (node, prop));
                }
                if self.animations.len() + self.transitions.len() + next_transitions.len() >= limit
                    || spec.duration_ms + spec.delay_ms <= 0.
                    || !changed
                    || !prop_differs_any(prop, shown, base)
                    || (!allow_discrete && !is_continuously_interpolable(prop, prior, base))
                {
                    return;
                }
                if inherited(prop) {
                    if let (AnimTarget::Element, Some(parent)) = (target, parent_node) {
                        self.inherit_links.push((node, parent, prop));
                    }
                    return;
                }
                next_transitions.push(self.make_transition(node, target, prop, shown, base, old_t, spec, now));
            });
            if target == AnimTarget::Element && !next_transitions.is_empty() {
                let entry = active_elem_t.entry(node).or_default();
                for t in &next_transitions {
                    entry.extend(t.prop());
                }
            }
            self.transitions.extend(next_transitions);
        }
        // Animations script runs on its own come last, in the order it started them.
        free.sort_unstable_by_key(|a| a.free);
        for mut a in free {
            if resolve_animation(&mut a, dom, new, engine, shadow_engines, vp) {
                self.animations.push(a);
            } else {
                a.canceled = true;
                self.canceled_ids.push(a.id);
                self.retired_animations.push(a);
            }
        }
        self.order_transitions();
        for (node, target) in self.animations.iter().map(|a| (a.shown_on(), a.target))
            .chain(self.transitions.iter().map(|t| (t.shown_on(), t.target))) {
            let Some(node) = node.filter(|_| target != AnimTarget::Element) else { continue };
            if let Some(style) = target.styles(new).get_arc(&node) {
                self.pseudo_base.entry((node, target)).or_insert_with(|| Arc::clone(style));
            }
        }
        let mut dropped: Vec<_> = prev_t.into_values().chain(prev_custom).collect();
        dropped.sort_unstable_by_key(|t| t.id);
        for mut t in dropped {
            t.cancel(&mut self.pending_events, now);
            self.retire_canceled(&t);
        }
        let mut dropped: Vec<_> = prev_a.into_values().flatten().collect();
        dropped.sort_unstable_by_key(|&(order, _)| order);
        for (_, a) in dropped { self.drop_animation(a, now); }
        self.resolve_script_keyframes(dom, new, engine, vp);
        self.last_sampled_ms = None;
    }

    fn resolve_script_keyframes(&mut self, dom: &Dom, base: &Styles, engine: &StyleEngine, vp: ViewportCtx) {
        for a in &mut self.js_animations {
            if a.canceled || a.untargeted { continue; }
            let Some(element) = base.elements.get(&a.node) else { continue };
            if a.on_marker() {
                let own = base.marker.get(&a.node).cloned().unwrap_or_else(|| unstyled_marker(element));
                a.set_tracks(dom, engine, &own, Some(element), vp);
            } else {
                a.set_tracks(dom, engine, element, dom.parent(a.node).and_then(|n| base.elements.get(&n)), vp);
            }
        }
    }

    pub(crate) fn make_transition(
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
        let (from, to) = (shown.clone(), base.clone());
        let ends = TransitionEnds { from, to, reversing_start, factor, duration, delay, timing: spec.timing };
        self.start_transition(node, target, Subject::Css(prop), ends, now)
    }

    /// Creates a transition; its first frame queues the `transitionrun`.
    pub(crate) fn start_transition(
        &mut self, node: NodeId, target: AnimTarget, subject: Subject, ends: TransitionEnds, now: f64,
    ) -> ActiveTransition {
        let TransitionEnds { from, to, reversing_start, factor, duration, delay, timing } = ends;
        let id = self.fresh_id();
        self.pending_ready.push(id);
        ActiveTransition {
            target, id,
            anim_id_str: String::new(),
            node,
            effect_target: EffectTarget::Owner,
            subject,
            from,
            to,
            reversing_start,
            start: now + delay,
            duration,
            factor,
            timing,
            phase: Phase::Idle,
            sampled: Phase::Idle,
            generation: self.generation,
            keyframes: None,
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
        self.seeked = false;
        let mut changed = false;
        self.end_removed(dom, now);
        for node in self.animated_nodes.drain() {
            if let Some(style) = base.elements.get_arc(&node) {
                out.insert_element_arc(node, Arc::clone(style));
                changed = true;
            }
        }
        for (&(node, target), style) in &self.pseudo_base {
            if let Some(shown) = target.styles_mut(out).get_arc_mut(&node) {
                *shown = Arc::clone(style);
            }
        }
        self.markers_changed = !self.marker_base.is_empty() || self.pseudo_base.keys().any(|&(_, t)| t == AnimTarget::Marker);
        for (node, style) in self.marker_base.drain() {
            match style {
                Some(style) => { out.marker.insert_arc(node, style); }
                None => { out.marker.remove(&node); }
            }
            changed = true;
        }
        let mut inherited = HashSet::new();
        let mut own = HashSet::new();
        // Cascade custom properties first, so that re-cascading a descendant
        // cannot overwrite its independent transition or additive effect.
        let mut changed_custom = HashMap::new();
        let mut anim_custom: HashMap<NodeId, Vec<String>> = HashMap::new();
        let css = self.animations.iter().filter(|a| !a.canceled && !a.custom_tracks.is_empty())
            .filter_map(|a| Some((a.shown_on()?, a.target, &a.custom_tracks, &a.spec, (a.keyframe_easing(), a.effect_easing),
                (a.composite, CompositeOp::Replace), a.elapsed(now), a.duration())));
        let js = self.js_animations.iter().filter(|a| !a.custom_tracks.is_empty()).filter_map(|a| {
            let ct = a.current_time(now)?;
            Some((a.node, AnimTarget::Element, &a.custom_tracks, &a.spec, (TimingFunction::Linear, a.spec.timing),
                (a.composite, a.iteration_composite), ct - a.spec.delay_ms, a.duration()))
        });
        for (node, target, tracks, spec, (easing, effect_easing), (composite, iteration_composite), elapsed, total) in css.chain(js) {
            let position = sample_position(spec, elapsed, total).eased(effect_easing);
            if !position.in_effect { continue; }
            let Some(style) = target.styles_mut(out).get_mut(&node) else { continue };
            let overrides = sample_custom_tracks(easing, tracks, position, composite, iteration_composite, style);
            if target == AnimTarget::Element && !overrides.is_empty() {
                anim_custom.entry(node).or_insert_with(Vec::new).extend(overrides.iter().map(|o| o.0.clone()));
                changed_custom.entry(node).or_insert_with(Vec::new).extend(overrides);
            }
        }
        sample_custom_transitions(&self.transitions, now, out, &mut changed_custom);
        // Likewise the properties other values resolve against: `em` and `lh`, `light-dark()`, `AccentColor`.
        let mut underlying = Vec::new();
        for (node, prop, value) in self.animated_basis(dom, out, now) {
            if let Some(s) = out.elements.get_arc(&node) { underlying.push((node, prop, Arc::clone(s))); }
            changed_custom.entry(node).or_insert_with(Vec::new).push((prop.name().to_owned(), tokenize(&value), false));
        }
        if !anim_custom.is_empty() || changed_custom.values().flatten().any(|(_, _, tainted)| *tainted) {
            recompute_animated_custom_vars_tainted(dom, out, engine, vp, changed_custom, &anim_custom, &mut self.animated_nodes);
        } else if !changed_custom.is_empty() {
            // Only transitions changed custom properties: nothing is animation-tainted.
            let plain = changed_custom.into_iter()
                .map(|(node, list)| (node, list.into_iter().map(|(name, value, _)| (name, value)).collect()))
                .collect();
            recompute_animated_custom_vars(dom, out, engine, vp, plain, &mut self.animated_nodes);
        }
        // The effects below composite onto the underlying values again, not onto the animated ones
        // the recascade resolved against.
        for (node, prop, from) in underlying {
            let Some(s) = out.elements.get_mut(&node) else { continue };
            match prop {
                PropId::FontSize => Arc::make_mut(&mut s.inherited).font_size = from.inherited.font_size,
                PropId::LineHeight => Arc::make_mut(&mut s.inherited).line_height = from.inherited.line_height,
                _ => interpolate_any(prop, &from, &from, Progress::Keyframe(0.), s),
            }
        }
        for a in &mut self.animations {
            let was_fin = a.finished;
            let node = a.shown_on();
            let applied = match node.and_then(|n| a.target.styles_mut(out).get_mut(&n)) {
                Some(o) => a.sample(now, o, &mut self.pending_events),
                None => {
                    // Unrendered (`display: none`) or detached targets still advance completion
                    // so `has_active()` settles once the animation's duration elapses.
                    if !a.canceled && a.paused_at.is_none() && a.playback_rate != 0.0 && a.is_over(now) {
                        a.finished = true;
                    }
                    false
                }
            };
            if let Some(node) = node.filter(|_| applied) {
                changed = true;
                self.animated_nodes.insert(node);
                for t in a.tracks.iter().filter(|t| a.target == AnimTarget::Element && passes_on(t.property)) {
                    own.insert((node, t.property));
                    inherited.insert((node, t.property));
                }
            }
            self.phases_moved |= a.phase_moved();
            if a.finished && !was_fin { self.newly_finished.push(a.id); }
        }
        let mut retiring = Vec::new();
        let mut left = FastSet::default();
        for (index, t) in self.transitions.iter_mut().enumerate() {
            if t.canceled {
                t.cancel(&mut self.pending_events, now);
                retiring.push(index);
                continue;
            }
            let node = t.shown_on();
            let mut shown = node.and_then(|n| t.target.styles_mut(out).get_mut(&n));
            if shown.is_none() && t.effect_target == EffectTarget::Owner {
                retiring.push(index);
                continue;
            }
            let progress = t.progress(now);
            let elapsed = t.current_time(now) - t.delay;
            t.sampled = if elapsed < 0. { Phase::Before } else if elapsed >= t.duration { Phase::After } else { Phase::Active };
            self.phases_moved |= t.sampled != t.phase;
            let ends = progress >= 1. && !t.paused && t.playback_rate > 0.0;
            if let (Some(node), Some(shown)) = (node, shown.as_mut()) {
                changed = true;
                self.animated_nodes.insert(node);
                if let Some(prop) = t.prop().filter(|p| t.target == AnimTarget::Element && passes_on(*p)) {
                    own.insert((node, prop));
                    // The elements that follow another property of a transitioning parent are linked to it.
                    if matches!(prop, PropId::Color | PropId::FontSize) { inherited.insert((node, prop)); }
                }
                // An ending transition applies nothing: its box shows the after-change value, which
                // the end sample need not spell alike (an identity matrix against `none`).
                let based = match t.target {
                    AnimTarget::Element => base.elements.contains_key(&node),
                    target => self.pseudo_base.contains_key(&(node, target)),
                };
                if !(ends && based) { t.apply(now, shown); }
            }
            if ends {
                t.hold_time = Some((t.delay + t.duration).max(0.0));
                self.newly_finished.push(t.id);
                // No script holds it to seek it back, and nothing keeps it for the next frame.
                if !self.observed.contains(&t.id) { t.settle(&mut self.pending_events); }
                retiring.push(index);
                if t.prop() == Some(PropId::Display) && t.target == AnimTarget::Element && t.to.box_style.display == Display::None
                    && t.effect_target == EffectTarget::Owner {
                    left.insert(t.node);
                }
            }
        }
        self.retire(retiring);
        if !left.is_empty() {
            for (node, target) in self.cancel_within(&left, false, dom, now) {
                if let Some(style) = base.elements.get_arc(&node).filter(|_| target == AnimTarget::Element) {
                    out.insert_element_arc(node, Arc::clone(style));
                }
            }
        }
        for a in &mut self.js_animations {
            let marker = a.on_marker();
            if marker && !a.canceled {
                if let Some(element) = out.elements.get(&a.node) {
                    self.markers_changed = true;
                    self.marker_base.entry(a.node).or_insert_with(|| out.marker.get_arc(&a.node).cloned());
                    if out.marker.get(&a.node).is_none() {
                        out.marker.insert(a.node, unstyled_marker(element));
                    }
                }
            }
            let shown = if marker { out.marker.get_mut(&a.node) } else { out.elements.get_mut(&a.node) };
            let (applied, just_finished) = match shown {
                Some(o) => a.sample(now, o),
                None => {
                    let was_fin = a.finished;
                    if let Some(ct) = a.current_time(now) {
                        let end = a.end_time();
                        if a.playback_rate > 0.0 && ct >= end && !a.paused {
                            a.hold_time = Some(end);
                            a.finished = true;
                        } else if a.playback_rate < 0.0 && ct <= 0.0 && !a.paused {
                            a.hold_time = Some(0.0);
                            a.finished = true;
                        }
                    }
                    (false, a.finished && !was_fin)
                }
            };
            if just_finished { self.newly_finished.push(a.id); }
            if applied && marker {
                changed = true;
            } else if applied {
                changed = true;
                self.animated_nodes.insert(a.node);
                for t in a.tracks.iter().filter(|t| passes_on(t.property)) {
                    own.insert((a.node, t.property));
                    inherited.insert((a.node, t.property));
                }
            }
        }
        self.follow_transitioning_parents(out);
        let mut stack: Vec<_> = inherited.into_iter().collect();
        while let Some((parent, prop)) = stack.pop() {
            if prop == PropId::Color {
                crate::web_anim_engine::refresh_currentcolor(out.elements.get_mut(&parent).unwrap(), engine, vp);
            }
            let Some(shown) = out.elements.get_arc(&parent).cloned() else { continue };
            let inherited = &shown.inherited;
            let before = base.elements.get(&parent);
            let flagged = matches!(prop, PropId::Color | PropId::FontSize);
            if !flagged && before.is_none_or(|s| !prop_differs_any(prop, s, &shown)) { continue; }
            for n in dom.children(parent) {
                // Read-only first: a child that sets the property itself stays shared, uncopied.
                if own.contains(&(n, prop)) || !out.elements.get(&n).is_some_and(|s| match prop {
                    PropId::Color => s.box_style.inherits_color,
                    PropId::FontSize => s.box_style.inherits_font_size,
                    _ => before.zip(base.elements.get(&n)).is_some_and(|(p, c)| !prop_differs_any(prop, p, c))
                        && !*self.declares.entry(n).or_default().entry(prop).or_insert_with(|| declares(dom, n, prop, engine, vp)),
                }) {
                    continue;
                }
                let Some(s) = out.elements.get_mut(&n) else { continue };
                if prop == PropId::Color {
                    let child = Arc::make_mut(&mut s.inherited);
                    child.color = inherited.color;
                    if let Some(ext) = child.ext.as_mut() {
                        Arc::make_mut(ext).color_css = inherited.ext.as_ref().and_then(|e| e.color_css.clone());
                    }
                } else if flagged {
                    Arc::make_mut(&mut s.inherited).font_size = inherited.font_size;
                } else {
                    interpolate_any(prop, &shown, &shown, Progress::Keyframe(0.), s);
                }
                self.animated_nodes.insert(n);
                stack.push((n, prop));
            }
        }
        // Sampling can change auto sizing in place.
        for &node in &self.animated_nodes {
            if out.elements.get(&node).is_some_and(crate::observers_js::style_uses_auto_sizing) {
                out.auto_sizing.insert(node);
            } else {
                out.auto_sizing.remove(&node);
            }
        }
        changed
    }

    /// The sampled `transform` list of `node`, `shown`, in the functions of the keyframes around it
    /// (CSS Typed OM 1 §5.2). `None` unless the topmost effect replaces it between two keyframes.
    pub(crate) fn transform_text(&self, node: NodeId, shown: &[makepad_web_css::TransformOp]) -> Option<String> {
        let now = self.last_sampled_ms.filter(|_| self.animated_nodes.contains(&node))?;
        let track = |tracks: &'_ [Track]| tracks.iter().position(|t| t.property == PropId::Transform);
        let script = self.js_animations.iter().rev().filter(|a| !a.canceled && a.node == node && !a.on_marker())
            .filter_map(|a| Some((&a.tracks[track(&a.tracks)?], a.composite, a.position(now)?)));
        let css = self.animations.iter().rev().filter(|a| !a.canceled && a.shown_on() == Some(node) && a.target == AnimTarget::Element)
            .filter_map(|a| Some((&a.tracks[track(&a.tracks)?], a.composite,
                sample_position(&a.spec, a.elapsed(now), a.duration()).eased(a.effect_easing))));
        let transitions = self.transitions.iter().any(|t| t.shown_on() == Some(node) && t.target == AnimTarget::Element && t.prop() == Some(PropId::Transform));
        let (track, composite, position) = script.chain(css.filter(|_| !transitions)).find(|(_, _, p)| p.in_effect)?;
        let (Some(from), Some(to)) = interval(&track.stops, |s| s.offset, position.value) else { return None };
        if [from, to].iter().any(|s| s.composite.unwrap_or(composite) != CompositeOp::Replace) { return None; }
        sampled_text(from.functions.as_deref()?, to.functions.as_deref()?, shown)
    }

    /// The values running effects give light-tree elements for the properties that other values
    /// resolve against, where they differ from those in `out`.
    fn animated_basis(&self, dom: &Dom, out: &Styles, now: f64) -> Vec<(NodeId, PropId, String)> {
        let mut sampled: HashMap<NodeId, ComputedStyle> = HashMap::new();
        let shown = |node: Option<NodeId>| node.and_then(|n| Some((n, out.elements.get(&n)?)));
        for a in self.animations.iter().filter(|a| !a.canceled && a.target == AnimTarget::Element) {
            if !a.tracks.iter().any(|t| basis(t.property)) { continue; }
            let position = sample_position(&a.spec, a.elapsed(now), a.duration()).eased(a.effect_easing);
            let Some((node, base)) = shown(a.shown_on()).filter(|_| position.in_effect) else { continue };
            let style = sampled.entry(node).or_insert_with(|| base.clone());
            for track in a.tracks.iter().filter(|t| basis(t.property)) {
                apply_tracks(a.keyframe_easing(), a.composite, std::slice::from_ref(track), position, style);
            }
        }
        for t in self.transitions.iter().filter(|t| !t.canceled && t.target == AnimTarget::Element && t.prop().is_some_and(basis)) {
            let Some((node, base)) = shown(t.shown_on()) else { continue };
            t.apply(now, sampled.entry(node).or_insert_with(|| base.clone()));
        }
        for a in self.js_animations.iter().filter(|a| !a.canceled && !a.on_marker()) {
            if !a.tracks.iter().any(|t| basis(t.property)) { continue; }
            let Some(position) = a.position(now) else { continue };
            let Some(base) = out.elements.get(&a.node).filter(|_| position.in_effect) else { continue };
            let style = sampled.entry(a.node).or_insert_with(|| base.clone());
            for track in a.tracks.iter().filter(|t| basis(t.property)) {
                apply_tracks(TimingFunction::Linear, a.composite, std::slice::from_ref(track), position, style);
            }
        }
        let mut overrides = Vec::new();
        for (node, style) in sampled {
            // The re-cascade uses the document's style engine, which shadow trees do not.
            if dom.shadow_host(dom.subtree_root(node)).is_some() { continue; }
            let base = &out.elements[&node];
            if style.inherited.font_size != base.inherited.font_size {
                overrides.push((node, PropId::FontSize, format!("{}px", style.inherited.font_size)));
            }
            if style.inherited.line_height != base.inherited.line_height {
                overrides.push((node, PropId::LineHeight, match style.inherited.line_height {
                    LineHeight::Px(px) => format!("{px}px"),
                    LineHeight::Number(n) => format!("{n}"),
                    LineHeight::Normal => "normal".to_owned(),
                }));
            }
            for prop in [PropId::ColorScheme, PropId::AccentColor] {
                if prop_differs_any(prop, &style, base) {
                    overrides.push((node, prop, serialize_computed_property(&style, None, None, Default::default(), prop.name())));
                }
            }
        }
        overrides
    }

    /// Gives each element linked in `inherit_links` its parent's animated value, dropping
    /// the links whose parent no longer transitions the property. O(links × transitions).
    fn follow_transitioning_parents(&mut self, out: &mut Styles) {
        let transitions = &self.transitions;
        let live = |parent: NodeId, prop: PropId| transitions.iter()
            .any(|t| t.shown_on() == Some(parent) && t.prop() == Some(prop) && t.target == AnimTarget::Element && !t.canceled);
        self.inherit_links.retain(|&(_, parent, prop)| live(parent, prop));
        for &(child, parent, prop) in &self.inherit_links {
            // The inherited color and font size reach descendants through the sample's inheritance pass.
            if matches!(prop, PropId::Color | PropId::FontSize) { continue; }
            let Some(from) = out.elements.get_arc(&parent).cloned() else { continue };
            let Some(shown) = out.elements.get_mut(&child) else { continue };
            interpolate_any(prop, &from, &from, Progress::Keyframe(0.), shown);
            self.animated_nodes.insert(child);
        }
    }

    pub fn add_js_animation(
        &mut self,
        mut anim: JsAnimation,
        dom: &Dom,
        base_styles: &Styles,
        shown: &Styles,
        engine: &StyleEngine,
        vp: ViewportCtx,
        limit: usize,
    ) -> u64 {
        // The base styles are sparse: an element without one shows its base style.
        let base_of = |n: NodeId| base_styles.elements.get(&n).or_else(|| shown.elements.get(&n));
        if let Some(element) = base_of(anim.node) {
            if anim.on_marker() {
                let own = shown.marker.get(&anim.node).cloned().unwrap_or_else(|| unstyled_marker(element));
                anim.set_tracks(dom, engine, &own, Some(element), vp);
            } else {
                anim.set_tracks(dom, engine, element, dom.parent(anim.node).and_then(base_of), vp);
            }
        }
        let id = anim.id;
        if self.animations.len() + self.transitions.len() + self.js_animations.len() < limit {
            self.js_animations.push(anim);
        }
        self.last_sampled_ms = None;
        id
    }
}


