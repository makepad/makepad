//! W3C §1.6 `AudioParam` a-rate / k-rate automation timeline.
//!
//! Supports all six W3C scheduling primitives:
//! - `setValueAtTime`
//! - `linearRampToValueAtTime`
//! - `exponentialRampToValueAtTime`
//! - `setTargetAtTime`
//! - `setValueCurveAtTime`
//! - `cancelScheduledValues` and `cancelAndHoldAtTime`
//!
//! Timeline rules, as the spec and the reference engines apply them:
//! - A time before the context's current time is clamped to it.
//! - An event goes after the events already at its time: the last one there sets the
//!   value from that time on, and the first one shapes a ramp's approach to it.
//! - Nothing may be scheduled inside a curve's interval `[start, start + duration)`, and a curve
//!   may not cover an event strictly inside it. An event exactly at a curve's start or end
//!   is fine.
//! - A ramp starts from the end of the event before it. With no event before it, it starts
//!   at the time it was scheduled, from the value then. After a `setTargetAtTime`, it starts
//!   at the current time or the target's start, whichever is later.
//! - A computed value that is NaN becomes `defaultValue`; others are clamped to the nominal range.
//!
//! Rendering drops events once a later one is due. The last due event stays, so a ramp
//! scheduled later still starts from it.
//!
//! On the audio thread a timeline neither allocates nor frees. Curves it is done with go to a
//! caller-supplied [`CurveSink`], and the control thread sends larger [`EventStore`]s ahead of the
//! events that need them.

use crate::detmath::DetMath;
use crate::{AudioError, Refusal};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// Takes the curves a timeline is done with. A closure (such as `drop`) always has room; the
/// realtime graph hands them to the control thread while its ring does.
pub trait CurveSink {
    /// How many more curves can be taken now. A timeline keeps a passed curve until there is room.
    fn room(&self) -> usize {
        usize::MAX
    }

    fn take(&mut self, curve: Arc<[f32]>);
}

impl<F: FnMut(Arc<[f32]>)> CurveSink for F {
    fn take(&mut self, curve: Arc<[f32]>) {
        self(curve)
    }
}

/// W3C `AutomationRate`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum AutomationRate {
    #[default]
    ARate,
    KRate,
}

impl AutomationRate {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ARate => "a-rate",
            Self::KRate => "k-rate",
        }
    }
}

/// Scheduled `AudioParam` timeline event.
#[derive(Clone, Debug)]
pub enum ParamEvent {
    SetValue {
        value: f32,
        time: f64,
    },
    LinearRamp {
        value: f32,
        end_time: f64,
    },
    ExponentialRamp {
        value: f32,
        end_time: f64,
    },
    SetTarget {
        target: f32,
        start_time: f64,
        time_constant: f64,
    },
    SetValueCurve {
        values: Arc<[f32]>,
        start_time: f64,
        duration: f64,
    },
    CancelAndHold {
        cancel_time: f64,
    },
}

impl ParamEvent {
    /// The time the timeline orders this event by: a ramp's end, any other event's start.
    #[inline]
    pub fn event_time(&self) -> f64 {
        match self {
            Self::SetValue { time, .. } => *time,
            Self::LinearRamp { end_time, .. } => *end_time,
            Self::ExponentialRamp { end_time, .. } => *end_time,
            Self::SetTarget { start_time, .. } => *start_time,
            Self::SetValueCurve { start_time, .. } => *start_time,
            Self::CancelAndHold { cancel_time } => *cancel_time,
        }
    }

    /// Time at which this finite-duration event finishes (or `start_time` for open `SetTarget`).
    #[inline]
    pub fn end_time(&self) -> f64 {
        match self {
            Self::SetValueCurve {
                start_time,
                duration,
                ..
            } => *start_time + *duration,
            _ => self.event_time(),
        }
    }

    #[inline]
    fn is_ramp(&self) -> bool {
        matches!(self, Self::LinearRamp { .. } | Self::ExponentialRamp { .. })
    }

    /// The same event with its time moved up to `now` when it lies in the past.
    fn clamped_to(self, now: f64) -> Self {
        match self {
            Self::SetValue { value, time } => Self::SetValue { value, time: time.max(now) },
            Self::LinearRamp { value, end_time } => Self::LinearRamp { value, end_time: end_time.max(now) },
            Self::ExponentialRamp { value, end_time } => {
                Self::ExponentialRamp { value, end_time: end_time.max(now) }
            }
            Self::SetTarget { target, start_time, time_constant } => {
                Self::SetTarget { target, start_time: start_time.max(now), time_constant }
            }
            Self::SetValueCurve { values, start_time, duration } => {
                Self::SetValueCurve { values, start_time: start_time.max(now), duration }
            }
            Self::CancelAndHold { cancel_time } => Self::CancelAndHold { cancel_time: cancel_time.max(now) },
        }
    }
}

/// One event in the timeline, with what rendering has fixed about it.
#[derive(Clone, Debug)]
struct Entry {
    ev: ParamEvent,
    /// Ramps: the `(time, value)` the ramp starts from while no earlier event is in the list
    /// (when it was scheduled, and the value then). `SetTarget`: its start value V0, fixed once
    /// the event is due, as no later insertion can come before it.
    from: Option<(f64, f32)>,
    /// `SetValueCurve`: where `cancelAndHoldAtTime` cut it short (`INFINITY` when uncut).
    cut: f64,
}

