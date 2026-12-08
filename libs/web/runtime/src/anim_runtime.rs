use crate::events_js::EventInit;
use crate::session::{Events, PageSession};
use crate::tree_build::Styles;
use makepad_web_css::{
    animatable_props, eval_timing, interpolate_property, keyframe_timing_function, prop_differs, AnimationDirection, AnimationFillMode,
    AnimationIterationCount, AnimationPlayState, AnimationSpec, ComputedStyle, Display, PropId, StyleEngine,
    TimingFunction, TransitionSpec, ViewportCtx,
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
    pub node: NodeId,
    pub kind: AnimEventKind,
    pub name: String,
    pub elapsed_secs: f64,
}
type Queue = VecDeque<PendingAnimEvent>;
fn enqueue(q: &mut Queue, node: NodeId, kind: AnimEventKind, name: &str, elapsed: f64) {
    if q.len() < 512 {
        q.push_back(PendingAnimEvent { node, kind, name: name.into(), elapsed_secs: elapsed / 1000. });
    }
}
struct ActiveTransition {
    node: NodeId,
    prop: PropId,
    from: ComputedStyle,
    to: ComputedStyle,
    reversing_start: ComputedStyle,
    start: f64,
    duration: f64,
    factor: f64,
    timing: TimingFunction,
    started: bool,
    delay: f64,
}
// PageClock originates in Duration. Recover its nanosecond resolution after
// subtracting floating-point timestamps so an exact boundary stays exact.
fn elapsed_ms(now: f64, start: f64) -> f64 {
    ((now - start) * 1_000_000.).round() / 1_000_000.
}
impl ActiveTransition {
    fn progress(&self, now: f64) -> f32 {
        if now < self.start {
            0.
        } else if self.duration == 0. {
            1.
        } else {
            (elapsed_ms(now, self.start) / self.duration).clamp(0., 1.) as f32
        }
    }
    fn cancel(&self, q: &mut Queue, now: f64) {
        enqueue(q, self.node, TransitionCancel, self.prop.name(), elapsed_ms(now, self.start).clamp(0., self.duration));
    }
}
struct Stop {
    offset: f32,
    style: Arc<ComputedStyle>,
    timing: Option<TimingFunction>,
}
struct Track {
    property: PropId,
    stops: Vec<Stop>,
}
struct ActiveAnimation {
    node: NodeId,
    spec: AnimationSpec,
    start: f64,
    paused_at: Option<f64>,
    started: bool,
    finished: bool,
    last_iteration: f64,
    tracks: Vec<Track>,
}

