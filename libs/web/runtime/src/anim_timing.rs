//! Animation timing (CSS Animations 1 §4.4, Web Animations 1 §4.8): the
//! sampled iteration position, the clock helper and the animation/transition
//! event queue, split from `anim_runtime.rs`.
#![forbid(unsafe_code)]

use crate::events_js::EventInit;
use crate::session::{Events, PageSession};
use crate::web_anim_engine::AnimTarget;
use makepad_web_css::{AnimationDirection, AnimationFillMode, AnimationIterationCount, AnimationSpec};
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
}
pub(crate) type Queue = VecDeque<PendingAnimEvent>;
pub(crate) fn enqueue(q: &mut Queue, node: NodeId, target: AnimTarget, kind: AnimEventKind, name: &str, elapsed: f64) {
    if q.len() < 512 {
        q.push_back(PendingAnimEvent { node, target, kind, name: name.into(), elapsed_secs: elapsed / 1000. });
    }
}
// PageClock originates in Duration. Recover its nanosecond resolution after
// subtracting floating-point timestamps so an exact boundary stays exact.
pub(crate) fn elapsed_ms(now: f64, start: f64) -> f64 {
    ((now - start) * 1_000_000.).round() / 1_000_000.
}
#[derive(Clone, Copy)]
pub(crate) struct SamplePosition {
    pub(crate) iteration: f64,
    pub(crate) value: f32,
    pub(crate) before_flag: bool,
    pub(crate) in_effect: bool,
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