impl Entry {
    fn new(ev: ParamEvent) -> Self {
        Self { ev, from: None, cut: f64::INFINITY }
    }

    #[inline]
    fn time(&self) -> f64 {
        self.ev.event_time()
    }

    #[inline]
    fn is_curve(&self) -> bool {
        matches!(self.ev, ParamEvent::SetValueCurve { .. })
    }

    /// Where a curve stops changing the value: its end, or where it was cut.
    #[inline]
    fn curve_end(&self) -> f64 {
        self.ev.end_time().min(self.cut)
    }
}

/// Events a new timeline has storage for.
const INITIAL_EVENTS: usize = 64;

/// What the audio thread says of one timeline: how many of the control thread's event commands it
/// has applied, and how many events it holds. One word, so the two belong together.
#[derive(Debug, Default)]
struct EventGauge(AtomicU64);

impl EventGauge {
    fn publish(&self, applied: u32, held: usize) {
        self.0.store(u64::from(applied) << 32 | held as u64, Ordering::Release);
    }

    fn read(&self) -> (u32, usize) {
        let word = self.0.load(Ordering::Acquire);
        ((word >> 32) as u32, word as u32 as usize)
    }
}

/// Event storage for one timeline, allocated on the control thread.
pub struct EventStore {
    entries: Vec<Entry>,
    gauge: Option<Arc<EventGauge>>,
}

fn event_storage(events: usize) -> Vec<Entry> {
    // `cancelAndHoldAtTime` may close a full timeline with one event more.
    Vec::with_capacity(events + 1)
}

/// The control thread's account of one live timeline: it sends larger storage before the events
/// that could outgrow what the timeline has.
#[derive(Default)]
pub(crate) struct EventLedger {
    /// Event commands sent so far.
    sent: u32,
    /// Events the storage sent last holds; 0 while the timeline has its initial storage.
    capacity: usize,
    gauge: Option<Arc<EventGauge>>,
}

impl EventLedger {
    /// Count one more event command, and answer the storage to send ahead of it if it needs any.
    pub(crate) fn reserve(&mut self, max_events: usize) -> Option<EventStore> {
        self.sent = self.sent.wrapping_add(1);
        let (applied, held) = self.gauge.as_ref().map_or((0, 0), |g| g.read());
        // A ramp after a `setTargetAtTime` also inserts the point it starts from.
        let most = (held + 2 * self.sent.wrapping_sub(applied) as usize).min(max_events);
        if most <= self.capacity.max(INITIAL_EVENTS) {
            return None;
        }
        self.capacity = most.next_power_of_two().min(max_events);
        let gauge = self.gauge.get_or_insert_with(Default::default).clone();
        Some(EventStore { entries: event_storage(self.capacity), gauge: Some(gauge) })
    }
}

/// Complete state of a single `AudioParam`.
#[derive(Clone, Debug)]
pub struct AudioParamState {
    pub default_value: f32,
    pub min_value: f32,
    pub max_value: f32,
    /// The value while no event applies: before the first one, or after all were cancelled.
    pub current_value: f32,
    pub automation_rate: AutomationRate,
    pub rate_fixed: bool,
    events: Vec<Entry>,
    max_events: usize,
    /// Event commands applied, told to the control thread's ledger once it has sent storage.
    applied: u32,
    gauge: Option<Arc<EventGauge>>,
    /// The intrinsic value at `now`: what the `value` attribute reads.
    last_computed: f32,
    /// The end of the last rendered quantum: this param's current time.
    now: f64,
    /// Frames in the context's render quantum: how long a k-rate value holds.
    pub(crate) quantum: u64,
    /// A k-rate value and the first frame of the quantum it was computed for.
    held: (u64, f32),
}

impl AudioParamState {
    pub fn new(
        default_value: f32,
        min_value: f32,
        max_value: f32,
        automation_rate: AutomationRate,
        rate_fixed: bool,
        max_events: usize,
    ) -> Self {
        let cap = max_events.max(1);
        Self {
            default_value,
            min_value,
            max_value,
            current_value: default_value,
            automation_rate,
            rate_fixed,
            events: event_storage(cap.min(INITIAL_EVENTS)),
            max_events: cap,
            applied: 0,
            gauge: None,
            last_computed: default_value,
            now: 0.0,
            quantum: crate::RENDER_QUANTUM_FRAMES as u64,
            held: (u64::MAX, default_value),
        }
    }

    pub(crate) fn full_range(default_value: f32, max_events: usize) -> Self {
        Self::new(default_value, -f32::MAX, f32::MAX, AutomationRate::ARate, false, max_events)
    }

    /// The a-rate detune range shared by BiquadFilter and Oscillator nodes.
    pub(crate) fn detune_a_rate(max_events: usize) -> Self {
        Self::new(0.0, -153_600.0, 153_600.0, AutomationRate::ARate, false, max_events)
    }