fn tracks(
    engine: &StyleEngine,
    spec: &AnimationSpec,
    base: &ComputedStyle,
    parent: Option<&ComputedStyle>,
    vp: ViewportCtx,
) -> Option<Vec<Track>> {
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
    let mut i = 0;
    while i < groups.len() {
        let offset = groups[i].0;
        let mut decls = vec![];
        while i < groups.len() && groups[i].0 == offset {
            decls.extend_from_slice(groups[i].1);
            i += 1;
        }
        let (style, props) = engine.compute_keyframe_style(base, parent, &decls, vp);
        let timing = keyframe_timing_function(&decls, base);
        let style = Arc::new(style);
        for prop in props {
            let idx = tracks.iter().position(|t| t.property == prop).unwrap_or_else(|| {
                tracks.push(Track { property: prop, stops: vec![] });
                tracks.len() - 1
            });
            tracks[idx].stops.push(Stop { offset, style: style.clone(), timing });
        }
    }
    Some(tracks)
}
impl ActiveAnimation {
    fn elapsed(&self, now: f64) -> f64 {
        elapsed_ms(self.paused_at.unwrap_or(now), self.start) - self.spec.delay_ms
    }
    fn duration(&self) -> f64 {
        match self.spec.iteration_count {
            AnimationIterationCount::Finite(n) => f64::from(n) * self.spec.duration_ms,
            AnimationIterationCount::Infinite if self.spec.duration_ms > 0. => f64::INFINITY,
            _ => 0.,
        }
    }
    fn cancel(&self, q: &mut Queue, now: f64) {
        if !self.finished {
            enqueue(q, self.node, AnimationCancel, &self.spec.name, self.elapsed(now).clamp(0., self.duration()));
        }
    }
    fn sample(&mut self, now: f64, base: &ComputedStyle, out: &mut ComputedStyle, q: &mut Queue) -> bool {
        let elapsed = self.elapsed(now);
        let total = self.duration();
        let before = elapsed < 0.;
        let after = elapsed >= total;
        let mut cycles = if self.spec.duration_ms > 0. { elapsed.clamp(0., total) / self.spec.duration_ms } else { 0. };
        if after {
            if let AnimationIterationCount::Finite(n) = self.spec.iteration_count {
                cycles = n.into();
            }
        }
        let mut iteration = cycles.floor();
        let mut value = cycles.fract() as f32;
        if after && cycles > 0. && value == 0. {
            iteration -= 1.;
            value = 1.;
        }
        let skipped = total > 0. && -self.spec.delay_ms >= total;
        if !before && !self.started {
            if !skipped {
                enqueue(q, self.node, AnimationStart, &self.spec.name, (-self.spec.delay_ms).clamp(0., total));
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
            enqueue(q, self.node, AnimationIteration, &self.spec.name, boundary * self.spec.duration_ms);
            boundary += 1.;
        }
        self.last_iteration = iteration;
        if after && !self.finished && !skipped {
            enqueue(q, self.node, AnimationEnd, &self.spec.name, total);
        }
        self.finished = after;
        if before && !matches!(self.spec.fill_mode, AnimationFillMode::Backwards | AnimationFillMode::Both)
            || after && !matches!(self.spec.fill_mode, AnimationFillMode::Forwards | AnimationFillMode::Both)
        {
            return false;
        }
        let reverse = match self.spec.direction {
            AnimationDirection::Normal => false,
            AnimationDirection::Reverse => true,
            AnimationDirection::Alternate => iteration % 2. == 1.,
            AnimationDirection::AlternateReverse => iteration % 2. == 0.,
        };
        if reverse {
            value = 1. - value;
        }
        for track in &self.tracks {
            let idx = track.stops.partition_point(|stop| stop.offset <= value);
            let left = idx.checked_sub(1).map(|i| &track.stops[i]);
            let right = track.stops.get(idx);
            let low = left.map_or(0., |s| s.offset);
            let high = right.map_or(1., |s| s.offset);
            let timing = left.and_then(|s| s.timing).unwrap_or(self.spec.timing);
            let progress = if high == low {
                0.
            } else {
                eval_timing(timing, (value - low) / (high - low), (before && !reverse) || (after && reverse))
            };
            interpolate_property(
                track.property,
                left.map_or(base, |s| &s.style),
                right.map_or(base, |s| &s.style),
                progress,
                out,
            );
        }
        true
    }
}

#[derive(Default)]
pub(crate) struct AnimationEngine {
    transitions: Vec<ActiveTransition>,
    animations: Vec<ActiveAnimation>,
    last_sampled_ms: Option<f64>,
    animated_nodes: HashSet<NodeId>,
    pub pending_events: Queue,
}
impl AnimationEngine {
    pub fn has_effects(&self) -> bool {
        !self.transitions.is_empty() || !self.animations.is_empty()
    }

