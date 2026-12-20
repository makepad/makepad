//! Animation timing (CSS Animations 1 §4.4, Web Animations 1 §4.8): the
//! sampled iteration position, the clock helper and the animation/transition
//! event queue, split from `anim_runtime.rs`.
#![forbid(unsafe_code)]

use crate::content_visibility::is_auto;
use crate::events_js::{EventInit, MotionFields};
use crate::js_host::WebHost;
use crate::shadow_js::flat_ancestors;
use crate::session::{Events, PageSession};
use crate::web_anim_engine::AnimTarget;
use makepad_web_css::{eval_timing, AnimationDirection, AnimationFillMode, AnimationIterationCount, AnimationSpec, TimingFunction};
use makepad_js::JsValue;
use makepad_web_dom::NodeId;
use std::collections::VecDeque;
use AnimEventKind::*;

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
impl AnimEventKind {
    pub(crate) fn name(self) -> &'static str {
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
    pub animation_id: u64,
    /// Timeline time the event is scheduled for; events fire in this order (CSS Animations 2).
    pub scheduled_ms: f64,
}
pub(crate) type Queue = VecDeque<PendingAnimEvent>;

/// Where an effect's local time falls (Web Animations 1 §4.5.5). Events are
/// fired by the change from one phase to another, however time got there.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Phase {
    #[default]
    Idle,
    Before,
    Active,
    After,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Edge {
    Start,
    End,
    Cancel,
}
/// The events of a phase change in order; the flag picks the active interval's
/// end rather than its start for `elapsedTime` (CSS Animations 2 §4.2).
pub(crate) fn crossings(from: Phase, to: Phase) -> &'static [(Edge, bool)] {
    use Edge::{Cancel, End, Start};
    use Phase::{Active, After, Before, Idle};
    match (from, to) {
        (Idle | Before, Active) => &[(Start, false)],
        (Idle | Before, After) => &[(Start, false), (End, true)],
        (Active, Before) => &[(End, false)],
        (Active, After) => &[(End, true)],
        (After, Active) => &[(Start, true)],
        (After, Before) => &[(Start, true), (End, false)],
        (Before | Active, Idle) => &[(Cancel, false)],
        _ => &[],
    }
}
/// Orders the animation events by scheduled time, keeping equal times in queue order and
/// each animation's own events in the order they happened. The transition events keep
/// their places.
fn sort_animation_events(queue: &mut [PendingAnimEvent]) {
    let slots: Vec<usize> = (0..queue.len()).filter(|&i| matches!(queue[i].kind, AnimationStart | AnimationIteration | AnimationEnd | AnimationCancel)).collect();
    let mut latest: std::collections::HashMap<u64, f64> = std::collections::HashMap::new();
    let mut events: Vec<(f64, PendingAnimEvent)> = slots.iter().map(|&i| {
        let at = latest.entry(queue[i].animation_id).or_insert(f64::NEG_INFINITY);
        *at = at.max(queue[i].scheduled_ms);
        (*at, queue[i].clone())
    }).collect();
    events.sort_by(|a, b| a.0.total_cmp(&b.0));
    for (&i, (_, e)) in slots.iter().zip(events) { queue[i] = e; }
}
pub(crate) fn enqueue(q: &mut Queue, node: NodeId, target: AnimTarget, animation_id: u64, kind: AnimEventKind, name: &str, elapsed: f64, scheduled_ms: f64) {
    if q.len() < 512 {
        // Adding zero turns a negative zero positive.
        q.push_back(PendingAnimEvent { node, target, kind, name: name.into(), elapsed_secs: elapsed / 1000. + 0., animation_id, scheduled_ms });
    }
}
// PageClock originates in Duration. Recover its nanosecond resolution after
// subtracting floating-point timestamps so an exact boundary stays exact; a
// difference that rounds to zero is `0`, never `-0`.
pub(crate) fn elapsed_ms(now: f64, start: f64) -> f64 {
    ((now - start) * 1_000_000.).round() / 1_000_000. + 0.
}
#[derive(Clone, Copy)]
pub(crate) struct SamplePosition {
    pub(crate) iteration: f64,
    pub(crate) value: f32,
    pub(crate) before_flag: bool,
    pub(crate) in_effect: bool,
}

impl SamplePosition {
    /// The position after the effect's own easing, which can leave [0, 1] (Web Animations 1 §4.8.5).
    pub(crate) fn eased(self, easing: TimingFunction) -> Self {
        if easing == TimingFunction::Linear { return self; }
        Self { value: eval_timing(easing, self.value, self.before_flag), ..self }
    }
}