    /// Set automation rate, rejecting changes when `rate_fixed` is true.
    pub fn set_automation_rate(&mut self, rate: AutomationRate) -> Result<(), Refusal> {
        if self.rate_fixed && rate != self.automation_rate {
            return Err(Refusal::InvalidState("automationRate is fixed for this AudioParam"));
        }
        self.automation_rate = rate;
        Ok(())
    }

    /// The `.value = v` setter: W3C sets the current value and schedules
    /// `setValueAtTime(v, currentTime)`. A value inside a running curve is refused, as
    /// that call would be.
    pub fn set_value(&mut self, value: f32) {
        let _ = self.assign(value);
    }

    /// [`Self::set_value`], answering `NotSupported` when `currentTime` lies inside a
    /// `setValueCurveAtTime` interval (W3C: the setter's `setValueAtTime` would throw).
    pub fn try_set_value(&mut self, value: f32) -> Result<(), AudioError> {
        Ok(self.assign(value)?)
    }

    fn assign(&mut self, value: f32) -> Result<(), Refusal> {
        if !value.is_finite() {
            return Ok(());
        }
        if self.events.is_empty() {
            self.current_value = value;
        } else {
            self.insert(ParamEvent::SetValue { value, time: self.now }, self.now, &mut drop)?;
        }
        self.last_computed = value;
        Ok(())
    }

    /// Go on in `store`, which holds at least what this timeline does, and give back the old one.
    pub(crate) fn adopt(&mut self, mut store: EventStore) -> EventStore {
        store.entries.append(&mut self.events);
        std::mem::swap(&mut self.events, &mut store.entries);
        std::mem::swap(&mut self.gauge, &mut store.gauge);
        self.publish();
        store
    }

    /// One more of the commands [`EventLedger::reserve`] counted has been applied.
    pub(crate) fn count_command(&mut self) {
        self.applied = self.applied.wrapping_add(1);
        self.publish();
    }

    /// Curves the timeline holds.
    pub(crate) fn curve_count(&self) -> usize {
        self.events.iter().filter(|e| e.is_curve()).count()
    }

    fn publish(&self) {
        if let Some(gauge) = &self.gauge {
            gauge.publish(self.applied, self.events.len());
        }
    }

    /// The intrinsic value as the `value` attribute reads it: inside the nominal range.
    pub fn value(&self) -> f32 {
        self.last_computed.max(self.min_value).min(self.max_value)
    }

    pub fn event_count(&self) -> usize {
        self.events.len()
    }

    /// Validate and insert an event into the timeline at `current_context_time`.
    pub fn schedule_event(
        &mut self,
        event: ParamEvent,
        current_context_time: f64,
    ) -> Result<(), AudioError> {
        Ok(self.schedule(event, current_context_time, &mut drop)?)
    }

    /// [`Self::schedule_event`] on the audio thread. The curve of a refused event goes to `retire`
    /// like one that is done with.
    pub(crate) fn schedule(
        &mut self,
        event: ParamEvent,
        current_context_time: f64,
        retire: &mut impl CurveSink,
    ) -> Result<(), Refusal> {
        let now = current_context_time.max(self.now);
        match (validate_event(&event), event) {
            (Ok(()), ParamEvent::CancelAndHold { cancel_time }) => {
                self.cancel_and_hold_at_time(cancel_time.max(now), retire)
            }
            (Ok(()), event) => self.insert(event.clamped_to(now), now, retire),
            (Err(refusal), event) => {
                retire_event(event, retire);
                Err(refusal)
            }
        }
    }

    pub fn set_value_at_time(&mut self, value: f32, start_time: f64) -> Result<(), AudioError> {
        self.schedule_event(ParamEvent::SetValue { value, time: start_time }, self.now)
    }

    pub fn linear_ramp_to_value_at_time(
        &mut self,
        value: f32,
        end_time: f64,
        current_context_time: f64,
    ) -> Result<(), AudioError> {
        self.schedule_event(ParamEvent::LinearRamp { value, end_time }, current_context_time)
    }

    pub fn exponential_ramp_to_value_at_time(
        &mut self,
        value: f32,
        end_time: f64,
        current_context_time: f64,
    ) -> Result<(), AudioError> {
        self.schedule_event(ParamEvent::ExponentialRamp { value, end_time }, current_context_time)
    }

    pub fn set_target_at_time(
        &mut self,
        target: f32,
        start_time: f64,
        time_constant: f64,
    ) -> Result<(), AudioError> {
        self.schedule_event(ParamEvent::SetTarget { target, start_time, time_constant }, self.now)
    }

    pub fn set_value_curve_at_time(
        &mut self,
        values: Arc<[f32]>,
        start_time: f64,
        duration: f64,
    ) -> Result<(), AudioError> {
        self.schedule_event(ParamEvent::SetValueCurve { values, start_time, duration }, self.now)
    }

