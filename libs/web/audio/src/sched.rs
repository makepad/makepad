//! Start/stop scheduling shared by the `AudioScheduledSourceNode`s, in sub-sample frame units.
//!
//! A frame `k` (context time `k / sampleRate`) plays when `start <= k < stop`. A source that plays
//! for part of a quantum is actively processing for that quantum (W3C §AudioNode lifetime).

use crate::{AudioError, RENDER_QUANTUM_FRAMES};

/// A context time in frames. `n / sampleRate` rarely round-trips exactly, so a time within a
/// millionth of a frame of an integer frame is that frame.
#[inline]
pub(crate) fn time_to_frame(t: f64, sample_rate: f64) -> f64 {
    let f = t * sample_rate;
    let r = f.round();
    if (f - r).abs() < 1e-6 { r } else { f }
}

/// The frames of one quantum that a source plays.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Window {
    /// First playing frame within the quantum.
    pub first: usize,
    /// One past the last frame the schedule allows within the quantum.
    pub end: usize,
    /// Sub-sample distance from the start time to the first frame played since `start()`,
    /// in context frames (`0..1`); `None` once playback has begun in an earlier quantum.
    pub lead: Option<f64>,
    /// The stop time falls within or at the end of this quantum.
    pub stops: bool,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Schedule {
    start: Option<f64>,
    stop: Option<f64>,
    begun: bool,
    pub(crate) ended: bool,
    /// Whether the previous quantum played at least one frame.
    pub(crate) playing: bool,
}

impl Schedule {
    pub(crate) fn start(&mut self, when: f64, node: &str) -> Result<(), AudioError> {
        if !when.is_finite() || when < 0.0 {
            return Err(AudioError::Range(format!("{node}.start time must be >= 0")));
        }
        if self.start.is_some() {
            return Err(AudioError::InvalidState(format!("{node} cannot be started more than once")));
        }
        self.start = Some(when);
        Ok(())
    }

    pub(crate) fn stop(&mut self, when: f64) -> Result<(), AudioError> {
        if !when.is_finite() || when < 0.0 {
            return Err(AudioError::Range("stop time must be >= 0".into()));
        }
        if self.start.is_none() {
            return Err(AudioError::InvalidState("cannot call stop() before start()".into()));
        }
        self.stop = Some(when);
        Ok(())
    }

    pub(crate) fn is_active_or_pending(&self) -> bool {
        self.start.is_some() && !self.ended
    }

    /// End playback now (an empty buffer, a finished buffer, an elapsed duration).
    pub(crate) fn finish(&mut self) {
        self.ended = true;
    }

    /// The frames of the quantum at `frame` the schedule allows, or `None` when nothing plays
    /// in it. A stop time at or before the start time ends the source once its start arrives.
    pub(crate) fn window(&mut self, frame: u64, sample_rate: f64) -> Option<Window> {
        self.playing = false;
        let start = self.start?;
        if self.ended {
            return None;
        }
        let q0 = frame as f64;
        let q1 = q0 + RENDER_QUANTUM_FRAMES as f64;
        let start_f = time_to_frame(start, sample_rate);
        let first_abs = start_f.ceil().max(q0);
        let stop_f = self.stop.map(|s| time_to_frame(s, sample_rate));
        if first_abs >= q1 {
            return None;
        }
        let end_abs = stop_f.map_or(q1, |s| s.ceil().clamp(q0, q1));
        let stops = stop_f.is_some_and(|s| s <= q1);
        if stop_f.is_some_and(|s| s <= start_f) || end_abs <= first_abs {
            self.ended |= stops;
            return Some(Window { first: 0, end: 0, lead: None, stops });
        }
        // A start time already in the past plays from its offset now, not part-way in.
        let lead = (!self.begun).then(|| first_abs - start_f).map(|d| if d < 1.0 { d } else { 0.0 });
        self.begun = true;
        Some(Window { first: (first_abs - q0) as usize, end: (end_abs - q0) as usize, lead, stops })
    }

    /// Record what the quantum played: `played` frames and whether playback ended within it.
    pub(crate) fn finish_quantum(&mut self, played: bool, window_stops: bool) -> bool {
        self.playing = played;
        let fire = window_stops || self.ended;
        self.ended |= window_stops;
        fire
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_are_sub_sample_accurate_and_stop_ends_the_source() {
        let sr = 48_000.0;
        let mut s = Schedule::default();
        assert!(s.stop(0.0).is_err(), "stop before start");
        s.start(10.0 / sr, "Source").unwrap();
        s.stop(300.0 / sr).unwrap();
        assert!(s.start(0.0, "Source").is_err(), "start twice");
        let w = s.window(0, sr).unwrap();
        assert_eq!((w.first, w.end, w.lead, w.stops), (10, 128, Some(0.0), false));
        assert!(!s.finish_quantum(true, w.stops));
        let w = s.window(256, sr).unwrap();
        assert_eq!((w.first, w.end, w.lead, w.stops), (0, 44, None, true));
        assert!(s.finish_quantum(true, w.stops), "the stop quantum fires ended");
        assert!(s.window(384, sr).is_none() && !s.is_active_or_pending());

        let mut s = Schedule::default();
        s.start(33.1 / 32768.0, "Source").unwrap();
        let w = s.window(0, 32768.0).unwrap();
        assert_eq!(w.first, 34);
        assert!((w.lead.unwrap() - 0.9).abs() < 1e-9);

        // Stop before start: nothing plays, and the source ends once its start arrives.
        let mut s = Schedule::default();
        s.start(200.0 / sr, "Source").unwrap();
        s.stop(31.0 / sr).unwrap();
        assert!(s.window(0, sr).is_none());
        assert_eq!(s.window(128, sr).map(|w| (w.first, w.end)), Some((0, 0)));
        assert!(s.ended);
    }
}
