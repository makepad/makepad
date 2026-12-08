//! W3C §1.5 `AudioParam` a-rate / k-rate automation timeline.
//!
//! Supports all six W3C scheduling primitives:
//! - `setValueAtTime`
//! - `linearRampToValueAtTime`
//! - `exponentialRampToValueAtTime`
//! - `setTargetAtTime`
//! - `setValueCurveAtTime` (with `[start, start + duration]` overlap rejection)
//! - `cancelScheduledValues` and `cancelAndHoldAtTime`
//!
//! Zero audio-thread heap deallocations: evicted `SetValueCurve` `Arc<[f32]>` payloads are
//! handed back to a caller-supplied retirement sink instead of being dropped in place.

use crate::{AudioError, RENDER_QUANTUM_FRAMES};
use std::sync::Arc;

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
    /// Primary event timestamp used for ascending timeline ordering.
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
}

/// Complete state of a single `AudioParam`.
#[derive(Clone, Debug)]
pub struct AudioParamState {
    pub default_value: f32,
    pub min_value: f32,
    pub max_value: f32,
    pub current_value: f32,
    pub automation_rate: AutomationRate,
    pub rate_fixed: bool,
    events: Vec<ParamEvent>,
    max_events: usize,
    last_computed: f32,
    last_computed_time: f64,
    anchor_time: f64,
    anchor_value: f32,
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
            events: Vec::with_capacity(cap.min(64)),
            max_events: cap,
            last_computed: default_value,
            last_computed_time: 0.0,
            anchor_time: 0.0,
            anchor_value: default_value,
        }
    }

    /// Set automation rate, rejecting changes when `rate_fixed` is true.
    pub fn set_automation_rate(&mut self, rate: AutomationRate) -> Result<(), AudioError> {
        if self.rate_fixed && rate != self.automation_rate {
            return Err(AudioError::InvalidState(
                "automationRate is fixed for this AudioParam".into(),
            ));
        }
        self.automation_rate = rate;
        Ok(())
    }

    /// Direct `.value = v` setter. Updates intrinsic baseline immediately.
    pub fn set_value(&mut self, value: f32) {
        if value.is_finite() {
            self.current_value = value;
            if self.events.is_empty() {
                self.last_computed = value;
                self.anchor_value = value;
            }
        }
    }

    pub fn value(&self) -> f32 {
        self.last_computed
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
        validate_event(&event)?;
        if self.events.len() >= self.max_events {
            return Err(AudioError::QuotaExceeded(format!(
                "AudioParam automation queue reached limit {}",
                self.max_events
            )));
        }

        // Check curve overlap rules (W3C §1.5.3.5).
        self.check_curve_overlap(&event)?;

        match &event {
            ParamEvent::LinearRamp { end_time, .. }
            | ParamEvent::ExponentialRamp { end_time, .. } => {
                let end_t = *end_time;
                // Find insertion index (stable order after events with time <= end_t).
                let idx = self.events.partition_point(|e| e.event_time() <= end_t);
                if idx == 0 {
                    // No prior event: anchor ramp at current_context_time with current value.
                    self.anchor_time = current_context_time.min(end_t);
                    self.anchor_value = self.current_value;
                } else if let ParamEvent::SetTarget { start_time, .. } = self.events[idx - 1] {
                    // Per W3C §1.5.3, a ramp following an open SetTarget begins at
                    // max(current_context_time, setTarget.start_time) with the evaluated value.
                    let t_anchor = current_context_time.max(start_time).min(end_t);
                    let v_anchor = self.intrinsic_value_at(t_anchor);
                    if self.events.len() + 1 > self.max_events {
                        return Err(AudioError::QuotaExceeded(
                            "AudioParam automation queue full".into(),
                        ));
                    }
                    self.events.insert(
                        idx,
                        ParamEvent::SetValue {
                            value: v_anchor,
                            time: t_anchor,
                        },
                    );
                    self.events.insert(idx + 1, event);
                    return Ok(());
                }
                self.events.insert(idx, event);
                Ok(())
            }
            ParamEvent::CancelAndHold { cancel_time } => {
                self.cancel_and_hold_at_time(*cancel_time, &mut |_| {})
            }
            _ => {
                let t = event.event_time();
                let idx = self.events.partition_point(|e| e.event_time() <= t);
                self.events.insert(idx, event);
                Ok(())
            }
        }
    }

    pub fn set_value_at_time(&mut self, value: f32, start_time: f64) -> Result<(), AudioError> {
        self.schedule_event(
            ParamEvent::SetValue {
                value,
                time: start_time,
            },
            0.0,
        )
    }

    pub fn linear_ramp_to_value_at_time(
        &mut self,
        value: f32,
        end_time: f64,
        current_context_time: f64,
    ) -> Result<(), AudioError> {
        self.schedule_event(
            ParamEvent::LinearRamp { value, end_time },
            current_context_time,
        )
    }

    pub fn exponential_ramp_to_value_at_time(
        &mut self,
        value: f32,
        end_time: f64,
        current_context_time: f64,
    ) -> Result<(), AudioError> {
        self.schedule_event(
            ParamEvent::ExponentialRamp { value, end_time },
            current_context_time,
        )
    }

    pub fn set_target_at_time(
        &mut self,
        target: f32,
        start_time: f64,
        time_constant: f64,
    ) -> Result<(), AudioError> {
        self.schedule_event(
            ParamEvent::SetTarget {
                target,
                start_time,
                time_constant,
            },
            0.0,
        )
    }

    pub fn set_value_curve_at_time(
        &mut self,
        values: Arc<[f32]>,
        start_time: f64,
        duration: f64,
    ) -> Result<(), AudioError> {
        self.schedule_event(
            ParamEvent::SetValueCurve {
                values,
                start_time,
                duration,
            },
            0.0,
        )
    }

    /// W3C `cancelScheduledValues(cancelTime)`: removes every event with `time >= cancel_time`
    /// and any `SetValueCurve` whose interval extends past `cancel_time`.
    pub fn cancel_scheduled_values(
        &mut self,
        cancel_time: f64,
        retire_curve: &mut impl FnMut(Arc<[f32]>),
    ) -> Result<(), AudioError> {
        if !cancel_time.is_finite() || cancel_time < 0.0 {
            return Err(AudioError::Range(format!(
                "invalid cancelTime {cancel_time}"
            )));
        }
        let mut i = 0;
        while i < self.events.len() {
            let remove = match &self.events[i] {
                ParamEvent::SetValueCurve {
                    start_time,
                    duration,
                    ..
                } => *start_time >= cancel_time || (*start_time + *duration) > cancel_time,
                ev => ev.event_time() >= cancel_time,
            };
            if remove {
                if let ParamEvent::SetValueCurve { values, .. } = self.events.remove(i) {
                    retire_curve(values);
                }
            } else {
                i += 1;
            }
        }
        Ok(())
    }

    /// W3C `cancelAndHoldAtTime(cancelTime)`: freezes any in-progress automation at
    /// `cancel_time` and removes all events scheduled after `cancel_time`.
    pub fn cancel_and_hold_at_time(
        &mut self,
        cancel_time: f64,
        retire_curve: &mut impl FnMut(Arc<[f32]>),
    ) -> Result<(), AudioError> {
        if !cancel_time.is_finite() || cancel_time < 0.0 {
            return Err(AudioError::Range(format!(
                "invalid cancelTime {cancel_time}"
            )));
        }
        let hold_val = self.intrinsic_value_at(cancel_time);
        let idx = self.events.partition_point(|e| e.event_time() <= cancel_time);

        // Check whether an in-progress event crosses `cancel_time`.
        let mut keep_end = idx;
        let mut replacement: Option<ParamEvent> = None;

        if idx < self.events.len() {
            match &self.events[idx] {
                ParamEvent::LinearRamp { .. } => {
                    replacement = Some(ParamEvent::LinearRamp {
                        value: hold_val,
                        end_time: cancel_time,
                    });
                }
                ParamEvent::ExponentialRamp { .. } => {
                    replacement = Some(if hold_val != 0.0 {
                        ParamEvent::ExponentialRamp {
                            value: hold_val,
                            end_time: cancel_time,
                        }
                    } else {
                        ParamEvent::SetValue {
                            value: hold_val,
                            time: cancel_time,
                        }
                    });
                }
                _ => {}
            }
        }

        // Check if the event immediately before `idx` is an ongoing SetValueCurve or SetTarget.
        let mut need_cancel_marker = false;
        if replacement.is_none() && idx > 0 {
            match &self.events[idx - 1] {
                ParamEvent::SetValueCurve {
                    start_time,
                    duration,
                    ..
                } if cancel_time < *start_time + *duration => {
                    need_cancel_marker = true;
                }
                ParamEvent::SetTarget { .. } => {
                    replacement = Some(ParamEvent::SetValue {
                        value: hold_val,
                        time: cancel_time,
                    });
                }
                _ => {}
            }
        }

        // Drop all events at indices >= keep_end, retiring curve payloads off-thread.
        while self.events.len() > keep_end {
            if let Some(ParamEvent::SetValueCurve { values, .. }) = self.events.pop() {
                retire_curve(values);
            }
        }

        if let Some(ev) = replacement {
            self.events.push(ev);
        } else if need_cancel_marker {
            self.events.push(ParamEvent::CancelAndHold { cancel_time });
        } else if keep_end == 0 {
            // Cancelled before any event: hold current value at cancel_time.
            let _ = &mut keep_end;
        }
        Ok(())
    }

    fn check_curve_overlap(&self, new_ev: &ParamEvent) -> Result<(), AudioError> {
        match new_ev {
            ParamEvent::SetValueCurve {
                start_time,
                duration,
                ..
            } => {
                let new_start = *start_time;
                let new_end = new_start + *duration;
                for (i, ev) in self.events.iter().enumerate() {
                    let (ev_s, ev_e) = self.effective_interval(i, ev);
                    if ev_s <= new_end && new_start <= ev_e {
                        return Err(AudioError::NotSupported(
                            "SetValueCurve overlaps an existing AudioParam event".into(),
                        ));
                    }
                }
            }
            ParamEvent::CancelAndHold { .. } => {}
            _ => {
                let t = new_ev.event_time();
                for (i, ev) in self.events.iter().enumerate() {
                    if let ParamEvent::SetValueCurve { .. } = ev {
                        let (c_s, c_e) = self.effective_interval(i, ev);
                        if t >= c_s && t <= c_e {
                            return Err(AudioError::NotSupported(
                                "cannot schedule AudioParam event during SetValueCurve".into(),
                            ));
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn effective_interval(&self, i: usize, ev: &ParamEvent) -> (f64, f64) {
        match ev {
            ParamEvent::SetValueCurve {
                start_time,
                duration,
                ..
            } => {
                let mut end = *start_time + *duration;
                if let Some(ParamEvent::CancelAndHold { cancel_time }) = self.events.get(i + 1) {
                    end = end.min(*cancel_time);
                }
                (*start_time, end)
            }
            _ => {
                let t = ev.event_time();
                (t, t)
            }
        }
    }

    /// Evaluate the exact W3C §1.5.3 intrinsic value at timestamp `t` (seconds).
    pub fn intrinsic_value_at(&self, t: f64) -> f32 {
        self.eval_prefix_at(self.events.len(), t)
    }

    fn eval_prefix_at(&self, len: usize, t: f64) -> f32 {
        if len == 0 {
            return self.current_value;
        }
        let slice = &self.events[..len];
        let idx = slice.partition_point(|e| e.event_time() <= t);

        // If the immediately preceding event is an active SetValueCurve containing `t`,
        // evaluate the curve directly (before looking ahead at any later ramp).
        if idx > 0 {
            if let ParamEvent::SetValueCurve {
                values,
                start_time,
                duration,
            } = &slice[idx - 1]
            {
                if t < *start_time + *duration {
                    return eval_curve(values, *start_time, *duration, t);
                }
            }
        }

        // If the next event is a ramp (`end_time > t`), interpolate toward it.
        if idx < len && slice[idx].is_ramp() {
            let (t0, v0) = if idx == 0 {
                (self.anchor_time, self.anchor_value)
            } else {
                self.event_end_state(idx - 1)
            };
            if t <= t0 {
                return v0;
            }
            return match &slice[idx] {
                ParamEvent::LinearRamp { value, end_time } => {
                    eval_linear_ramp(v0, t0, *value, *end_time, t)
                }
                ParamEvent::ExponentialRamp { value, end_time } => {
                    eval_exponential_ramp(v0, t0, *value, *end_time, t)
                }
                _ => v0,
            };
        }

        if idx == 0 {
            return self.current_value;
        }

        match &slice[idx - 1] {
            ParamEvent::SetValue { value, .. }
            | ParamEvent::LinearRamp { value, .. }
            | ParamEvent::ExponentialRamp { value, .. } => *value,
            ParamEvent::SetValueCurve {
                values,
                start_time,
                duration,
            } => eval_curve(values, *start_time, *duration, t),
            ParamEvent::SetTarget {
                target,
                start_time,
                time_constant,
            } => {
                if *time_constant == 0.0 {
                    *target
                } else {
                    let v0 = self.eval_prefix_at(idx - 1, *start_time);
                    let decay = (-(t - *start_time) / *time_constant).exp();
                    (*target as f64 + (v0 as f64 - *target as f64) * decay) as f32
                }
            }
            ParamEvent::CancelAndHold { cancel_time } => {
                self.eval_prefix_at(idx - 1, *cancel_time)
            }
        }
    }

    /// Return `(end_time, end_value)` of `self.events[i]` to serve as a ramp's start anchor.
    fn event_end_state(&self, i: usize) -> (f64, f32) {
        match &self.events[i] {
            ParamEvent::SetValue { value, time } => (*time, *value),
            ParamEvent::LinearRamp { value, end_time }
            | ParamEvent::ExponentialRamp { value, end_time } => (*end_time, *value),
            ParamEvent::SetValueCurve {
                values,
                start_time,
                duration,
            } => (*start_time + *duration, *values.last().unwrap_or(&self.current_value)),
            ParamEvent::SetTarget { start_time, .. } => {
                (*start_time, self.eval_prefix_at(i, *start_time))
            }
            ParamEvent::CancelAndHold { cancel_time } => {
                (*cancel_time, self.eval_prefix_at(i, *cancel_time))
            }
        }
    }

    /// Compute 128 samples for the quantum starting at `start_frame` at `sample_rate`.
    ///
    /// Adds `modulation` (if `has_modulation` is true) and clamps to `[min_value, max_value]`.
    /// Returns `true` when all 128 output samples are identical (`out[0]`), enabling fast
    /// block-constant DSP paths.
    pub fn compute_quantum(
        &mut self,
        start_frame: u64,
        sample_rate: f32,
        modulation: Option<&[f32; RENDER_QUANTUM_FRAMES]>,
        out: &mut [f32; RENDER_QUANTUM_FRAMES],
        retire_curve: &mut impl FnMut(Arc<[f32]>),
    ) -> bool {
        let inv_sr = 1.0 / (sample_rate as f64);
        let t_start = start_frame as f64 * inv_sr;
        let t_end = (start_frame + RENDER_QUANTUM_FRAMES as u64) as f64 * inv_sr;

        let is_const = if self.automation_rate == AutomationRate::KRate {
            let intrinsic = self.intrinsic_value_at(t_start);
            let mod0 = modulation.map_or(0.0, |m| m[0]);
            let v = clamp_param(intrinsic + mod0, self.min_value, self.max_value);
            out.fill(v);
            self.last_computed = self.intrinsic_value_at(t_end);
            self.last_computed_time = t_end;
            true
        } else if modulation.is_none() && self.is_constant_over(t_start, t_end) {
            let intrinsic = self.intrinsic_value_at(t_start);
            let v = clamp_param(intrinsic, self.min_value, self.max_value);
            out.fill(v);
            self.last_computed = intrinsic;
            self.last_computed_time = t_end;
            true
        } else {
            let mut last_i = self.current_value;
            for i in 0..RENDER_QUANTUM_FRAMES {
                let t = (start_frame + i as u64) as f64 * inv_sr;
                let intrinsic = self.intrinsic_value_at(t);
                last_i = intrinsic;
                let m = modulation.map_or(0.0, |buf| buf[i]);
                out[i] = clamp_param(intrinsic + m, self.min_value, self.max_value);
            }
            self.last_computed = last_i;
            self.last_computed_time = t_end;
            false
        };

        self.prune_completed(t_end, retire_curve);
        is_const
    }

    /// True if no scheduled automation changes value inside `[t_start, t_end]`.
    fn is_constant_over(&self, t_start: f64, t_end: f64) -> bool {
        if self.events.is_empty() {
            return true;
        }
        let idx = self.events.partition_point(|e| e.event_time() <= t_start);
        // Any event strictly inside (t_start, t_end] changes value.
        if idx < self.events.len() && self.events[idx].event_time() <= t_end {
            return false;
        }
        // A future ramp straddling [t_start, t_end] is varying.
        if idx < self.events.len() && self.events[idx].is_ramp() {
            return false;
        }
        // A preceding SetTarget or still-running SetValueCurve is varying.
        if idx > 0 {
            match &self.events[idx - 1] {
                ParamEvent::SetTarget { time_constant, .. } if *time_constant > 0.0 => {
                    return false;
                }
                ParamEvent::SetValueCurve {
                    start_time,
                    duration,
                    ..
                } if t_start < *start_time + *duration => {
                    return false;
                }
                _ => {}
            }
        }
        true
    }

    /// Collapse strictly completed leading events into `current_value` so the event list
    /// stays small and direct `.value = x` mutations after completed events take effect.
    fn prune_completed(&mut self, t_done: f64, retire_curve: &mut impl FnMut(Arc<[f32]>)) {
        while !self.events.is_empty() {
            let can_pop = match &self.events[0] {
                ParamEvent::SetTarget { .. } => {
                    // Only pop SetTarget if superseded by a later non-ramp completed event.
                    self.events
                        .get(1)
                        .is_some_and(|next| !next.is_ramp() && next.end_time() <= t_done)
                }
                ev => {
                    if ev.end_time() > t_done {
                        false
                    } else {
                        // Keep as anchor if the immediate next event is a future ramp.
                        !self
                            .events
                            .get(1)
                            .is_some_and(|next| next.is_ramp() && next.event_time() > t_done)
                    }
                }
            };
            if !can_pop {
                break;
            }
            let end_val = self.event_end_state(0).1;
            self.current_value = end_val;
            let removed = self.events.remove(0);
            if let ParamEvent::SetValueCurve { values, .. } = removed {
                retire_curve(values);
            }
        }
    }
}

fn validate_event(event: &ParamEvent) -> Result<(), AudioError> {
    match event {
        ParamEvent::SetValue { value, time } => {
            if !value.is_finite() || !time.is_finite() || *time < 0.0 {
                return Err(AudioError::Range("invalid SetValue arguments".into()));
            }
        }
        ParamEvent::LinearRamp { value, end_time } => {
            if !value.is_finite() || !end_time.is_finite() || *end_time < 0.0 {
                return Err(AudioError::Range("invalid LinearRamp arguments".into()));
            }
        }
        ParamEvent::ExponentialRamp { value, end_time } => {
            if !value.is_finite() || *value == 0.0 || !end_time.is_finite() || *end_time < 0.0 {
                return Err(AudioError::Range(
                    "invalid ExponentialRamp arguments (value must be finite non-zero, endTime >= 0)"
                        .into(),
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
                return Err(AudioError::Range("invalid SetTarget arguments".into()));
            }
        }
        ParamEvent::SetValueCurve {
            values,
            start_time,
            duration,
        } => {
            if values.len() < 2 {
                return Err(AudioError::InvalidState(
                    "SetValueCurve requires at least 2 values".into(),
                ));
            }
            if !start_time.is_finite()
                || *start_time < 0.0
                || !duration.is_finite()
                || *duration <= 0.0
                || values.iter().any(|v| !v.is_finite())
            {
                return Err(AudioError::Range("invalid SetValueCurve arguments".into()));
            }
        }
        ParamEvent::CancelAndHold { cancel_time } => {
            if !cancel_time.is_finite() || *cancel_time < 0.0 {
                return Err(AudioError::Range("invalid CancelAndHold time".into()));
            }
        }
    }
    Ok(())
}

#[inline]
fn clamp_param(v: f32, min_v: f32, max_v: f32) -> f32 {
    if !v.is_finite() {
        0.0f32.clamp(min_v, max_v)
    } else {
        v.clamp(min_v, max_v)
    }
}

#[inline]
fn eval_linear_ramp(v0: f32, t0: f64, v1: f32, t1: f64, t: f64) -> f32 {
    if t1 <= t0 {
        return v1;
    }
    let frac = ((t - t0) / (t1 - t0)).clamp(0.0, 1.0);
    (v0 as f64 + (v1 as f64 - v0 as f64) * frac) as f32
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
    ((v0 as f64) * (v1 as f64 / v0 as f64).powf(frac)) as f32
}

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
    let pos = ((t - start_time) / duration) * (n - 1) as f64;
    let idx = (pos.floor() as usize).min(n - 2);
    let frac = pos - idx as f64;
    (values[idx] as f64 + (values[idx + 1] as f64 - values[idx] as f64) * frac) as f32
}