    /// Inserts an already validated and clamped event.
    fn insert(&mut self, event: ParamEvent, now: f64, retire: &mut impl CurveSink) -> Result<(), Refusal> {
        if let Err(refusal) = self.check_overlap(&event) {
            retire_event(event, retire);
            return Err(refusal);
        }
        let t = event.event_time();
        let from = Some((now, self.last_computed));
        let idx = self.events.partition_point(|e| e.time() <= t);
        let anchor = match (&event, idx.checked_sub(1).map(|p| &self.events[p].ev)) {
            (e, Some(ParamEvent::SetTarget { start_time, .. })) if e.is_ramp() => {
                // A ramp after a setTarget starts where the target curve is now, or at its start.
                let ta = now.max(*start_time).min(t);
                Some(Entry::new(ParamEvent::SetValue { value: self.value_at(ta), time: ta }))
            }
            _ => None,
        };
        let needed = 1 + anchor.is_some() as usize;
        if self.events.len() + needed > self.max_events {
            retire_event(event, retire);
            return Err(Refusal::QuotaExceeded("AudioParam automation events", self.max_events));
        }
        let mut entry = Entry::new(event);
        if idx == 0 && entry.ev.is_ramp() {
            entry.from = from;
        }
        match anchor {
            Some(a) => {
                self.events.insert(idx, a);
                self.events.insert(idx + 1, entry);
            }
            None => self.events.insert(idx, entry),
        }
        Ok(())
    }

    /// W3C `cancelScheduledValues(cancelTime)`: removes every event at or after `cancel_time`,
    /// and a curve still running at it.
    pub fn cancel_scheduled_values(
        &mut self,
        cancel_time: f64,
        retire_curve: &mut impl CurveSink,
    ) -> Result<(), Refusal> {
        if !cancel_time.is_finite() || cancel_time < 0.0 {
            return Err(Refusal::Range("cancelTime must be finite and >= 0"));
        }
        let c = cancel_time.max(self.now);
        let i = self
            .events
            .iter()
            .position(|e| e.time() >= c || (e.is_curve() && c < e.curve_end()))
            .unwrap_or(self.events.len());
        self.truncate(i, retire_curve);
        self.last_computed = self.value_at(self.now);
        Ok(())
    }

    /// W3C `cancelAndHoldAtTime(cancelTime)`: removes the events after `cancel_time` and holds
    /// the value automation had there.
    pub fn cancel_and_hold_at_time(
        &mut self,
        cancel_time: f64,
        retire_curve: &mut impl CurveSink,
    ) -> Result<(), Refusal> {
        if !cancel_time.is_finite() || cancel_time < 0.0 {
            return Err(Refusal::Range("cancelTime must be finite and >= 0"));
        }
        let c = cancel_time.max(self.now);
        let i = self.events.partition_point(|e| e.time() <= c);
        let hold = self.value_at(c);
        let mut keep = i;
        let mut tail = None;
        let prev = i.checked_sub(1).map(|p| &self.events[p]);
        match prev.map(|p| (&p.ev, p.curve_end())) {
            // An event starting exactly at the cancel time has not changed anything yet.
            Some((ParamEvent::SetTarget { start_time, .. }, _))
            | Some((ParamEvent::SetValueCurve { start_time, .. }, _))
                if *start_time >= c =>
            {
                keep = i - 1;
            }
            Some((ParamEvent::SetTarget { .. }, _)) => {
                tail = Some(Entry::new(ParamEvent::SetValue { value: hold, time: c }));
            }
            Some((ParamEvent::SetValueCurve { .. }, end)) if c < end => self.events[i - 1].cut = c,
            _ => {
                // A ramp running at the cancel time becomes the same ramp ending there.
                tail = self.events.get(i).and_then(|next| {
                    let ev = match next.ev {
                        ParamEvent::LinearRamp { .. } => ParamEvent::LinearRamp { value: hold, end_time: c },
                        ParamEvent::ExponentialRamp { .. } => {
                            ParamEvent::ExponentialRamp { value: hold, end_time: c }
                        }
                        _ => return None,
                    };
                    Some(Entry { ev, from: next.from, cut: f64::INFINITY })
                });
            }
        }
        self.truncate(keep, retire_curve);
        self.events.extend(tail);
        self.last_computed = self.value_at(self.now);
        Ok(())
    }

    fn truncate(&mut self, keep: usize, retire_curve: &mut impl CurveSink) {
        for e in self.events.drain(keep.min(self.events.len())..) {
            retire_event(e.ev, retire_curve);
        }
        self.publish();
    }

    fn check_overlap(&self, ev: &ParamEvent) -> Result<(), Refusal> {
        let clash = match ev {
            ParamEvent::SetValueCurve { start_time, duration, .. } => {
                let (s, e) = (*start_time, *start_time + *duration);
                self.events.iter().any(|x| {
                    if x.is_curve() {
                        s < x.curve_end() && x.time() < e
                    } else {
                        s < x.time() && x.time() < e
                    }
                })
            }
            ParamEvent::CancelAndHold { .. } => false,
            _ => {
                let t = ev.event_time();
                self.events
                    .iter()
                    .any(|x| x.is_curve() && x.time() <= t && t < x.curve_end())
            }
        };
        if clash {
            return Err(Refusal::NotSupported("AudioParam event overlaps a setValueCurveAtTime interval"));
        }
        Ok(())
    }