/// The keyframes of one property around `progress`, `None` standing for the neutral keyframe
/// at 0 or 1. Progress outside [0, 1) extends the first or the last interval, unless several
/// keyframes share that end: then the outermost one holds (Web Animations 1 §5.3.3).
pub(crate) fn interval<S>(stops: &[S], offset: impl Fn(&S) -> f32, progress: f32) -> (Option<&S>, Option<&S>) {
    let right = if progress < 0. {
        if let [first, second, ..] = stops { if offset(second) == 0. { return (Some(first), Some(first)); } }
        stops.partition_point(|s| offset(s) <= 0.)
    } else if progress >= 1. {
        if let [.., before, last] = stops { if offset(before) == 1. { return (Some(last), Some(last)); } }
        stops.partition_point(|s| offset(s) < 1.)
    } else {
        stops.partition_point(|s| offset(s) <= progress)
    };
    (right.checked_sub(1).map(|i| &stops[i]), stops.get(right))
}

pub(crate) fn sample_position(spec: &AnimationSpec, elapsed: f64, total: f64) -> SamplePosition {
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

impl WebHost {
    /// The elements in skipped contents whose CSS effects have something to tell script: they tell
    /// it once the contents show (CSS Contain 2 §4.1).
    fn held_owners(&self) -> Vec<NodeId> {
        let frames = self.frames.by_iframe.values().filter(|f| f.active).map(|f| &f.render.animations);
        std::iter::once(&self.animations).chain(frames).flat_map(|e| e.moved_owners()).filter(|&n| self.in_skipped_contents(n)).collect()
    }

    fn in_skipped_contents(&self, node: NodeId) -> bool {
        let Some(styles) = self.holder_styles(node) else { return false };
        flat_ancestors(&self.page.dom, node).any(|n| styles.elements.get(&n).is_some_and(|s| s.box_style.skips_contents()
            || is_auto(s) && self.page.pictures.remembered.get(&n).is_some_and(|r| r.skipped == Some(true))))
    }
}

impl PageSession {
    pub(crate) fn step_animations(&mut self, events: &mut Events) {
        self.host.paint_cache.sampling_frame = self.site_frame_gen;
        self.host.update_animated_styles();
        self.host.paint_cache.sampling_frame = None;
        self.host.vt_sync();
        let now = self.host.clock.anim_now();
        let held = self.host.held_owners();
        let mut finished_ids = self.host.animations.settle_phases(now, &held);
        for e in self.host.vt_engines_mut() { finished_ids.append(&mut e.settle_phases(now, &[])); }
        for frame in self.host.frames.by_iframe.values_mut() {
            if frame.active { finished_ids.append(&mut frame.render.animations.settle_phases(now, &held)); }
        }
        if !finished_ids.is_empty() {
            self.settle_web_animations(finished_ids, false, events);
        }
        let mut canceled_ids = std::mem::take(&mut self.host.animations.canceled_ids);
        for e in self.host.vt_engines_mut() { canceled_ids.append(&mut e.canceled_ids); }
        for frame in self.host.frames.by_iframe.values_mut() {
            if frame.active {
                canceled_ids.append(&mut frame.render.animations.canceled_ids);
            }
        }
        if !canceled_ids.is_empty() {
            self.settle_web_animations(canceled_ids, true, events);
        }
        // After the cancellations: those reject their pending `ready` promise.
        self.settle_ready_animations(events);
        self.step_view_transition_events(events);
        let doc = self.document;
        let mut queue = std::mem::take(&mut self.host.animations.pending_events);
        let mut frame_ids: Vec<NodeId> = self.host.frames.by_iframe.iter()
            .filter(|(&iframe, f)| f.active && self.host.is_in_active_doc(iframe) && !f.render.animations.pending_events.is_empty())
            .map(|(&iframe, _)| iframe)
            .collect();
        frame_ids.sort_unstable_by_key(|id| id.0.get());
        for iframe in frame_ids {
            if let Some(frame) = self.host.frames.by_iframe.get_mut(&iframe) {
                queue.append(&mut frame.render.animations.pending_events);
            }
        }
        let mut queue: Vec<_> = queue.into();
        sort_animation_events(&mut queue);
        for e in queue {
            let class = match e.kind {
                TransitionRun | TransitionStart | TransitionEnd | TransitionCancel => "TransitionEvent",
                _ => "AnimationEvent",
            };
            self.fire(
                Some(e.node),
                e.kind.name(),
                class,
                true,
                false,
                EventInit {
                    motion: Some(MotionFields {
                        pseudo_element: e.target.pseudo().unwrap_or("").into(),
                        name: e.name,
                        elapsed_time: e.elapsed_secs,
                        animation: JsValue::NULL,
                        animation_id: Some(e.animation_id),
                    }),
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