    pub fn has_active(&self) -> bool {
        !self.transitions.is_empty() || self.animations.iter().any(|a| !a.finished && a.paused_at.is_none())
    }
    pub fn needs_sample(&self, now: f64) -> bool {
        self.last_sampled_ms.is_none() || self.last_sampled_ms != Some(now) && self.has_active()
    }
    pub fn prune_nodes(&mut self, freed: &HashSet<NodeId>) {
        self.transitions.retain(|t| !freed.contains(&t.node));
        self.animations.retain(|a| !freed.contains(&a.node));
        self.animated_nodes.retain(|n| !freed.contains(n));
        self.pending_events.retain(|e| !freed.contains(&e.node));
    }
    pub fn reconcile(
        &mut self,
        dom: &Dom,
        old: &Styles,
        new: &Styles,
        current: &Styles,
        engine: &StyleEngine,
        vp: ViewportCtx,
        now: f64,
        allow_transitions: bool,
        limit: usize,
    ) {
        let mut prev_t: HashMap<_, _> = self.transitions.drain(..).map(|t| ((t.node, t.prop), t)).collect();
        let mut prev_a: HashMap<(NodeId, String), Vec<ActiveAnimation>> = HashMap::new();
        for a in self.animations.drain(..) {
            prev_a.entry((a.node, a.spec.name.clone())).or_default().push(a);
        }
        let mut nodes: Vec<_> = new
            .elements
            .iter()
            .filter(|(_, s)| s.box_style.anim.is_some() && s.box_style.display != Display::None)
            .collect();
        nodes.sort_unstable_by_key(|(n, _)| n.0);
        for (&node, base) in nodes {
            let anim = base.box_style.anim.as_ref().unwrap();
            let parent = dom.parent(node).and_then(|n| new.elements.get(&n));
            let mut active = Vec::new();
            for spec in anim.resolved_animations().into_iter().rev() {
                if active.len() + self.animations.len() + self.transitions.len() >= limit {
                    break;
                }
                let Some(tracks) = tracks(engine, &spec, base, parent, vp) else { continue };
                let old = prev_a.get_mut(&(node, spec.name.clone())).and_then(Vec::pop);
                let mut a = old.unwrap_or_else(|| ActiveAnimation {
                    node,
                    start: now,
                    paused_at: None,
                    started: false,
                    finished: false,
                    last_iteration: 0.,
                    spec: spec.clone(),
                    tracks: vec![],
                });
                if spec.play_state == AnimationPlayState::Paused {
                    a.paused_at.get_or_insert(now);
                } else if let Some(pause) = a.paused_at.take() {
                    a.start += now - pause;
                }
                a.spec = spec;
                a.tracks = tracks;
                active.push(a);
            }
            self.animations.extend(active.into_iter().rev());
            let (Some(prior), Some(shown)) = (old.elements.get(&node), current.elements.get(&node)) else { continue };
            if !allow_transitions || prior.box_style.display == Display::None {
                continue;
            }
            let specs = anim.resolved_transitions();
            for &prop in animatable_props() {
                let Some(spec) = specs.iter().rev().find(|s| s.property.matches(prop)) else {
                    continue;
                };
                let old = prev_t.remove(&(node, prop));
                if let Some(tr) = old.as_ref() {
                    if !prop_differs(prop, &tr.to, base) {
                        if self.animations.len() + self.transitions.len() < limit {
                            self.transitions.push(old.unwrap());
                        }
                        continue;
                    }
                    tr.cancel(&mut self.pending_events, now);
                }
                if self.animations.len() + self.transitions.len() >= limit
                    || spec.duration_ms + spec.delay_ms <= 0.
                    || !prop_differs(prop, prior, base)
                    || !prop_differs(prop, shown, base)
                {
                    continue;
                }
                self.start_transition(node, prop, shown, base, old, spec, now);
            }
        }
        for t in prev_t.into_values() {
            t.cancel(&mut self.pending_events, now);
        }
        for a in prev_a.into_values().flatten() {
            a.cancel(&mut self.pending_events, now);
        }
        self.last_sampled_ms = None;
    }
    fn start_transition(
        &mut self,
        node: NodeId,
        prop: PropId,
        shown: &ComputedStyle,
        base: &ComputedStyle,
        old: Option<ActiveTransition>,
        spec: &TransitionSpec,
        now: f64,
    ) {
        let reversed = old.filter(|t| !prop_differs(prop, &t.reversing_start, base));
        let (factor, reversing_start) = reversed.map_or_else(
            || (1., shown.clone()),
            |t| {
                let progress = f64::from(eval_timing(t.timing, t.progress(now), false));
                ((progress * t.factor).clamp(0.0001, 1.), t.to)
            },
        );
        let delay = if spec.delay_ms < 0. { spec.delay_ms * factor } else { spec.delay_ms };
        let duration = spec.duration_ms * factor;
        enqueue(&mut self.pending_events, node, TransitionRun, prop.name(), (-delay).clamp(0., duration));
        self.transitions.push(ActiveTransition {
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
        });
    }

    pub fn sample(&mut self, dom: &Dom, base: &Styles, out: &mut Styles, now: f64) -> bool {
        self.last_sampled_ms = Some(now);
        let mut changed = false;
        for node in self.animated_nodes.drain() {
            if let Some(style) = base.elements.get(&node) {
                out.elements.insert(node, style.clone());
                changed = true;
            }
        }
        let mut inherited = HashSet::new();
        let mut own = HashSet::new();
        for a in &mut self.animations {
            let (Some(b), Some(o)) = (base.elements.get(&a.node), out.elements.get_mut(&a.node)) else { continue };
            if a.sample(now, b, o, &mut self.pending_events) {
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
        self.transitions.retain_mut(|t| {
            let Some(o) = out.elements.get_mut(&t.node) else { return false };
            let progress = t.progress(now);
            if now >= t.start && !t.started {
                enqueue(
                    &mut self.pending_events,
                    t.node,
                    TransitionStart,
                    t.prop.name(),
                    (-t.delay).clamp(0., t.duration),
                );
                t.started = true;
            }
            changed = true;
            self.animated_nodes.insert(t.node);
            if matches!(t.prop, PropId::Color | PropId::FontSize) {
                own.insert((t.node, t.prop));
                inherited.insert((t.node, t.prop));
            }
            interpolate_property(t.prop, &t.from, &t.to, eval_timing(t.timing, progress, now < t.start), o);
            if progress >= 1. {
                enqueue(&mut self.pending_events, t.node, TransitionEnd, t.prop.name(), t.duration);
                false
            } else {
                true
            }
        });
        let mut stack: Vec<_> = inherited.into_iter().collect();
        while let Some((parent, prop)) = stack.pop() {
            let inherited = out.elements[&parent].inherited.clone();
            for n in dom.children(parent) {
                if own.contains(&(n, prop)) {
                    continue;
                }
                let Some(s) = out.elements.get_mut(&n) else { continue };
                match prop {
                    PropId::Color if s.box_style.inherits_color => {
                        Arc::make_mut(&mut s.inherited).color = inherited.color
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
}

impl PageSession {
    pub(crate) fn step_animations(&mut self, events: &mut Events) {
        self.host.update_animated_styles();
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
                    strings: &[(key, &e.name), ("pseudoElement", "")],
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