    /// Evaluate the W3C intrinsic value at timestamp `t` (seconds).
    pub fn intrinsic_value_at(&self, t: f64) -> f32 {
        self.value_at(t)
    }

    #[inline]
    fn value_at(&self, t: f64) -> f32 {
        self.value_in(self.events.len(), t)
    }

    /// The intrinsic value at `t` of the timeline made of the first `len` events.
    fn value_in(&self, len: usize, t: f64) -> f32 {
        let ev = &self.events[..len];
        let idx = ev.partition_point(|e| e.time() <= t);
        if idx > 0 {
            let prev = &ev[idx - 1];
            if let ParamEvent::SetValueCurve { values, start_time, duration } = &prev.ev {
                // A running curve wins over the ramp that follows it.
                if t < prev.curve_end() {
                    return eval_curve(values, *start_time, *duration, t);
                }
            }
        }
        if let Some(next) = ev.get(idx) {
            let ramp = match next.ev {
                ParamEvent::LinearRamp { value, end_time } => Some((false, value, end_time)),
                ParamEvent::ExponentialRamp { value, end_time } => Some((true, value, end_time)),
                _ => None,
            };
            if let Some((exponential, v1, t1)) = ramp {
                let (t0, v0) = match idx {
                    0 => next.from.unwrap_or((t, self.current_value)),
                    _ => self.end_state(idx - 1),
                };
                return if exponential {
                    eval_exponential_ramp(v0, t0, v1, t1, t)
                } else {
                    eval_linear_ramp(v0, t0, v1, t1, t)
                };
            }
        }
        if idx == 0 {
            return self.current_value;
        }
        let prev = &ev[idx - 1];
        match &prev.ev {
            ParamEvent::SetValue { value, .. }
            | ParamEvent::LinearRamp { value, .. }
            | ParamEvent::ExponentialRamp { value, .. } => *value,
            ParamEvent::SetValueCurve { values, start_time, duration } => {
                eval_curve(values, *start_time, *duration, prev.curve_end())
            }
            ParamEvent::SetTarget { target, start_time, time_constant } => {
                eval_target(self.target_start(idx - 1), *target, *start_time, *time_constant, t)
            }
            ParamEvent::CancelAndHold { cancel_time } => self.value_in(idx - 1, *cancel_time),
        }
    }

    /// V0 of the `SetTarget` at `i`: the value the events before it give at its start.
    fn target_start(&self, i: usize) -> f32 {
        if let Some((_, v0)) = self.events[i].from {
            return v0;
        }
        match i {
            0 => self.current_value,
            _ => self.value_in(i, self.events[i].time()),
        }
    }

    /// `(time, value)` where the event at `i` leaves the value for a ramp that follows it.
    fn end_state(&self, i: usize) -> (f64, f32) {
        let e = &self.events[i];
        match &e.ev {
            ParamEvent::SetValue { value, time } => (*time, *value),
            ParamEvent::LinearRamp { value, end_time }
            | ParamEvent::ExponentialRamp { value, end_time } => (*end_time, *value),
            ParamEvent::SetValueCurve { values, start_time, duration } => {
                let end = e.curve_end();
                (end, eval_curve(values, *start_time, *duration, end))
            }
            ParamEvent::SetTarget { start_time, .. } => (*start_time, self.target_start(i)),
            ParamEvent::CancelAndHold { cancel_time } => (*cancel_time, self.value_in(i, *cancel_time)),
        }
    }

    /// Compute the block of `out.len()` samples starting at `start_frame` at `sample_rate`. A
    /// k-rate param holds the value of its render quantum's first frame through the quantum.
    ///
    /// Adds `modulation` (the param's connected inputs), flushes NaN to `defaultValue` and
    /// clamps to `[min_value, max_value]`. Returns `true` when the quantum holds one value
    /// (k-rate, or a-rate with no input and no automation changing inside it).
    /// Set the context's render quantum, which a k-rate value holds for.
    pub fn set_quantum(&mut self, frames: usize) {
        self.quantum = frames.max(1) as u64;
    }

    pub fn compute_quantum(
        &mut self,
        start_frame: u64,
        sample_rate: f32,
        modulation: Option<&[f32]>,
        out: &mut [f32],
        retire_curve: &mut impl CurveSink,
    ) -> bool {
        let sr = sample_rate as f64;
        let t_start = start_frame as f64 / sr;
        let t_end = (start_frame + out.len() as u64) as f64 / sr;
        let constant = if self.automation_rate == AutomationRate::KRate {
            let into = start_frame % self.quantum;
            if into == 0 || self.held.0 != start_frame - into {
                self.held = (start_frame - into, self.computed(self.value_at(t_start), modulation.map_or(0.0, |m| m[0])));
            }
            out.fill(self.held.1);
            true
        } else if modulation.is_none() && self.is_constant_over(t_start, t_end) {
            out.fill(self.computed(self.value_at(t_start), 0.0));
            true
        } else {
            for (i, o) in out.iter_mut().enumerate() {
                let t = (start_frame + i as u64) as f64 / sr;
                *o = self.computed(self.value_at(t), modulation.map_or(0.0, |m| m[i]));
            }
            false
        };
        self.advance(t_end, retire_curve);
        constant
    }

    /// A live worklet may mix its input on the worker. Send intrinsic values before
    /// clamping, but advance the timeline on the mixer along with all other params.
    pub(crate) fn intrinsic_quantum(
        &mut self, frame: u64, sample_rate: f32, out: &mut [f32],
        retire_curve: &mut impl CurveSink,
    ) -> usize {
        let len = if self.automation_rate == AutomationRate::KRate { 1 } else { out.len() };
        for (i, value) in out[..len].iter_mut().enumerate() {
            *value = self.value_at((frame + i as u64) as f64 / sample_rate as f64);
        }
        self.advance((frame + out.len() as u64) as f64 / sample_rate as f64, retire_curve);
        len
    }

    /// W3C computedValue: intrinsic value plus input; NaN becomes `defaultValue`.
    #[inline]
    fn computed(&self, intrinsic: f32, input: f32) -> f32 {
        Self::constrain(intrinsic + input, self.default_value, self.min_value, self.max_value)
    }

    pub(crate) fn constrain(value: f32, default: f32, min: f32, max: f32) -> f32 {
        if value.is_nan() { default } else { value.max(min).min(max) }
    }

    /// True if no automation changes the value inside `[t_start, t_end)`.
    fn is_constant_over(&self, t_start: f64, t_end: f64) -> bool {
        let idx = self.events.partition_point(|e| e.time() <= t_start);
        if let Some(next) = self.events.get(idx) {
            if next.time() < t_end || next.ev.is_ramp() {
                return false;
            }
        }
        let Some(prev) = idx.checked_sub(1).map(|p| &self.events[p]) else { return true };
        match prev.ev {
            ParamEvent::SetTarget { time_constant, .. } => time_constant == 0.0,
            ParamEvent::SetValueCurve { .. } => t_start >= prev.curve_end(),
            _ => true,
        }
    }

    /// Moves the param's time to `t_done`: fixes the start value of every due `SetTarget`,
    /// drops each event a later due event supersedes, and updates `value`. A superseded event no
    /// longer shapes the value, so one whose curve finds no room stays until there is some.
    fn advance(&mut self, t_done: f64, retire_curve: &mut impl CurveSink) {
        for i in 0..self.events.len() {
            if self.events[i].time() > t_done {
                break;
            }
            if matches!(self.events[i].ev, ParamEvent::SetTarget { .. }) && self.events[i].from.is_none() {
                let v0 = self.target_start(i);
                self.events[i].from = Some((self.events[i].time(), v0));
            }
        }
        let mut done = 0;
        let mut room = None;
        while done + 1 < self.events.len() && self.events[done + 1].time() < t_done {
            if self.events[done].is_curve() {
                let room = room.get_or_insert_with(|| retire_curve.room());
                if *room == 0 {
                    break;
                }
                *room -= 1;
            }
            done += 1;
        }
        if done > 0 {
            for e in self.events.drain(..done) {
                retire_event(e.ev, retire_curve);
            }
            self.publish();
        }
        self.now = t_done;
        self.last_computed = self.value_at(t_done);
    }
}

/// Hand over what a removed event owns.
pub(crate) fn retire_event(event: ParamEvent, retire: &mut impl CurveSink) {
    if let ParamEvent::SetValueCurve { values, .. } = event {
        retire.take(values);
    }
}

fn validate_event(event: &ParamEvent) -> Result<(), Refusal> {
    match event {
        ParamEvent::SetValue { value, time } => {
            if !value.is_finite() || !time.is_finite() || *time < 0.0 {
                return Err(Refusal::Range("invalid SetValue arguments"));
            }
        }
        ParamEvent::LinearRamp { value, end_time } => {
            if !value.is_finite() || !end_time.is_finite() || *end_time < 0.0 {
                return Err(Refusal::Range("invalid LinearRamp arguments"));
            }
        }
        ParamEvent::ExponentialRamp { value, end_time } => {
            if !value.is_finite() || *value == 0.0 || !end_time.is_finite() || *end_time < 0.0 {
                return Err(Refusal::Range(
                    "invalid ExponentialRamp arguments (value must be finite non-zero, endTime >= 0)",
                ));
            }
        }
        ParamEvent::SetTarget {
            target,
            start_time,
            time_constant,
        } => {
            if !target.is_finite()
                || !start_time.is_finite()
                || *start_time < 0.0
                || !time_constant.is_finite()
                || *time_constant < 0.0
            {
                return Err(Refusal::Range("invalid SetTarget arguments"));
            }
        }
        ParamEvent::SetValueCurve {
            values,
            start_time,
            duration,
        } => {
            if values.len() < 2 {
                return Err(Refusal::InvalidState("SetValueCurve requires at least 2 values"));
            }
            if !start_time.is_finite()
                || *start_time < 0.0
                || !duration.is_finite()
                || *duration <= 0.0
                || values.iter().any(|v| !v.is_finite())
            {
                return Err(Refusal::Range("invalid SetValueCurve arguments"));
            }
        }
        ParamEvent::CancelAndHold { cancel_time } => {
            if !cancel_time.is_finite() || *cancel_time < 0.0 {
                return Err(Refusal::Range("invalid CancelAndHold time"));
            }
        }
    }
    Ok(())
}

/// Linear ramp in the reference engines' float arithmetic, `v0 + (v1 - v0) * f32((t - t0) * k)`,
/// so a ramp and the same ramp built as default value plus a connected input agree exactly.
#[inline]
fn eval_linear_ramp(v0: f32, t0: f64, v1: f32, t1: f64, t: f64) -> f32 {
    if t1 <= t0 || t >= t1 {
        return v1;
    }
    let frac = ((t - t0) * (1.0 / (t1 - t0))).max(0.0) as f32;
    v0 + (v1 - v0) * frac
}

#[inline]
fn eval_exponential_ramp(v0: f32, t0: f64, v1: f32, t1: f64, t: f64) -> f32 {
    if t1 <= t0 || t >= t1 {
        return v1;
    }
    if v0 == 0.0 || (v0 > 0.0) != (v1 > 0.0) {
        return v0;
    }
    let frac = ((t - t0) / (t1 - t0)).clamp(0.0, 1.0);
    ((v0 as f64) * (v1 as f64 / v0 as f64).det_powf(frac)) as f32
}

#[inline]
fn eval_target(v0: f32, target: f32, start: f64, time_constant: f64, t: f64) -> f32 {
    if time_constant == 0.0 {
        return target;
    }
    let decay = (-(t - start) / time_constant).det_exp();
    (target as f64 + (v0 as f64 - target as f64) * decay) as f32
}

/// W3C curve value: `k = floor((N-1)/D * (t-T0))`, interpolating `values[k]..values[k+1]`.
#[inline]
fn eval_curve(values: &[f32], start_time: f64, duration: f64, t: f64) -> f32 {
    let n = values.len();
    if n == 0 {
        return 0.0;
    }
    if t <= start_time {
        return values[0];
    }
    if t >= start_time + duration || n == 1 {
        return values[n - 1];
    }
    let pos = (n - 1) as f64 / duration * (t - start_time);
    let k = pos.floor() as usize;
    if k >= n - 1 {
        return values[n - 1];
    }
    (values[k] as f64 + (values[k + 1] as f64 - values[k] as f64) * (pos - k as f64)) as f32
}

#[cfg(test)]
mod tests {
    use super::*;

    const SR: f32 = 128.0;
    use crate::RENDER_QUANTUM_FRAMES;
    const Q: u64 = RENDER_QUANTUM_FRAMES as u64;

    fn param(default: f32) -> AudioParamState {
        AudioParamState::new(default, -1e9, 1e9, AutomationRate::ARate, false, 1024)
    }

    fn at(frame: u64) -> f64 {
        frame as f64 / SR as f64
    }

    /// Renders quanta up to `frames` and answers every sample and each quantum's constancy.
    fn render(p: &mut AudioParamState, from: u64, frames: u64) -> (Vec<f32>, Vec<bool>) {
        let (mut out, mut constant, mut buf) = (Vec::new(), Vec::new(), [0.0; RENDER_QUANTUM_FRAMES]);
        let mut frame = from;
        while frame < from + frames {
            constant.push(p.compute_quantum(frame, SR, None, &mut buf, &mut drop));
            out.extend_from_slice(&buf);
            frame += Q;
        }
        (out, constant)
    }

    #[test]
    fn timeline_follows_w3c_insertion_and_evaluation_rules() {
        // Retrospective: a setValueAtTime in the past lands at the current time.
        let mut p = param(1.0);
        render(&mut p, 0, Q);
        p.schedule_event(ParamEvent::SetValue { value: 0.0, time: at(64) }, at(Q)).unwrap();
        p.schedule_event(ParamEvent::LinearRamp { value: 128.0, end_time: at(3 * Q) }, at(Q)).unwrap();
        let (out, _) = render(&mut p, Q, Q);
        assert_eq!((out[0], out[64]), (0.0, 32.0), "retrospective setValue starts the ramp now");

        // A ramp added after its predecessor passed still starts from that event.
        let mut p = param(1.0);
        p.set_value_at_time(1.0, at(64)).unwrap();
        render(&mut p, 0, 4 * Q);
        p.schedule_event(ParamEvent::LinearRamp { value: 2.0, end_time: at(1088) }, at(512)).unwrap();
        let (out, _) = render(&mut p, 4 * Q, Q);
        assert_eq!(out[0], 1.4375, "inserted ramp starts at the earlier setValue");

        // Events at one time keep their order (the last one wins there); a curve may start on
        // another event.
        let mut p = param(0.0);
        for v in [99.0, 1.0] {
            p.set_value_at_time(v, at(Q)).unwrap();
        }
        for v in [99.0, 3.0] {
            p.exponential_ramp_to_value_at_time(v, at(3 * Q), 0.0).unwrap();
        }
        p.set_value_curve_at_time([3.0, 4.0].into(), at(3 * Q), at(Q)).unwrap();
        assert_eq!(p.event_count(), 5, "events at one time are all kept");
        assert_eq!(p.intrinsic_value_at(at(Q) - 1e-9), 0.0, "before the setValues");
        let inside = p.set_value_at_time(7.0, at(3 * Q + 5));
        assert!(matches!(inside, Err(AudioError::NotSupported(_))), "events inside a curve are refused");
        p.set_value_at_time(5.0, at(4 * Q)).unwrap();
        p.set_value_curve_at_time([5.0, 6.0].into(), at(4 * Q), at(Q)).unwrap();
        let (out, _) = render(&mut p, 0, 6 * Q);
        assert_eq!((out[Q as usize], out[3 * Q as usize]), (1.0, 3.0), "the last event at a time wins");
        assert!(out[3 * Q as usize - 1] > 50.0, "the first ramp at a time shapes the approach");
        assert_eq!(out[(4 * Q) as usize], 5.0, "a touching curve starts at its start value");
        assert_eq!(out[(5 * Q + 10) as usize], 6.0, "a curve holds its last value");

        // setTarget after setTarget inside one quantum keeps V0 across the quantum boundary.
        let mut p = param(0.0);
        let target1 = 1.0 / (1.0 - (-1.0f64).det_exp()) as f32;
        let tc = 1.0 / SR as f64;
        p.set_target_at_time(target1, at(125), tc).unwrap();
        p.set_target_at_time(0.0, at(126), tc).unwrap();
        let (out, _) = render(&mut p, 0, 2 * Q);
        assert!((out[126] - 1.0).abs() < 1e-6, "V0 of the second target is the first one's value");
        assert!((out[128] - out[126] * (-2.0f32).det_exp()).abs() < 1e-6, "V0 survives the prune");
    }

    #[test]
    fn cancel_and_hold_rendering_and_param_sizes() {
        // cancelAndHold inside a curve cuts it there; a curve starting at the cancel time goes.
        let mut p = param(0.0);
        p.set_value_curve_at_time([1.0, 0.0].into(), 0.01, 0.49).unwrap();
        p.cancel_and_hold_at_time(0.25, &mut drop).unwrap();
        let hold = 1.0 - 0.24 / 0.49;
        assert!((p.intrinsic_value_at(0.4) as f64 - hold).abs() < 1e-7, "cut curve holds");
        p.linear_ramp_to_value_at_time(2.0, 0.5, 0.0).unwrap();
        assert!((p.intrinsic_value_at(0.375) as f64 - (hold + 2.0) / 2.0).abs() < 1e-6, "ramp from hold");
        let mut p = param(0.5);
        p.set_value_at_time(0.5, 0.0).unwrap();
        p.set_value_curve_at_time([-1.0, 1.0].into(), 0.25, 0.1).unwrap();
        p.cancel_and_hold_at_time(0.25, &mut drop).unwrap();
        assert_eq!(p.intrinsic_value_at(0.3), 0.5, "curve starting at the cancel time is removed");

        // A running ramp is truncated at the cancel time; setTarget holds its value there.
        let mut p = param(0.0);
        p.set_value_at_time(0.0, 0.0).unwrap();
        p.linear_ramp_to_value_at_time(1.0, 1.0, 0.0).unwrap();
        p.cancel_and_hold_at_time(0.5, &mut drop).unwrap();
        assert_eq!((p.intrinsic_value_at(0.25), p.intrinsic_value_at(0.75)), (0.25, 0.5));
        let mut p = param(1.0);
        p.set_target_at_time(0.0, 0.0, 1.0).unwrap();
        p.cancel_and_hold_at_time(1.0, &mut drop).unwrap();
        let held = (-1.0f64).det_exp() as f32;
        assert_eq!((p.intrinsic_value_at(1.0), p.intrinsic_value_at(5.0)), (held, held));

        // NaN input flushes to the default; infinities clamp.
        let mut p = AudioParamState::new(1.0, -10.0, 10.0, AutomationRate::ARate, false, 8);
        let (mut out, mut input) = ([0.0; RENDER_QUANTUM_FRAMES], [f32::NAN; RENDER_QUANTUM_FRAMES]);
        input[1] = f32::INFINITY;
        p.compute_quantum(0, SR, Some(&input), &mut out, &mut drop);
        assert_eq!((out[0], out[1]), (1.0, 10.0), "NaN -> default, inf -> max");

        // Worklet param sizes: an event at a quantum's end does not vary that quantum.
        let mut p = param(0.0);
        render(&mut p, 0, Q);
        p.schedule_event(ParamEvent::SetValue { value: 1.0, time: at(Q) }, at(Q)).unwrap();
        p.schedule_event(ParamEvent::SetValue { value: 0.0, time: at(2 * Q) }, at(Q)).unwrap();
        p.schedule_event(ParamEvent::LinearRamp { value: 1.0, end_time: at(448) }, at(Q)).unwrap();
        let (_, constant) = render(&mut p, Q, 5 * Q);
        assert_eq!(constant, [true, false, false, true, true], "array sizes 1,128,128,1,1");

        // `.value = v` during automation schedules setValueAtTime(v, now).
        p.set_value(3.0);
        let (out, _) = render(&mut p, 6 * Q, Q);
        assert_eq!((p.value(), out[0]), (3.0, 3.0));
    }
}
