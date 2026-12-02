//! Sender-side rate estimation for one direction of a call path.

use std::collections::VecDeque;
use std::num::NonZeroU32;
use crate::session::{FEEDBACK_US, START_BPS, TRAIN_PACKETS};

const GROUP_US: u64 = 5_000;
const TREND_WINDOW: usize = 20;
const DELAY_WINDOW_US: u64 = 10_000_000;
pub(crate) const DELIVERY_WINDOW_US: u64 = 500_000;
const LOSS_INTERVAL_US: u64 = 300_000;
const LOSS_SEED_US: u64 = 2_000_000;
const LOSS_SEED_PACKETS: f64 = 50.0;
const LOSS_DECAY_US: f64 = 10_000_000.0;
const MIN_BPS: u64 = 16_000;

#[derive(Clone, Copy)]
struct Packet {
    send_us: u64,
    arrival_us: u64,
}

impl Packet {
    fn delay_us(self) -> i128 {
        i128::from(self.arrival_us) - i128::from(self.send_us)
    }

    // In arrival order, only back-to-back sends give a dispersion sample.
    fn back_to_back_gap(self, previous: Self) -> Option<u64> {
        let arrival_gap = self.arrival_us - previous.arrival_us;
        let send_gap = self.send_us.saturating_sub(previous.send_us);
        (send_gap <= arrival_gap / 4).then_some(arrival_gap)
    }
}

struct Trend {
    group_start_us: u64,
    group_first: Option<Packet>,
    previous_first: Option<Packet>,
    groups: u32,
    accumulated_us: f64,
    smoothed_us: f64,
    samples: VecDeque<(u64, f64)>,
    slope: f64,
    threshold: f64,
    above_since_us: Option<u64>,
    overuse: bool,
}

impl Trend {
    fn new() -> Self {
        Self {
            group_start_us: 0,
            group_first: None,
            previous_first: None,
            groups: 0,
            accumulated_us: 0.0,
            smoothed_us: 0.0,
            samples: VecDeque::with_capacity(TREND_WINDOW),
            slope: 0.0,
            threshold: 12.5,
            above_since_us: None,
            overuse: false,
        }
    }

    /// A group is measured by the first of its packets the receiver reports, in send order.
    /// What the group sends behind that packet is its own serialization: a late waker's
    /// catch-up, not a queue.
    fn record(&mut self, packet: Packet) {
        if let Some(first) = self.group_first {
            if packet.send_us.saturating_sub(self.group_start_us) <= GROUP_US {
                return;
            }
            self.finish_group(first);
        }
        self.group_first = Some(packet);
        self.group_start_us = packet.send_us;
    }

    fn finish_group(&mut self, first: Packet) {
        self.groups = (self.groups + 1).min(60);
        let Some(previous) = self.previous_first.replace(first) else { return };
        // The change in transit time is the arrival gap minus the send gap,
        // even when the receiver clock is behind or the packets reordered.
        self.accumulated_us += (first.delay_us() - previous.delay_us()) as f64;
        self.smoothed_us = 0.9 * self.smoothed_us + 0.1 * self.accumulated_us;
        if self.samples.len() == TREND_WINDOW {
            self.samples.pop_front();
        }
        self.samples.push_back((first.arrival_us, self.smoothed_us));
        let previous_slope = self.slope;
        self.slope = self.fit_slope();
        let modified = f64::from(self.groups) * self.slope * 4.0;
        if modified > self.threshold {
            let since = *self.above_since_us.get_or_insert(first.send_us);
            self.overuse = first.send_us.saturating_sub(since) > 10_000
                && self.slope >= previous_slope;
        } else {
            self.above_since_us = None;
            self.overuse = false;
        }

        let excess = modified.abs() - self.threshold;
        if excess <= 15.0 {
            let dt_ms = first.arrival_us.saturating_sub(previous.arrival_us) as f64 / 1_000.0;
            let k = if excess < 0.0 { 0.0087 } else { 0.039 };
            self.threshold = (self.threshold + k * excess * dt_ms).clamp(6.0, 600.0);
        }
    }

    fn fit_slope(&self) -> f64 {
        // Subtract a local origin before converting timestamps to floating point.
        let (arrival_origin, delay_origin) = self.samples[0];
        let (mut sx, mut sy, mut sxx, mut sxy) = (0.0, 0.0, 0.0, 0.0);
        for &(arrival, delay) in &self.samples {
            let x = (i128::from(arrival) - i128::from(arrival_origin)) as f64;
            let y = delay - delay_origin;
            sx += x;
            sy += y;
            sxx += x * x;
            sxy += x * y;
        }
        let n = self.samples.len() as f64;
        let variance = n * sxx - sx * sx;
        if variance > 0.0 { (n * sxy - sx * sy) / variance } else { 0.0 }
    }
}

struct LossSeed {
    since_us: u64,
    start_bps: f64,
    hold: bool,
}

#[derive(Clone, Copy, Default)]
struct LossSample {
    lost: u64,
    delivered: u64,
}

impl LossSample {
    fn packets(self) -> u128 {
        u128::from(self.lost) + u128::from(self.delivered)
    }

    fn total(self) -> f64 {
        self.packets() as f64
    }

    fn add(&mut self, other: Self) {
        self.lost = self.lost.saturating_add(other.lost);
        self.delivered = self.delivered.saturating_add(other.delivered);
    }

    fn log_likelihood_ratio(self, reference: f64, higher: f64) -> f64 {
        self.lost as f64 * (higher / reference).ln()
            + self.delivered as f64 * ((1.0 - higher) / (1.0 - reference)).ln()
    }
}

#[derive(Default)]
struct LossWatch {
    sum: f64,
    sample: LossSample,
    clean: LossSample,
    tainted: bool,
}

struct LossDip {
    at_us: u64,
    pre_estimate: f64,
    clear_bps: f64,
    pre_startup: bool,
    sent_bps: u64,
    cap: f64,
    confirmed: bool,
    reference: f64,
    high: LossSample,
    low: LossSample,
    sum: f64,
    skip: bool,
}

struct LossSuspect {
    sent_bps: u64,
    needed: u128,
    cleared: u128,
    // Level counts and sample time to restore if a random verdict alarms on retest.
    old_level: Option<(f64, f64, u64)>,
}

/// Cumulative loss decisions and delay backoffs on this estimator.
#[derive(Clone, Copy, Debug, Default)]
#[cfg_attr(test, derive(PartialEq, Eq))]
pub struct LossEvents {
    pub alarms: u32,
    pub random: u32,
    pub clean: u32,
    pub dirty: u32,
    pub suspects_set: u32,
    pub suspects_cleared: u32,
    /// Random verdicts whose retest restored the previous loss level.
    pub reverted: u32,
    /// Delay backoffs where the sender filled the estimate or the path spread the packets.
    pub tested_cuts: u32,
    /// Subset of tested cuts established by dispersion alone. The rest were filled.
    pub dispersed_cuts: u32,
    /// Delay backoffs where the delivered rate did not establish capacity.
    pub untested_cuts: u32,
    /// Overuse decisions attributed to a share-sound probe.
    pub failed_probes: u32,
    /// Startup trains rejected because their arrival stamps were skewed.
    pub discarded_trains: u32,
    /// Rounds abandoned after reports stopped advancing or too few opening packets arrived.
    pub unreported_trains: u32,
}

pub(crate) const TRAIN_ROUNDS: u8 = 3;
const AUDIO_ACTIVE_US: u64 = 100_000;
const STRETCH_RATIO: f64 = 4.0;
const BUNCH_ELEVATION_US: u64 = 20_000;

enum TrainSkew {
    Stretched { ratio: f64 },
    Bunched { elevation_us: u64 },
}

enum TrainOutcome {
    Pending,
    Measured { proposal: f64, service: Option<f64> },
    Discarded(TrainSkew),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TrainPhase {
    Idle,
    Pair,
    Rounds(u8),
    Done,
}

struct Round {
    serial: NonZeroU32,
    base_transit: Option<i128>,
    first_send_us: u64,
    // Sender time of the last send or report that accounted for another train hop.
    progress_us: u64,
    accounted: usize,
    heads: usize,
    packet_limit: usize,
    budget: usize,
    bytes: usize,
    sent: usize,
    seen: usize,
    lost: usize,
    first_arrival_us: u64,
    last_arrival_us: u64,
}

enum Allowance {
    Pace,
    TooLarge,
    Start(Round),
    Continue,
}

struct Train {
    phase: TrainPhase,
    next_serial: NonZeroU32,
    discards: u8,
    #[cfg(test)]
    bypass_skew_check: bool,
    round: Option<Round>,
    known_bps: u64,
    // Distinct audio wakes in the activity window. All audio in one wake is one head.
    audio_wakes: VecDeque<u64>,
    head_packets: usize,
    head_bytes: usize,
}

impl Train {
    fn new(phase: TrainPhase) -> Self {
        Self { phase, next_serial: NonZeroU32::MIN, round: None, discards: 0, known_bps: START_BPS, audio_wakes: VecDeque::new(),
            #[cfg(test)]
            bypass_skew_check: false,
            head_packets: 0, head_bytes: 0 }
    }

    fn audio_sent(&mut self, now: u64, bytes: usize) {
        if self.phase == TrainPhase::Done { return; }
        if self.audio_wakes.back() != Some(&now) {
            while self.audio_wakes.front().is_some_and(|&t| now.saturating_sub(t) >= AUDIO_ACTIVE_US) {
                self.audio_wakes.pop_front();
            }
            self.audio_wakes.push_back(now);
            self.head_bytes = 0;
            self.head_packets = 0;
        }
        self.head_bytes += bytes;
        self.head_packets += 1;
    }

    fn allowance(&self, now: u64, bytes: usize, delivered_bps: u64) -> Allowance {
        if self.phase == TrainPhase::Done { return Allowance::Pace; }
        if let Some(r) = &self.round {
            let same_burst = self.phase == TrainPhase::Idle || now == r.first_send_us;
            return if same_burst && r.sent < r.packet_limit && bytes <= r.budget.saturating_sub(r.bytes) {
                Allowance::Continue
            } else { Allowance::Pace };
        }
        let audio = self.audio_wakes.back().filter(|&&t| now.saturating_sub(t) < AUDIO_ACTIVE_US);
        if audio.is_some_and(|&t| t != now || self.head_packets == 0) { return Allowance::Pace; }
        let heads = if audio.is_some() { self.head_packets } else { 0 };
        let head_bytes = if heads > 0 { self.head_bytes } else { 0 };
        let first = matches!(self.phase, TrainPhase::Idle | TrainPhase::Pair);
        let quiet = first && heads == 0;
        let budget = if quiet {
            usize::MAX
        } else {
            let period = if heads == 0 { 20_000 } else {
                self.audio_wakes.iter().zip(self.audio_wakes.iter().skip(1))
                    .map(|(a, b)| b - a).min().unwrap_or(20_000)
            };
            let known_bps = self.known_bps.max(delivered_bps);
            let budget = u128::from(known_bps) * u128::from(period.saturating_sub(2_000)) / 8_000_000;
            usize::try_from(budget).unwrap_or(usize::MAX)
        };
        if head_bytes.saturating_add(bytes) > budget { return Allowance::TooLarge; }
        let packet_limit = if quiet { TRAIN_PACKETS }
            else if first { heads + 1 } else { usize::MAX };
        Allowance::Start(Round { serial: self.next_serial, base_transit: None, first_send_us: now,
            progress_us: now, accounted: 0, heads, packet_limit, budget,
            bytes: head_bytes, sent: heads, seen: 0, lost: 0, first_arrival_us: u64::MAX, last_arrival_us: 0 })
    }

    fn close(&mut self) {
        self.phase = TrainPhase::Done;
        self.round = None;
        self.audio_wakes.clear();
    }

    fn advance(&mut self, ceiling_bound: bool) {
        self.round = None;
        self.head_packets = 0; // only an audio send after this measurement may head the next round
        self.head_bytes = 0;
        match (self.phase, ceiling_bound) {
            // A bound quiet opener needs a single-burst round to resolve the measurement.
            (TrainPhase::Idle, true) | (TrainPhase::Pair, _) => self.phase = TrainPhase::Rounds(1),
            (TrainPhase::Rounds(n), _) if n + 1 < TRAIN_ROUNDS => self.phase = TrainPhase::Rounds(n + 1),
            _ => self.close(),
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct SoundProbe {
    pub(crate) start_us: u64,
    estimate: f64,
}

/// The available bit rate for all traffic on one outgoing path.
pub struct RateEstimator {
    train: Train,
    // Service rate measured from packet dispersion on this path.
    capacity_bps: Option<f64>,
    wanted_bps: u64,
    measured: bool,
    trend: Trend,
    // Increasing transit times in send order. The front is the window minimum.
    minima: VecDeque<(u64, i128)>,
    queue_delay_us: u64,
    /// Lowest queue delay among the arrivals since the last report; `None` when none came.
    report_queue_us: Option<u64>,
    /// The lowest queue delay of the last report that had arrivals: a queue that stood
    /// through the whole report. A frame's or a wake's own tail is in `queue_delay_us` only.
    standing_queue_us: u64,
    // Sorted by receiver time, which can go backwards in send order.
    arrivals: VecDeque<(Packet, usize)>,
    delivered_bytes: u128,
    // All datagrams sent between the delivery window's sender-clock endpoints, including losses.
    window_sent_bytes: u64,
    window_probe_bytes: u64,
    window_probe: Option<SoundProbe>,
    failed_sound_probe: Option<u64>,
    interval: LossSample,
    // Delivered packets per second on loss decisions, decreasing from the ten-second peak.
    delivery_peaks: VecDeque<(u64, f64)>,
    last_loss_decision_us: Option<u64>,
    interval_dirty: bool,
    loss_seed: Option<LossSeed>,
    watch: LossWatch,
    // Estimate at the last loss decision with a cleared watch and no open dip.
    clear_bps: f64,
    dip: Option<LossDip>,
    suspect: Option<LossSuspect>,
    loss_cap: Option<f64>,
    events: LossEvents,
    // Pool seed packets, then decay both counts together between clean samples.
    level_lost: f64,
    level_total: f64,
    level_at_us: u64,
    estimate: f64,
    startup: bool,
    last_update_us: Option<u64>,
    last_cut_us: Option<u64>,
    // Sender time and estimate just before the last delay backoff.
    last_overuse: Option<(u64, f64)>,
}

impl RateEstimator {
    /// Start at the caller's chosen bit rate, with a floor of 16 kbit/s.
    pub fn new(start_bps: u64) -> Self {
        let estimate = start_bps.max(MIN_BPS) as f64;
        Self {
            train: Train::new(TrainPhase::Done),
            capacity_bps: None,
            wanted_bps: 0,
            measured: false,
            trend: Trend::new(),
            minima: VecDeque::new(),
            queue_delay_us: 0,
            report_queue_us: None,
            standing_queue_us: 0,
            arrivals: VecDeque::new(),
            delivered_bytes: 0,
            window_sent_bytes: 0,
            window_probe_bytes: 0,
            window_probe: None,
            failed_sound_probe: None,
            interval: LossSample::default(),
            delivery_peaks: VecDeque::new(),
            last_loss_decision_us: None,
            interval_dirty: false,
            loss_seed: None,
            watch: LossWatch::default(),
            clear_bps: estimate,
            dip: None,
            suspect: None,
            loss_cap: None,
            events: LossEvents::default(),
            level_lost: 0.0,
            level_total: 0.0,
            level_at_us: 0,
            estimate,
            startup: true,
            last_update_us: None,
            last_cut_us: None,
            last_overuse: None,
        }
    }

    /// Start at this path's previous measurement.
    pub fn seeded(bps: u64, capacity_bps: Option<u64>) -> Self {
        Self { measured: true, startup: false, capacity_bps: capacity_bps.map(|bps| bps as f64), ..Self::new(bps) }
    }

    /// Measure the path with the first video datagrams.
    pub fn unmeasured() -> Self {
        Self { train: Train::new(TrainPhase::Idle), ..Self::new(START_BPS) }
    }

    /// The path capacity measured by packet dispersion, in bits per second.
    pub fn capacity_bps(&self) -> Option<u64> { self.capacity_bps.map(|bps| bps as u64) }

    pub fn measured(&self) -> bool {
        self.measured
    }

    pub(crate) fn set_wanted(&mut self, bps: u64) {
        self.wanted_bps = bps;
    }

    pub(crate) fn set_window_sent(&mut self, bytes: u64, probe_bytes: u64) {
        self.window_sent_bytes = bytes;
        self.window_probe_bytes = probe_bytes;
    }

    pub(crate) fn probe_snapshot(&self, start_us: u64) -> SoundProbe {
        SoundProbe { start_us, estimate: self.estimate }
    }

    pub(crate) fn set_window_probe(&mut self, probe: Option<SoundProbe>) {
        self.window_probe = probe;
    }

    #[cfg(test)]
    pub(crate) fn train_done(&self) -> bool { self.train.phase == TrainPhase::Done }

    pub(crate) fn on_audio_sent(&mut self, at_us: u64, bytes: usize) {
        self.train.audio_sent(at_us, bytes);
    }

    pub(crate) fn train_due(&self, now: u64, bytes: usize) -> bool {
        matches!(self.train.allowance(now, bytes, self.delivered_bps() as u64), Allowance::Start(_) | Allowance::Continue)
    }

    pub(crate) fn train_allowance(&mut self, now: u64, bytes: usize) -> bool {
        match self.train.allowance(now, bytes, self.delivered_bps() as u64) {
            Allowance::Start(mut round) => {
                // Serials count from 1 and wrap back to 1, never 0.
                self.train.next_serial = self.train.next_serial.checked_add(1).unwrap_or(NonZeroU32::MIN);
                if matches!(self.train.phase, TrainPhase::Idle | TrainPhase::Pair) {
                    self.train.phase = if round.heads > 0 { TrainPhase::Pair } else { TrainPhase::Idle };
                }
                round.base_transit = self.minima.front().map(|&(_, transit)| transit);
                self.train.round = Some(round);
                true
            }
            Allowance::Continue => true,
            Allowance::TooLarge => {
                if !self.startup { self.train.close(); }
                else if self.train.phase == TrainPhase::Idle { self.train.phase = TrainPhase::Pair; }
                false
            }
            Allowance::Pace => false,
        }
    }

    /// Previously stamped audio hops to enroll with the first video in this burst.
    pub(crate) fn train_heads(&self) -> Option<usize> {
        self.train.round.as_ref().filter(|r| r.sent == r.heads).map(|r| r.heads)
    }

    pub(crate) fn quiet_train(&self) -> bool { self.train.phase == TrainPhase::Idle }

    pub(crate) fn train_serial(&self) -> Option<NonZeroU32> { self.train.round.as_ref().map(|r| r.serial) }

    pub fn on_train_sent(&mut self, at_us: u64, bytes: usize) {
        if let Some(r) = &mut self.train.round {
            r.sent += 1;
            r.bytes += bytes;
            r.progress_us = at_us;
        }
    }

    pub fn on_train_arrival(&mut self, serial: NonZeroU32, arrival_us: u64) {
        if let Some(r) = self.train.round.as_mut().filter(|r| r.serial == serial) {
            r.seen += 1;
            r.first_arrival_us = r.first_arrival_us.min(arrival_us);
            r.last_arrival_us = r.last_arrival_us.max(arrival_us);
        }
    }

    pub fn on_train_lost(&mut self, serial: NonZeroU32) {
        if let Some(r) = self.train.round.as_mut().filter(|r| r.serial == serial) { r.lost += 1; }
    }

    fn abandon_stalled_train(&mut self, now_us: u64, rtt_us: u64) {
        if self.train.round.as_ref().is_some_and(|r| {
            (self.train.phase != TrainPhase::Idle || r.sent == TRAIN_PACKETS)
                && now_us.saturating_sub(r.progress_us) >= rtt_us.saturating_add(2 * FEEDBACK_US).saturating_mul(2)
        }) {
            self.abandon_train();
        }
    }

    // Include interleaved audio and control, and retain the wire order of equal arrival stamps.
    fn train_arrivals(&self, first: u64, last: u64) -> impl DoubleEndedIterator<Item = &(Packet, usize)> + Clone {
        let from = self.arrivals.partition_point(|(p, _)| p.arrival_us < first);
        let to = self.arrivals.partition_point(|(p, _)| p.arrival_us <= last);
        self.arrivals.range(from..to)
    }

    fn train_skew(&self, round: &Round, bytes: u64, span: u64) -> Option<TrainSkew> {
        #[cfg(test)]
        if self.train.bypass_skew_check { return None; }

        let mut hops = self.train_arrivals(round.first_arrival_us, round.last_arrival_us);
        let &(first, _) = hops.next()?;
        let mean = span as f64 / bytes.max(1) as f64;
        let mut previous = first;
        let mut min_transit = first.delay_us();
        let (mut counted, mut ratio) = (0, 0.0_f64);
        for &(packet, size) in hops {
            if let Some(gap) = packet.back_to_back_gap(previous) {
                let expected = size as f64 * mean;
                // Five units of the report's 100 µs resolution.
                if expected >= 500.0 {
                    counted += 1;
                    ratio = ratio.max(gap as f64 / expected);
                }
            }
            previous = packet;
            min_transit = min_transit.min(packet.delay_us());
        }
        if counted >= 3 && ratio > STRETCH_RATIO {
            return Some(TrainSkew::Stretched { ratio });
        }
        let elevation = min_transit - round.base_transit?;
        (elevation > i128::from(BUNCH_ELEVATION_US)).then(|| TrainSkew::Bunched {
            elevation_us: u64::try_from(elevation).unwrap_or(u64::MAX),
        })
    }

    /// 90% of the wire rate while the path was occupied by this train.
    fn train_ceiling(&self, first: u64, last: u64, base_transit: Option<i128>) -> f64 {
        let mut hops: Vec<_> = self.train_arrivals(first, last).copied().collect();
        let base = base_transit.unwrap_or_else(|| hops.iter().map(|(p, _)| p.delay_us()).min().unwrap_or(0));
        // Reports can reorder. Merge each send-to-arrival interval on the sender's clock.
        hops.sort_unstable_by_key(|(p, _)| p.send_us);
        let (mut bytes, mut busy, mut open_until) = (0u64, 0i128, i128::MIN);
        for (packet, size) in hops {
            let send = i128::from(packet.send_us);
            let end = (i128::from(packet.arrival_us) - base).max(send);
            open_until = open_until.max(send);
            if end > open_until {
                busy += end - open_until;
                open_until = end;
            }
            bytes += size as u64;
        }
        0.9 * bytes as f64 * 8_000_000.0 / busy.max(2_000) as f64
    }

    fn finish_train(&self, round: &Round) -> TrainOutcome {
        if round.seen < if self.quiet_train() { 4 } else { 2 } {
            return TrainOutcome::Pending;
        }
        let (mut bytes, mut span) = (0u64, 0u64);
        {
            let mut arrivals = self.train_arrivals(round.first_arrival_us, round.last_arrival_us);
            if let Some(&(mut previous, _)) = arrivals.next() {
                for &(packet, size) in arrivals {
                    if let Some(arrival_gap) = packet.back_to_back_gap(previous) {
                        bytes += size as u64;
                        span += arrival_gap;
                    }
                    previous = packet;
                }
            }
        }
        if let Some(skew) = self.train_skew(round, bytes, span) {
            return TrainOutcome::Discarded(skew);
        }
        if span >= 1_000 {
            let service = bytes as f64 * 8_000_000.0 / span as f64;
            TrainOutcome::Measured { proposal: (0.9 * service).max(MIN_BPS as f64), service: Some(service) }
        } else {
            let total_span = round.last_arrival_us - round.first_arrival_us;
            let total_bytes: u64 = self.arrivals_between(round.first_arrival_us, round.last_arrival_us)
                .map(|(_, size)| *size as u64).sum();
            let proposal = self.estimate.max(0.85 * total_bytes as f64 * 8_000_000.0 / total_span.max(2_000) as f64);
            TrainOutcome::Measured { proposal, service: None }
        }
    }

    fn discard_train(&mut self, skew: TrainSkew) {
        match skew {
            TrainSkew::Stretched { ratio } => eprintln!("call: a train arrived stretched {ratio:.1}×; measuring it again"),
            TrainSkew::Bunched { elevation_us } => eprintln!("call: a train arrived bunched by {:.1} ms; measuring it again", elevation_us as f64 / 1_000.0),
        }
        self.events.discarded_trains += 1;
        self.retry_train();
    }

    fn abandon_train(&mut self) {
        self.events.unreported_trains += 1;
        self.retry_train();
    }

    fn retry_train(&mut self) {
        self.train.round = None;
        self.train.discards += 1;
        self.train.head_packets = 0;
        self.train.head_bytes = 0;
        if self.train.discards >= TRAIN_ROUNDS {
            self.train.close();
            eprintln!("call: trains gave no measurement; the estimate follows delay alone");
        }
    }

    /// Record each newly reported packet once, in send order. Send time is local
    /// and arrival time is on the receiver's clock, both in microseconds.
    pub fn on_arrival(&mut self, send_us: u64, arrival_us: u64, bytes: usize) {
        let packet = Packet { send_us, arrival_us };
        self.trend.record(packet);

        let delay = packet.delay_us();
        while self.minima.front().is_some_and(|&(time, _)| send_us.saturating_sub(time) >= DELAY_WINDOW_US) {
            self.minima.pop_front();
        }
        while self.minima.back().is_some_and(|&(_, value)| value >= delay) {
            self.minima.pop_back();
        }
        self.minima.push_back((send_us, delay));
        self.queue_delay_us = (delay - self.minima[0].1).min(i128::from(u64::MAX)) as u64;
        self.report_queue_us = Some(self.report_queue_us.map_or(self.queue_delay_us, |q| q.min(self.queue_delay_us)));

        let latest = self.arrivals.back().map_or(arrival_us, |(p, _)| p.arrival_us);
        if arrival_us < latest {
            if latest - arrival_us >= DELIVERY_WINDOW_US {
                return;
            }
            let index = self.arrivals.partition_point(|(p, _)| p.arrival_us <= arrival_us);
            self.arrivals.insert(index, (packet, bytes));
        } else {
            while self.arrivals.front().is_some_and(|(p, _)| arrival_us - p.arrival_us >= DELIVERY_WINDOW_US) {
                self.delivered_bytes -= self.arrivals.pop_front().unwrap().1 as u128;
            }
            self.arrivals.push_back((packet, bytes));
        }
        self.delivered_bytes += bytes as u128;
    }

    /// Add newly settled verdicts to the current loss decision window.
    pub fn on_settled(&mut self, lost: u64, delivered: u64) {
        self.interval.add(LossSample { lost, delivered });
    }

    fn learn_loss(&mut self, now_us: u64, sample: LossSample) {
        let elapsed = now_us.saturating_sub(self.level_at_us) as f64;
        let decay = (-elapsed / LOSS_DECAY_US).exp();
        self.level_lost = self.level_lost * decay + sample.lost as f64;
        self.level_total = self.level_total * decay + sample.total();
        self.level_at_us = now_us;
    }

    fn decide_loss(&mut self, now_us: u64, sent_bps: u64, elapsed_us: u64) {
        let sample = std::mem::take(&mut self.interval);
        let elapsed_s = elapsed_us as f64 / 1_000_000.0;
        let plateau = self.delivery_peaks.front().map(|&(_, rate)| rate * elapsed_s);
        if sample.packets() > 0 {
            let rate = sample.delivered as f64 / elapsed_s;
            while self.delivery_peaks.front().is_some_and(|&(at, _)| now_us - at > 10_000_000) {
                self.delivery_peaks.pop_front();
            }
            while self.delivery_peaks.back().is_some_and(|&(_, previous)| previous <= rate) {
                self.delivery_peaks.pop_back();
            }
            self.delivery_peaks.push_back((now_us, rate));
        }
        let dirty = std::mem::take(&mut self.interval_dirty);
        if let Some(seed) = &mut self.loss_seed {
            if dirty || sample.total() == 0.0 {
                return;
            }
            self.level_lost += sample.lost as f64;
            self.level_total += sample.total();
            self.level_at_us = now_us;
            seed.hold = sample.lost as f64 / sample.total() >= 0.02;
            if (now_us.saturating_sub(seed.since_us) >= LOSS_SEED_US && self.level_total >= LOSS_SEED_PACKETS)
                || self.estimate >= 1.5 * seed.start_bps
            {
                self.loss_seed = None;
            }
        } else if let Some(dip) = self.dip.take() {
            if dirty {
                self.suspect = None;
                self.events.dirty += 1;
            } else {
                self.judge_dip(now_us, dip, sample);
            }
        } else {
            self.watch_loss(now_us, sample, dirty, sent_bps, plateau);
        }
    }

    fn watch_loss(&mut self, now_us: u64, sample: LossSample, dirty: bool, sent_bps: u64, plateau: Option<f64>) {
        if sample.total() == 0.0 {
            // An empty dirty interval still taints an open run.
            self.watch.tainted |= dirty && self.watch.sum > 0.0;
            return;
        }
        self.watch.tainted |= dirty;
        let mut level = self.random_loss();
        let mut reference = self.watch_reference();
        // At the higher hypothesis's ceiling there is no upward contrast left.
        let mut higher = (reference + 0.05_f64.max(0.5 * reference)).min(0.95);
        if let Some(expected) = plateau {
            let limited = 1.0 - expected / sample.total();
            if limited >= reference + 0.05 {
                higher = higher.min(limited);
            }
        }
        self.watch.sum = (self.watch.sum + sample.log_likelihood_ratio(reference, higher)).max(0.0);
        self.watch.sample.add(sample);
        if !dirty {
            self.watch.clean.add(sample);
        }
        if self.watch.sum == 0.0 {
            let run = std::mem::take(&mut self.watch);
            if run.clean.total() > 0.0 {
                self.learn_loss(now_us, run.clean);
            }
            if !run.tainted {
                if let Some(suspect) = &mut self.suspect {
                    if 10 * u128::from(sent_bps) >= 9 * u128::from(suspect.sent_bps) {
                        suspect.cleared += run.sample.packets();
                        if suspect.cleared >= suspect.needed {
                            self.suspect = None;
                            self.events.suspects_cleared += 1;
                        }
                    }
                }
            }
        } else if self.watch.sum >= 9.2 {
            let run = std::mem::take(&mut self.watch);
            let suspect = self.suspect.as_ref().filter(|s| 4 * u128::from(sent_bps) >= 3 * u128::from(s.sent_bps));
            let confirms_suspect = suspect.is_some();
            if let Some(saved) = suspect.and_then(|s| s.old_level) {
                (self.level_lost, self.level_total, self.level_at_us) = saved;
                level = self.random_loss();
                reference = self.watch_reference();
                self.events.reverted += 1;
            }
            let cap = self.delivered_bps() / (1.0 - level);
            let confirmed = run.tainted || confirms_suspect || self.loss_cap.is_some_and(|last| (0.8 * last..=1.25 * last).contains(&cap));
            if confirmed {
                self.suspect = None;
            }
            self.dip = Some(LossDip { at_us: now_us, pre_estimate: self.estimate, clear_bps: self.clear_bps, pre_startup: self.startup && !confirmed,
                high: run.sample, low: LossSample::default(), reference, sum: 0.0, skip: true, sent_bps, cap, confirmed });
            self.estimate = self.estimate.min(0.85 * cap).max(MIN_BPS as f64);
            self.events.alarms += 1;
        }
    }

    fn retest_dip(&mut self, dip: &LossDip, old_level: Option<(f64, f64, u64)>) {
        self.suspect = Some(LossSuspect {
            sent_bps: dip.sent_bps.min(self.estimate_bps()), needed: (4 * dip.high.packets()).max(100), cleared: 0, old_level,
        });
        self.events.suspects_set += 1;
    }

    fn judge_dip(&mut self, now_us: u64, mut dip: LossDip, sample: LossSample) {
        // Settled verdicts in the first interval still cover packets sent before the cut.
        if dip.skip {
            dip.skip = false;
        } else {
            let high = (dip.high.lost as f64 / dip.high.total()).max(dip.reference + 0.01).min(0.95);
            dip.low.add(sample);
            dip.sum += sample.log_likelihood_ratio(dip.reference, high);
        }
        if dip.sum.abs() < 3.0 && dip.low.total() < 400.0 && now_us.saturating_sub(dip.at_us) < 5_000_000 {
            self.dip = Some(dip);
        } else if dip.sum > 0.0 {
            let saved = (self.level_lost, self.level_total, self.level_at_us);
            self.level_lost = dip.high.lost as f64 + dip.low.lost as f64;
            self.level_total = dip.high.total() + dip.low.total();
            self.level_at_us = now_us;
            self.estimate = dip.pre_estimate;
            self.startup = dip.pre_startup;
            self.retest_dip(&dip, Some(saved));
            if dip.confirmed {
                self.loss_cap = None;
            }
            self.events.random += 1;
        } else {
            if dip.low.total() > 0.0 {
                self.learn_loss(now_us, dip.low);
            }
            if dip.confirmed {
                self.startup = false;
                self.loss_cap = Some(dip.cap);
            } else {
                self.estimate = self.estimate.max(dip.pre_estimate.min(dip.clear_bps));
                self.startup = dip.pre_startup;
                self.retest_dip(&dip, None);
            }
            self.events.clean += 1;
        }
    }

    /// Receiver-reported wire bits per second in the delivery window, zero before the first arrival.
    pub(crate) fn delivered_bps(&self) -> f64 {
        self.delivered_bytes as f64 * (8_000_000.0 / DELIVERY_WINDOW_US as f64)
    }

    fn arrivals_between(&self, since: u64, until: u64) -> impl Iterator<Item = &(Packet, usize)> {
        self.arrivals.iter().rev().skip_while(move |(p, _)| p.arrival_us > until)
            .take_while(move |(p, _)| p.arrival_us > since)
    }

    /// A late report can cover either a pause in receipt or uninterrupted deliveries.
    pub(crate) fn has_delivery_gap(&self, since: u64, until: u64, interval_us: u64) -> bool {
        let since = since.max(until.saturating_sub(DELIVERY_WINDOW_US));
        let mut previous = until;
        for (p, _) in self.arrivals_between(since, until) {
            if previous - p.arrival_us > interval_us { return true; }
            previous = p.arrival_us;
        }
        previous - since > interval_us
    }

    /// Delivery during a complete receiver feedback interval, excluding its opening timestamp.
    pub(crate) fn reported_bps(&self, since: u64, until: u64) -> f64 {
        let bytes: u128 = self.arrivals_between(since, until).map(|(_, bytes)| *bytes as u128).sum();
        bytes as f64 * (8_000_000.0 / (until - since) as f64)
    }

    /// Ordered send times of the first and last arrivals in the delivery window.
    pub(crate) fn delivery_send_span(&self) -> Option<(u64, u64)> {
        let first = self.arrivals.front()?.0.send_us;
        let last = self.arrivals.back()?.0.send_us;
        Some((first.min(last), first.max(last)))
    }

    fn delivery_spans_us(&self) -> (u64, u64) {
        let (Some((first, _)), Some((last, _))) = (self.arrivals.front(), self.arrivals.back()) else {
            return (0, 0);
        };
        // The endpoints are in arrival order. Their send times can be reversed.
        (last.arrival_us - first.arrival_us, last.send_us.abs_diff(first.send_us))
    }

    /// Update after a report. Sender time and round-trip time are in microseconds.
    /// The sent rate counts all bits sent on this path in the last second.
    pub fn update(&mut self, now_us: u64, rtt_us: u64, sent_bps: u64) -> u64 {
        let before = self.estimate;
        self.update_from_report(now_us, rtt_us, sent_bps);
        if self.estimate < before { self.last_cut_us = Some(now_us); }
        self.estimate_bps()
    }

    fn update_from_report(&mut self, now_us: u64, rtt_us: u64, sent_bps: u64) {
        if let Some(q) = self.report_queue_us.take() { self.standing_queue_us = q; }
        let previous = self.last_update_us.replace(now_us).unwrap_or(now_us);
        let quiet = self.quiet_train();
        let exercised_bps = 1.5 * sent_bps as f64;
        if let Some(r) = &mut self.train.round {
            let accounted = r.seen + r.lost;
            if accounted != r.accounted {
                r.accounted = accounted;
                r.progress_us = now_us;
            }
        }
        if let Some(round) = self.train.round.take_if(|r| {
            (!quiet || r.sent >= TRAIN_PACKETS) && r.seen + r.lost == r.sent
        }) {
            match self.finish_train(&round) {
                TrainOutcome::Pending => {
                    self.seed_from_delivery();
                    if quiet { self.abandon_train(); } else { self.train.advance(false); }
                }
                TrainOutcome::Discarded(skew) => {
                    self.discard_train(skew);
                }
                TrainOutcome::Measured { proposal, service } => {
                    let ceiling = self.train_ceiling(round.first_arrival_us, round.last_arrival_us, round.base_transit);
                    let proposal = proposal.max(0.9 * self.delivered_bps());
                    let bound = self.growth_ceiling(exercised_bps).max(ceiling);
                    let ceiling_bound = proposal > bound;
                    if let Some(service) = service {
                        self.train.known_bps = if ceiling_bound { service.min(bound) } else { service } as u64;
                        if !ceiling_bound {
                            self.capacity_bps = Some(service);
                            self.startup = false;
                        }
                    } else {
                        self.train.known_bps = self.train.known_bps.saturating_mul(2);
                    }
                    self.estimate = proposal.min(bound);
                    self.clear_bps = self.estimate;
                    self.measured = true;
                    self.train.advance(ceiling_bound);
                }
            }
            return;
        }
        self.abandon_stalled_train(now_us, rtt_us);
        let dt_s = now_us.saturating_sub(previous) as f64 / 1_000_000.0;
        let loss_interval_us = LOSS_INTERVAL_US.saturating_add(rtt_us);
        let overuse = self.trend.overuse || self.queue_delay_us > 100_000;
        let recent_backoff = self.last_overuse.is_some_and(|(at, _)| now_us.saturating_sub(at) < loss_interval_us);
        let was_dipping = self.dip.is_some();
        self.interval_dirty |= overuse || recent_backoff;
        let last_decision = self.last_loss_decision_us.get_or_insert_with(|| {
            self.loss_seed = Some(LossSeed { since_us: now_us, start_bps: self.estimate, hold: false });
            now_us
        });
        let elapsed_us = now_us.saturating_sub(*last_decision);
        if elapsed_us >= loss_interval_us {
            *last_decision = now_us;
            self.decide_loss(now_us, sent_bps, elapsed_us);
            if self.watch.sum == 0.0 && self.dip.is_none() {
                self.clear_bps = self.estimate;
            }
        }

        let mut next = self.estimate;
        if overuse {
            if self.last_overuse.is_none_or(|(time, _)| now_us.saturating_sub(time) >= rtt_us.max(200_000)) {
                self.last_overuse = Some((now_us, self.estimate));
                if self.window_probe_bytes > 0 {
                    // Overuse during a sound probe rejects the doubled budget.
                    self.estimate = self.window_probe.map_or(self.estimate, |probe| probe.estimate.min(self.estimate));
                    self.failed_sound_probe = self.window_probe.map(|probe| probe.start_us);
                    self.events.failed_probes += 1;
                    return;
                }
                next = 0.85 * self.delivered_bps();
                let (arrival_span, send_span) = self.delivery_spans_us();
                let window_sent_bps = self.window_sent_bytes as f64 * 8_000_000.0 / send_span.max(DELIVERY_WINDOW_US) as f64;
                // Did the sender test the estimate during this delivery window's send span?
                let window_filled = 1.5 * window_sent_bps >= self.estimate;
                let dispersed = 0.85 * arrival_span as f64 > send_span as f64;
                // Did the sender keep the window busy enough to use its 500 ms delivery rate?
                let kept_window_busy = exercised_bps >= self.estimate;
                if window_filled || dispersed {
                    self.train.close();
                    self.measured = true;
                    self.events.tested_cuts += 1;
                    if dispersed && !kept_window_busy {
                        // Dispersion requires two distinct arrival times. The first stamp
                        // is the end of the first packet, so only later bytes span the train.
                        let train_bytes = self.delivered_bytes - self.arrivals[0].1 as u128;
                        let service_bps = train_bytes as f64 * 8_000_000.0 / arrival_span as f64;
                        self.capacity_bps = Some(service_bps);
                        next = (0.85 * service_bps).min(self.estimate);
                        self.events.dispersed_cuts += 1;
                    }
                    self.startup = false;
                } else {
                    self.events.untested_cuts += 1;
                    next = next.max(0.85 * self.estimate);
                }
            }
        } else if self.dip.is_none() && !was_dipping && !self.loss_seed.as_ref().is_some_and(|seed| seed.hold)
            && (self.standing_queue_us <= 10_000 || self.trend.slope >= 0.0)
        {
            let near_last_rate = self.last_overuse.is_some_and(|(_, rate)| {
                self.estimate >= rate && self.estimate <= 1.1 * rate
            }) || self.loss_cap.is_some_and(|cap| (0.9 * cap..=1.1 * cap).contains(&self.estimate));
            let growth: f64 = if self.startup && self.suspect.is_none() { 2.0 }
                else if !self.startup && near_last_rate { 1.04 } else { 1.08 };
            next *= growth.powf(dt_s);
        }

        if !self.startup && self.train.phase == TrainPhase::Pair && self.train.round.is_none() {
            self.train.close();
        }

        self.estimate = next.min(self.growth_ceiling(exercised_bps)).max(MIN_BPS as f64);
        self.seed_from_delivery();
    }

    fn growth_ceiling(&self, exercised_bps: f64) -> f64 {
        // When demand is satisfied, keep growth within the train's margin on measured capacity.
        let app_limited = self.wanted_bps as f64 <= self.estimate;
        self.estimate.max(if app_limited {
            exercised_bps.min(0.9 * self.capacity_bps.unwrap_or(f64::INFINITY))
        } else { exercised_bps })
    }

    fn seed_from_delivery(&mut self) {
        // An untested cut or a loss dip can leave startup on. Either ends seeding for this estimator.
        if self.startup && self.last_overuse.is_none() && self.events.alarms == 0 {
            let seed = 0.9 * self.delivered_bps();
            if seed > self.estimate {
                self.estimate = seed;
                self.measured = true;
            }
        }
    }

    /// The current estimate in bits per second.
    pub fn estimate_bps(&self) -> u64 {
        self.estimate as u64
    }

    /// Sender time of the last report that lowered the estimate.
    pub fn last_cut_us(&self) -> Option<u64> {
        self.last_cut_us
    }

    pub(crate) fn failed_sound_probe(&self) -> Option<u64> { self.failed_sound_probe }

    pub fn in_startup(&self) -> bool {
        self.startup
    }

    /// Fraction of settled packets lost in the pooled clean samples on this path.
    pub fn random_loss(&self) -> f64 {
        if self.level_total > 0.0 { self.level_lost / self.level_total } else { 0.0 }
    }

    fn upper_loss_level(&self, level: f64) -> f64 {
        let se = if self.level_total > 0.0 { (level * (1.0 - level) / self.level_total).sqrt() } else { 0.0 };
        (level + se).min(1.0)
    }

    fn watch_reference(&self) -> f64 {
        let (k, n) = (self.level_lost, self.level_total);
        let level = self.random_loss();
        let mut reference = self.upper_loss_level(level);
        if n > 0.0 {
            // Keep the midpoint of the watch's hypotheses at least as high as
            // the Wilson upper bound while the pooled level is still uncertain.
            const Z: f64 = 2.5;
            let bound = (k + Z * Z / 2.0 + Z * (k * (n - k) / n + Z * Z / 4.0).sqrt()) / (n + Z * Z);
            reference = reference.max((bound - 0.025).min(0.8 * bound));
        }
        reference.clamp(0.02, 0.95)
    }

    /// Once clean packets have pooled, use the z = 2 Wilson upper bound during the
    /// seed so video can grow on evidence of low loss. After the seed, allow one
    /// standard error above the learned loss.
    pub fn video_loss_level(&self) -> Option<f64> {
        let n = self.level_total;
        if n == 0.0 {
            None
        } else if self.loss_seed.is_some() {
            let k = self.level_lost;
            Some((k + 2.0 + 2.0 * (k * (n - k) / n + 1.0).sqrt()) / (n + 4.0))
        } else {
            Some(self.upper_loss_level(self.random_loss()))
        }
    }

    /// Cumulative counts across the estimator's loss decisions and delay backoffs.
    pub fn loss_events(&self) -> LossEvents {
        self.events
    }

    /// Transit time above the minimum seen in the last ten seconds of sending, in microseconds.
    pub fn queue_delay_us(&self) -> u64 {
        self.queue_delay_us
    }

    /// Forget the transit-time baseline and reseed loss at the current rate on the next report.
    pub fn reset_delay_base(&mut self) {
        self.minima.clear();
        self.capacity_bps = None;
        self.delivery_peaks.clear();
        self.queue_delay_us = 0;
        self.report_queue_us = None;
        self.standing_queue_us = 0;
        self.interval = LossSample::default();
        self.interval_dirty = false;
        self.last_loss_decision_us = None;
        self.loss_seed = None;
        self.level_lost = 0.0;
        self.level_total = 0.0;
        self.level_at_us = 0;
        self.watch = LossWatch::default();
        self.clear_bps = self.estimate;
        self.dip = None;
        self.suspect = None;
        self.loss_cap = None;
        // The first report marks the new path's time origin for seeding and growth.
        self.last_update_us = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sim::{Path, PathConfig, PathStats};

    mod train_skew {
        use super::*;

        // Wire order in the cold thin-share report: send, reported arrival, carrier forward
        // (all µs), wire bytes, and whether the packet belongs to the eight-packet round.
        const HOPS: [(u64, u64, u64, usize, bool); 10] = [
            (1_446_076, 1_480_000, 1_477_813,  72, true),
            (1_446_076, 1_557_500, 1_479_405,  60, false),
            (1_476_186, 1_562_300, 1_488_895, 356, true),
            (1_476_186, 1_562_900, 1_498_396, 356, true),
            (1_476_186, 1_562_900, 1_507_885, 356, true),
            (1_476_186, 1_562_900, 1_517_382, 356, true),
            (1_476_186, 1_563_000, 1_526_880, 356, true),
            (1_476_186, 1_563_000, 1_536_370, 356, true),
            (1_476_186, 1_563_000, 1_545_867, 356, true),
            (1_535_037, 1_563_000, 1_547_066,  45, false),
        ];
        // The stall starts 1 ms before the first packet is due, as in the driver stall test.
        const DRAIN_START: u64 = 1_477_748 - 1_000 + 77_500;
        const BASE_US: u64 = 1_000;
        const REPORT_US: u64 = 1_649_249;

        #[derive(Clone, Copy, Debug)]
        enum Stamps { Watcher, Carrier, Bunched }

        fn with_audio_base(transit: u64) -> RateEstimator {
            let mut rate = RateEstimator::unmeasured();
            for send in [1_200_000, 1_220_000] {
                rate.on_audio_sent(send, 36);
                rate.on_arrival(send, send + transit, 36);
            }
            rate.set_window_sent(72, 0);
            rate.update(1_240_000, 20_000, 72 * 8);
            rate
        }

        fn send_replay(rate: &mut RateEstimator, stamps: Stamps, offset: u64) {
            for (i, &(send, reported, forward, bytes, tagged)) in HOPS.iter().enumerate() {
                if tagged {
                    assert!(rate.train_allowance(offset + send, bytes), "hop {} needs its train allowance", i + 1);
                    rate.on_train_sent(offset + send, bytes);
                }
                let arrival = offset + match stamps {
                    Stamps::Watcher => reported,
                    Stamps::Carrier => forward,
                    Stamps::Bunched => DRAIN_START + 97 * i as u64,
                };
                rate.on_arrival(offset + send, arrival, bytes);
                if tagged { rate.on_train_arrival(rate.train_serial().unwrap(), arrival); }
            }
        }

        fn report_replay(rate: &mut RateEstimator, stamps: Stamps, offset: u64) {
            let bytes: u64 = HOPS.iter().map(|h| h.3 as u64).sum();
            rate.set_window_sent(rate.delivered_bytes as u64, 0);
            rate.update(offset + REPORT_US, 20_000, bytes * 8);
            eprintln!("{stamps:?} at {} µs: discarded {}, capacity {:?}, estimate {} bit/s, measured {}, startup {}, done {}",
                REPORT_US + offset, rate.loss_events().discarded_trains, rate.capacity_bps(), rate.estimate_bps(),
                rate.measured(), rate.in_startup(), rate.train_done());
        }

        fn replay(rate: &mut RateEstimator, stamps: Stamps, offset: u64) {
            send_replay(rate, stamps, offset);
            report_replay(rate, stamps, offset);
        }

        fn check_retry(mut rate: RateEstimator, stamps: Stamps) {
            let before = rate.estimate_bps();
            replay(&mut rate, stamps, 0);
            assert_eq!((rate.loss_events().discarded_trains, rate.capacity_bps(), rate.estimate_bps(),
                rate.measured(), rate.in_startup()), (1, None, before, false, true),
                "{stamps:?} must leave the opening measurement pending");
            assert!(rate.quiet_train() && rate.train.round.is_none(), "the same phase must admit a fresh burst");
            replay(&mut rate, Stamps::Carrier, 250_000);
            assert!(rate.capacity_bps().is_some_and(|bps| bps.abs_diff(299_980) <= 3_000));
            assert!(rate.estimate_bps().abs_diff(269_982) <= 2_700);
            assert!(rate.measured() && !rate.in_startup() && rate.train_done());
            assert_eq!(rate.loss_events().discarded_trains, 1);
        }

        #[test]
        fn a_stretched_train_is_rerun_not_measured() {
            check_retry(RateEstimator::unmeasured(), Stamps::Watcher);
        }

        #[test]
        fn a_bunched_train_is_rerun_not_measured() {
            check_retry(with_audio_base(BASE_US), Stamps::Bunched);
        }

        #[test]
        fn skewed_trains_stop_after_their_rounds() {
            let mut rate = with_audio_base(BASE_US);
            let start = rate.estimate_bps();
            let mut report = REPORT_US;
            for i in 0..TRAIN_ROUNDS {
                let offset = u64::from(i) * 250_000;
                replay(&mut rate, Stamps::Bunched, offset);
                assert_eq!((rate.loss_events().discarded_trains, rate.estimate_bps(), rate.train_done()),
                    (u32::from(i) + 1, start, i + 1 == TRAIN_ROUNDS), "bunched round {}", i + 1);
                assert!(rate.in_startup() && !rate.measured() && rate.capacity_bps().is_none());
                report = REPORT_US + offset;
            }
            // 400 kbit/s of clean delivery leaves growth room up to 600 kbit/s.
            for _ in 0..25 {
                report += 40_000;
                let send = report - 20_000;
                for _ in 0..2 { rate.on_arrival(send, send + BASE_US, 1_000); }
                rate.set_window_sent(rate.delivered_bytes as u64, 0);
                rate.update(report, 20_000, 400_000);
            }
            eprintln!("after clean startup growth: {} bit/s", rate.estimate_bps());
            assert!(rate.in_startup() && rate.estimate_bps().abs_diff(2 * start) <= 1);
        }

        #[test]
        fn a_trains_estimate_stays_within_its_arrival_rate() {
            let mut seeded_ceiling = 0.0;
            for (stamps, prior_base, busy_us, whole_us, expected_cap) in [
                (Stamps::Bunched, None, 30_595, 30_692, 617_512.0),
                (Stamps::Bunched, Some(BASE_US), 107_948, 107_948, 175_018.0),
                (Stamps::Bunched, Some(BASE_US + 5_000), 102_948, 102_948, 183_518.0),
                (Stamps::Carrier, Some(BASE_US), 98_791, 98_791, 191_240.0),
            ] {
                let mut rate = prior_base.map_or_else(RateEstimator::unmeasured, with_audio_base);
                rate.train.bypass_skew_check = matches!(stamps, Stamps::Bunched) && prior_base.is_some();
                let before = rate.estimate_bps();
                send_replay(&mut rate, stamps, 0);
                let r = rate.train.round.as_ref().unwrap();
                assert_eq!(r.base_transit, prior_base.map(i128::from));
                let hops = rate.train_arrivals(r.first_arrival_us, r.last_arrival_us);
                let bytes: usize = hops.clone().map(|(_, size)| size).sum();
                assert_eq!(bytes, 2_624, "hop 10 follows the last tagged arrival");
                let base = prior_base.map(i128::from).unwrap_or_else(|| hops.map(|(p, _)| p.delay_us()).min().unwrap());
                if prior_base.is_none() { assert_eq!(base, 78_256, "the cold minimum belongs to hop 3"); }
                let whole = i128::from(r.last_arrival_us) - i128::from(r.first_send_us) - base;
                assert_eq!(whole, whole_us);
                let cap = rate.train_ceiling(r.first_arrival_us, r.last_arrival_us, r.base_transit);
                // The cold union excludes the 97 µs gap before the second send burst.
                // With the prior audio base, the intervals overlap over the whole span.
                let bits_us = 0.9 * bytes as f64 * 8_000_000.0;
                assert!((bits_us / cap - busy_us as f64).abs() < 0.001, "busy duration for {stamps:?}, base {base}");
                assert!((cap - expected_cap).abs() <= 1.0, "{stamps:?} base {base}: ceiling {cap}");
                report_replay(&mut rate, stamps, 0);
                let estimate = rate.estimate_bps();
                eprintln!("{stamps:?} base {prior_base:?}: busy {busy_us} of {whole_us} µs, ceiling {cap:.3}, estimate {estimate}");
                assert!(rate.measured() && rate.loss_events().discarded_trains == 0);
                match (stamps, prior_base) {
                    (Stamps::Carrier, _) => {
                        assert!(estimate.abs_diff(269_982) <= 2_700 && !rate.in_startup());
                        assert!(rate.capacity_bps().is_some_and(|bps| bps.abs_diff(299_980) <= 3_000));
                    }
                    (_, None) => {
                        assert!(cap > bits_us / whole as f64);
                        assert!(estimate.abs_diff(617_512) <= 6_175 && estimate <= before.max(cap as u64));
                    }
                    (_, Some(transit)) => {
                        assert_eq!(busy_us, whole_us);
                        assert_eq!(estimate, before);
                        assert!(rate.in_startup() && rate.capacity_bps().is_none());
                        if transit == BASE_US {
                            seeded_ceiling = cap;
                        } else {
                            assert!(cap > seeded_ceiling && cap < bits_us / 2_000.0 && estimate < 1_000_000);
                        }
                    }
                }
            }

            // The same 2 ms audio base precedes each burst. Exercise the ceiling even
            // when the skew check would have requested another measurement.
            for (case, expected_cap, expected_estimate) in [
                ("visible pause", 907_714_u64, 900_000_u64),
                ("hidden pause", 525_039, 525_039),
                ("lone last hop", 908_494, 908_494),
            ] {
                let mut rate = with_audio_base(2_000);
                rate.train.bypass_skew_check = true;
                let origin = 1_500_000;
                let mut wire_bytes = 0;
                for i in 0..8 {
                    let (send, arrival, bytes) = match (case, i) {
                        ("visible pause", 0) => (0, 2_000, 72),
                        ("visible pause", _) => (40_000, 42_000 + 9_600 * i, 1_200),
                        ("hidden pause", 0) => (0, 117_500, 72),
                        ("hidden pause", _) => (40_000, 117_500 + 97 * i, 1_200),
                        (_, 7) => (100_000, 102_000, 1_200),
                        _ => (0, 77_500 + 97 * i, 1_200),
                    };
                    assert!(rate.train_allowance(origin + send, bytes));
                    rate.on_train_sent(origin + send, bytes);
                    let serial = rate.train_serial().unwrap();
                    rate.on_arrival(origin + send, origin + arrival, bytes);
                    rate.on_train_arrival(serial, origin + arrival);
                    wire_bytes += bytes as u64;
                }
                let round = rate.train.round.as_ref().unwrap();
                assert_eq!(round.base_transit, Some(2_000));
                let cap = rate.train_ceiling(round.first_arrival_us, round.last_arrival_us, round.base_transit) as u64;
                rate.set_window_sent(rate.delivered_bytes as u64, 0);
                let estimate = rate.update(origin + 140_000, 20_000, wire_bytes * 8);
                eprintln!("{case}: busy-time ceiling {cap}, estimate {estimate} bit/s");
                assert!(rate.measured() && rate.loss_events().discarded_trains == 0);
                assert!(cap.abs_diff(expected_cap) <= expected_cap / 100, "{case}: ceiling {cap}");
                assert!(estimate.abs_diff(expected_estimate) <= expected_estimate / 100, "{case}: estimate {estimate}");
            }
        }

        #[test]
        fn a_bound_train_does_not_establish_the_rate() {
            let mut rate = with_audio_base(1_000);
            let origin = 1_500_000;
            for i in 0..8 {
                let (send, bytes) = if i == 0 { (0, 72) } else { (30_110, 1_200) };
                assert!(rate.train_allowance(origin + send, bytes));
                rate.on_train_sent(origin + send, bytes);
            }
            let serial = rate.train_serial().unwrap();
            for i in 0..8 {
                let (send, bytes) = if i == 0 { (0, 72) } else { (30_110, 1_200) };
                let arrival = origin + 31_700 + i * 9_600;
                rate.on_arrival(origin + send, arrival, bytes);
                rate.on_train_arrival(serial, arrival);
            }
            let round = rate.train.round.as_ref().unwrap();
            assert_eq!(round.base_transit, Some(1_000));
            let cap = rate.train_ceiling(round.first_arrival_us, round.last_arrival_us, round.base_transit);
            let TrainOutcome::Measured { proposal, .. } = rate.finish_train(round) else { panic!("expected a dispersed train") };
            assert!((proposal - 900_000.0).abs() <= 1.0);
            let expected = 0.9 * (72 + 7 * 1_200) as f64 * 8_000_000.0 / 97_900.0;
            assert!((cap - expected).abs() <= 1.0, "8,472 bytes occupied the path for 97,900 µs");
            rate.set_window_sent(rate.delivered_bytes as u64, 0);
            let estimate = rate.update(origin + 120_000, 20_000, 8_472 * 8);
            let next = rate.train_allowance(origin + 140_000, 348);
            eprintln!("held key: pair proposal {proposal:.0}, ceiling {cap:.3}, estimate {estimate}, startup {}, capacity {:?}, next round {next}",
                rate.in_startup(), rate.capacity_bps());
            assert!(estimate.abs_diff(expected as u64) <= 1);
            assert!(rate.in_startup(), "a ceiling-bound pair measurement must keep startup");
            assert_eq!(rate.capacity_bps(), None);
            assert!(next, "the next burst must start a measurement round");
        }

        #[test]
        fn a_stalled_pair_cannot_measure_below_delivery() {
            let mut rate = RateEstimator::unmeasured();
            for i in 0..21 {
                let send = i * 20_000;
                rate.on_audio_sent(send, 777);
                rate.on_arrival(send, send + BASE_US, 777);
            }
            let send = 420_000;
            rate.on_audio_sent(send, 210);
            assert!(rate.train_allowance(send, 348));
            assert_eq!(rate.train_heads(), Some(1));
            rate.on_train_sent(send, 348);
            let serial = rate.train_serial().unwrap();
            for (delay, bytes) in [(BASE_US, 210), (BASE_US + 77_500, 348)] {
                rate.on_arrival(send, send + delay, bytes);
                rate.on_train_arrival(serial, send + delay);
            }
            assert_eq!(rate.delivered_bps(), 270_000.0);
            rate.set_window_sent(16_875, 0);
            let estimate = rate.update(520_000, 20_000, 16_875 * 8);
            let floor = (0.9 * rate.delivered_bps()) as u64;
            eprintln!("stalled pair: capacity {:?}, estimate {estimate}, delivered 270000, floor {floor} bit/s", rate.capacity_bps());
            assert!(rate.measured() && !rate.in_startup(), "the pair must take the dispersion branch");
            assert!(estimate >= floor, "a stalled pair proposed {estimate} bit/s below the delivery floor {floor}");
        }
    }

    const OPENING_BYTES: u64 = TRAIN_PACKETS as u64 * 1_200;

    fn send_opening_train(rate: &mut RateEstimator, at: u64) -> NonZeroU32 {
        for i in 0..TRAIN_PACKETS {
            assert!(rate.train_allowance(at, 1_200), "opening packet {i} at {at} µs needs its allowance");
            rate.on_train_sent(at, 1_200);
        }
        assert!(!rate.train_allowance(at, 1_200), "only eight packets get the exemption");
        rate.train_serial().expect("the sent train has an open round")
    }

    // Each 1,200-byte packet takes 9.6 ms through the 1 Mbit/s link after its 20 ms latency.
    fn report_opening_packets(rate: &mut RateEstimator, serial: NonZeroU32, send: u64, packets: std::ops::RangeInclusive<usize>) {
        for i in packets {
            let arrival = send + 20_000 + i as u64 * 9_600;
            rate.on_arrival(send, arrival, 1_200);
            rate.on_train_arrival(serial, arrival);
        }
    }

    fn opening_train(spacing_us: u64) -> RateEstimator {
        let mut rate = RateEstimator::unmeasured();
        let serial = send_opening_train(&mut rate, 0);
        for i in 1..=TRAIN_PACKETS {
            let arrival = i as u64 * spacing_us;
            rate.on_arrival(0, arrival, 1_200);
            rate.on_train_arrival(serial, arrival);
        }
        rate.set_window_sent(OPENING_BYTES, 0);
        rate.update(100_000, 20_000, OPENING_BYTES * 8);
        rate
    }

    #[test]
    fn a_dispersed_train_sets_the_estimate_to_its_service_rate() {
        let rate = opening_train(9_600);
        assert!(rate.estimate_bps().abs_diff(900_000) <= 9_000, "dispersed train gave {} bit/s", rate.estimate_bps());
        assert!(rate.train_done() && rate.measured() && !rate.in_startup());
    }

    #[test]
    fn an_opening_train_reported_after_the_wait_still_measures_the_path() {
        let link = PathConfig { rate_bps: 1_000_000, ..PathConfig::default() };
        let mut prompt = None;
        for (report_us, rtt_us) in [
            (150_000, 40_000),  // prompt
            (250_000, 40_000),  // the old wait plus one feedback interval
            (700_000, 40_000),  // a report 700 ms late on a near path
            (700_000, 650_000), // a far path: the round trip itself is 650 ms
        ] {
            let mut rate = RateEstimator::unmeasured();
            let serial = send_opening_train(&mut rate, 0);
            // No wake between the sends and the report touches the train.
            report_opening_packets(&mut rate, serial, 0, 1..=TRAIN_PACKETS);
            rate.set_window_sent(OPENING_BYTES, 0);
            rate.update(report_us, rtt_us, OPENING_BYTES * 8);
            let outcome = (rate.estimate_bps(), rate.capacity_bps(), rate.train_done(), rate.in_startup(), rate.measured());
            eprintln!("report at {report_us} µs, RTT {rtt_us} µs: (estimate, capacity, done, startup, measured) = {outcome:?}");
            assert_eq!(outcome, *prompt.get_or_insert(outcome), "report at {report_us} µs, RTT {rtt_us} µs changed the opening measurement");
            assert!(rate.measured(), "the report at {report_us} µs with RTT {rtt_us} µs must measure immediately");

            let mut call = Call::new(link, 1);
            call.now_us = report_us;
            call.rate = rate;
            call.app_bps = 250_000;
            call.begin_window();
            call.run_to(4, |_| {});
            assert!(call.rate.measured(), "the 250 kbit/s share must keep its measurement (report {report_us} µs, RTT {rtt_us} µs)");
            assert_eq!(call.rate.events.unreported_trains, 0, "the share must keep its opening report (report {report_us} µs, RTT {rtt_us} µs)");
        }
    }

    #[test]
    fn a_far_path_report_before_the_train_does_not_abandon_it() {
        let prompt = opening_train(9_600);
        for rtt in [650_000, 40_000] {
            let mut rate = RateEstimator::unmeasured();
            let first = send_opening_train(&mut rate, 0);
            rate.update(700_000, rtt, OPENING_BYTES * 8); // only earlier hops were covered
            if rtt == 650_000 {
                assert_eq!(rate.train_serial(), Some(first), "700 ms is within the far path's 1.5 s deadline");
                assert_eq!(rate.events.unreported_trains, 0, "the far path must retain its opener");
                report_opening_packets(&mut rate, first, 0, 1..=TRAIN_PACKETS);
                rate.set_window_sent(OPENING_BYTES, 0);
                rate.update(750_000, rtt, OPENING_BYTES * 8);
                assert!(rate.measured(), "the far path must measure the late opener");
                assert_eq!((rate.estimate_bps(), rate.capacity_bps()), (prompt.estimate_bps(), prompt.capacity_bps()),
                    "the far path's dispersion must match the prompt measurement");
            } else {
                assert_eq!(rate.train_serial(), None, "700 ms exceeds the near path's 280 ms deadline");
                assert_eq!(rate.events.unreported_trains, 1, "the near path must abandon the missing opener once");
                let retry = send_opening_train(&mut rate, 700_000);
                assert_ne!(retry, first, "the retry must have a fresh serial");
                report_opening_packets(&mut rate, first, 0, 1..=TRAIN_PACKETS);
                rate.set_window_sent(OPENING_BYTES, 0);
                rate.update(750_000, rtt, 2 * OPENING_BYTES * 8);
                assert_eq!((rate.measured(), rate.train_done(), rate.capacity_bps(), rate.events.unreported_trains),
                    (false, false, None, 1), "the abandoned opener's report must leave its retry unmeasured and open");
                assert_eq!(rate.train_serial(), Some(retry), "the stale report must preserve the retry's round");
                report_opening_packets(&mut rate, retry, 700_000, 1..=TRAIN_PACKETS);
                rate.update(850_000, rtt, 2 * OPENING_BYTES * 8);
                assert!(rate.measured(), "the near path must measure the retry from its own arrivals");
            }
        }
    }

    #[test]
    fn a_train_reported_in_two_parts_is_one_measurement() {
        let mut rate = RateEstimator::unmeasured();
        let serial = send_opening_train(&mut rate, 0);
        report_opening_packets(&mut rate, serial, 0, 1..=5);
        rate.set_window_sent(OPENING_BYTES, 0);
        rate.update(300_000, 280_000, OPENING_BYTES * 8);
        assert_eq!(rate.train_serial(), Some(serial), "five arrivals must leave the same round open");
        assert!(!rate.measured(), "five of eight arrivals must wait for the rest of the report");
        assert_eq!(rate.events.unreported_trains, 0, "the partial report must count as progress");
        report_opening_packets(&mut rate, serial, 0, 6..=TRAIN_PACKETS);
        rate.update(350_000, 280_000, OPENING_BYTES * 8);
        assert!(rate.measured() && rate.train_done(), "the two reports must resolve one opening measurement");
        assert_eq!(rate.events.unreported_trains, 0, "a train accounted for in two parts must never be abandoned");
    }

    #[test]
    fn a_train_with_a_lost_packet_is_measured_from_the_rest() {
        let mut rate = RateEstimator::unmeasured();
        let serial = send_opening_train(&mut rate, 0);
        report_opening_packets(&mut rate, serial, 0, 1..=3);
        rate.on_train_lost(serial);
        report_opening_packets(&mut rate, serial, 0, 5..=TRAIN_PACKETS);
        rate.set_window_sent(OPENING_BYTES, 0);
        rate.update(300_000, 40_000, OPENING_BYTES * 8);
        assert!(rate.measured() && rate.train_done(), "seven regular arrivals and one loss must complete the measurement");
        assert_eq!(rate.events.discarded_trains, 0, "one missing packet must pass the skew check at this spacing");
        assert_eq!(rate.events.unreported_trains, 0, "an explicitly lost packet is accounted for");
    }

    #[test]
    fn an_unaccounted_train_is_sent_again() {
        let mut rate = RateEstimator::unmeasured();
        for i in 0..TRAIN_ROUNDS {
            let send = u64::from(i) * 300_000;
            let serial = send_opening_train(&mut rate, send);
            for report in 1..=5 {
                rate.update(send + report * FEEDBACK_US, 40_000, OPENING_BYTES * 8);
                assert_eq!(rate.train_serial(), Some(serial), "round {i} must stand at empty report {report}");
            }
            rate.update(send + 300_000, 40_000, OPENING_BYTES * 8);
            assert_eq!(rate.train_serial(), None, "the first report past 280 ms must abandon round {i}");
            assert_eq!(rate.events.unreported_trains, u32::from(i) + 1, "each abandoned round counts once");
            assert_eq!(rate.train_done(), i + 1 == TRAIN_ROUNDS, "only the last abandoned round ends training");
        }
        assert!(!rate.measured(), "unreported packets cannot establish a measurement");
    }

    #[test]
    fn a_quiet_opener_with_three_arrivals_is_sent_again() {
        let mut rate = RateEstimator::unmeasured();
        let first = send_opening_train(&mut rate, 0);
        report_opening_packets(&mut rate, first, 0, 1..=3);
        for _ in 3..TRAIN_PACKETS { rate.on_train_lost(first); }
        rate.set_window_sent(OPENING_BYTES, 0);
        rate.update(150_000, 40_000, OPENING_BYTES * 8);
        assert_eq!(rate.events.unreported_trains, 1, "three arrivals are insufficient for a quiet opener");
        assert!(!rate.train_done(), "the pending quiet opener must retain its phase for a retry");
        let retry = send_opening_train(&mut rate, 150_000);
        assert_ne!(retry, first, "a quiet retry must start a new round");
    }

    #[test]
    fn a_report_for_a_finished_round_changes_nothing() {
        let mut control = None;
        for repeat in [false, true] {
            let mut rate = RateEstimator::unmeasured();
            // Two audio heads (one lost) and a video tail. A measured pair advances to another round.
            rate.on_audio_sent(0, 72);
            rate.on_audio_sent(0, 72);
            assert!(rate.train_allowance(0, 348), "the video tail must fit after the audio heads");
            rate.on_train_sent(0, 348);
            let first = rate.train_serial().expect("the pair must have a serial");
            rate.on_train_lost(first);
            for (arrival, bytes) in [(20_000, 72), (22_784, 348)] {
                rate.on_arrival(0, arrival, bytes);
                rate.on_train_arrival(first, arrival);
            }
            rate.update(40_000, 40_000, 0);
            assert_eq!(rate.capacity_bps(), Some(1_000_000), "the pair must resolve with its measured capacity");
            rate.on_audio_sent(50_000, 72);
            assert!(rate.train_allowance(50_000, 348), "the next round must accept its video tail");
            rate.on_train_sent(50_000, 348);
            let next = rate.train_serial().expect("the next round must be open");
            assert_ne!(next, first, "a measured round's serial must retire");
            if repeat {
                rate.on_train_arrival(first, 20_000);
                rate.on_train_arrival(first, 22_784);
                rate.on_train_lost(first);
            }
            rate.update(60_000, 40_000, 0);
            assert_eq!(rate.train_serial(), Some(next), "the previous pair's report cannot resolve the new round");
            for (arrival, bytes) in [(70_000, 72), (75_568, 348)] {
                rate.on_arrival(50_000, arrival, bytes);
                rate.on_train_arrival(next, arrival);
            }
            rate.update(90_000, 40_000, 0);
            assert_eq!(rate.capacity_bps(), Some(500_000), "the next round must measure its own slower dispersion");
            let outcome = (rate.estimate_bps(), rate.capacity_bps(), rate.train_done(), rate.in_startup(), rate.measured(), rate.loss_events());
            assert_eq!(outcome, *control.get_or_insert(outcome), "repeating the old verdicts must preserve the new round's outcome");
        }
    }

    #[test]
    fn an_app_limited_estimate_stays_within_its_measured_capacity() {
        let mut rate = opening_train(9_600);
        assert_eq!(rate.estimate_bps(), 900_000);
        exercise_app_limited_cap(&mut rate, 5_000);
    }

    #[test]
    fn a_seed_carries_its_capacity_cap() {
        let mut rate = RateEstimator::seeded(900_000, Some(1_000_000));
        exercise_app_limited_cap(&mut rate, 0);
        rate.reset_delay_base();
        assert_eq!(rate.capacity_bps(), None, "the new baseline forgets a seeded capacity");
    }

    fn exercise_app_limited_cap(rate: &mut RateEstimator, expected_queue_us: u64) {
        let mut now = 100_000;
        let mut sent: Vec<_> = rate.arrivals.iter().map(|(p, bytes)| (p.send_us, *bytes as u64)).collect();
        let mut report = |rate: &mut RateEstimator| {
            now += 40_000;
            // 775 wire bytes every 8 ms. Transit is 5 ms above the train's 9.6 ms minimum.
            for i in 0..5 {
                let arrival = now - 20_000 - (4 - i) * 8_000;
                sent.push((arrival - 14_600, 775));
                rate.on_arrival(arrival - 14_600, arrival, 775);
            }
            rate.on_settled(0, 5);
            let (from, to) = rate.delivery_send_span().unwrap();
            rate.set_window_sent(sent.iter().filter(|(at, _)| (from..=to).contains(at)).map(|(_, bytes)| *bytes).sum(), 0);
            rate.update(now, 40_000, 775_000)
        };
        rate.set_wanted(800_000);
        let mut peak = rate.estimate_bps();
        for _ in 0..125 {
            peak = peak.max(report(rate));
        }
        assert_eq!(rate.queue_delay_us(), expected_queue_us);
        assert!(peak <= 900_000, "app-limited peak over five seconds was {peak} bit/s");

        rate.set_wanted(1_500_000);
        let mut first_rise_ms = None;
        for tick in 1..=50 {
            if report(rate) > 900_000 { first_rise_ms.get_or_insert(tick * 40); }
        }
        eprintln!("app-limited peak {peak} bit/s; raised demand first passed 900000 at {first_rise_ms:?} ms, reached {} bit/s in two seconds", rate.estimate_bps());
        assert!(first_rise_ms.is_some(), "higher demand must permit growth within two seconds");
    }

    #[test]
    fn a_train_measures_only_its_back_to_back_pairs() {
        for after_pause in [1_200, 210] {
            let mut rate = RateEstimator::unmeasured();
            assert!(rate.train_allowance(0, 72));
            rate.on_train_sent(0, 72);
            let serial = rate.train_serial().unwrap();
            rate.on_arrival(0, 2_000, 72);
            rate.on_train_arrival(serial, 2_000);

            // A 40 ms sender pause precedes the burst. Only its six 1,200-byte pairs measure the link.
            let mut arrival = 42_000;
            for i in 0..7 {
                let bytes = if i == 0 { after_pause } else { 1_200 };
                assert!(rate.train_allowance(40_000, bytes));
                rate.on_train_sent(40_000, bytes);
                arrival += bytes as u64 * 8;
                rate.on_arrival(40_000, arrival, bytes);
                rate.on_train_arrival(serial, arrival);
            }
            let wire_bytes = 72 + after_pause as u64 + 6 * 1_200;
            rate.set_window_sent(wire_bytes, 0);
            let estimate = rate.update(130_000, 20_000, wire_bytes * 8);
            assert_eq!(rate.loss_events().discarded_trains, 0, "{after_pause}-byte hop after the sender pause");
            assert!(estimate.abs_diff(900_000) <= 9_000, "a 1 Mbit/s burst after the sender gap gave {estimate} bit/s");
            assert!(rate.measured() && !rate.in_startup(), "the six back-to-back pairs must establish the rate");
        }
    }

    #[test]
    fn an_undispersed_train_keeps_startup_and_raises_the_floor() {
        let rate = opening_train(50);
        assert!(rate.estimate_bps() >= 28_560_000, "seven packets over the 2 ms floor gave {} bit/s", rate.estimate_bps());
        assert!(rate.measured() && rate.in_startup());
    }

    #[test]
    fn a_seeded_estimator_sends_no_train() {
        let mut rate = RateEstimator::seeded(1_500_000, None);
        rate.on_audio_sent(0, 210);
        assert_eq!(rate.estimate_bps(), 1_500_000);
        assert!(rate.measured() && !rate.train_allowance(0, 348) && !rate.in_startup());
    }

    #[test]
    fn audio_rounds_use_the_first_audio_after_feedback_and_its_wire_budget() {
        for bps in [300_000_u64, 1_000_000, 1_500_000] {
            let mut rate = RateEstimator::unmeasured();
            rate.on_audio_sent(0, 210);
            assert!(!rate.train_allowance(1, 348));
            let mut sent_bytes = 0;
            for index in 0..3 {
                let now = 20_000 + index * 40_000;
                rate.on_audio_sent(now, 210);
                let known = if index == 0 { START_BPS } else { bps };
                let budget = known * 18_000 / 8_000_000;
                let expected = if index == 0 { 1 } else { (budget - 210) / 348 };
                let mut count = 0;
                while rate.train_allowance(now, 348) {
                    rate.on_train_sent(now, 348);
                    count += 1;
                    assert!(count <= expected, "round {index} exceeded its {budget}-byte budget");
                }
                assert_eq!(count, expected);
                let serial = rate.train_serial().unwrap();
                for i in 0..=count {
                    let arrival = now + 20_000 + (210 + i * 348) * 8_000_000 / bps;
                    rate.on_arrival(now, arrival, if i == 0 { 210 } else { 348 });
                    rate.on_train_arrival(serial, arrival);
                }
                rate.on_audio_sent(now + 20_000, 210);
                assert!(!rate.train_allowance(now + 20_000, 348), "the prior round still awaits feedback");
                sent_bytes += 210 + count * 348;
                rate.set_window_sent(sent_bytes, 0);
                sent_bytes += 210; // The later audio is in the next report's span.
                rate.update(now + 39_000, 40_000, bps);
                assert!(rate.estimate_bps().abs_diff(bps * 9 / 10) < bps / 100);
                assert_eq!(rate.train_done(), index == 2);
                assert!(!rate.train_allowance(now + 39_001, 348));
            }
        }
    }

    #[test]
    fn an_undispersed_or_lost_pair_advances_with_only_its_evidence() {
        for seen in [1, 2] {
            let mut rate = RateEstimator::unmeasured();
            rate.on_audio_sent(0, 210);
            assert!(rate.train_allowance(0, 348));
            rate.on_train_sent(0, 348);
            let serial = rate.train_serial().unwrap();
            rate.on_arrival(0, 20_000, 210);
            rate.on_train_arrival(serial, 20_000);
            if seen == 2 {
                rate.on_arrival(0, 20_050, 348);
                rate.on_train_arrival(serial, 20_050);
            } else { rate.on_train_lost(serial); }
            rate.set_window_sent(210 + 348, 0);
            rate.update(59_000, 40_000, 0);
            assert_eq!(rate.measured(), seen == 2);
            assert!(rate.in_startup());
            assert_eq!(rate.estimate_bps(), if seen == 2 { 1_183_200 } else { START_BPS });
            rate.on_audio_sent(60_000, 210);
            // known_bps is doubled only for the undispersed pair.
            assert_eq!(rate.train.known_bps, if seen == 2 { 2 * START_BPS } else { START_BPS });
            assert!(rate.train_allowance(60_000, 348));
        }
    }

    #[test]
    fn reported_audio_seeds_startup_and_sizes_the_pair_before_an_overuse_cut() {
        let mut rate = RateEstimator::unmeasured();
        for i in 0..25 {
            rate.on_arrival(i * 20_000, i * 20_000 + 10_000, 1036);
        }
        // 25 real stereo datagrams in the half-second window delivered 414,400 bit/s.
        rate.set_window_sent(25 * 1036, 0);
        assert_eq!(rate.update(500_000, 40_000, 414_400), 372_960);
        assert!(rate.measured() && rate.in_startup());
        rate.on_audio_sent(500_000, 210);
        assert!(rate.train_allowance(500_000, 722), "the pair fits the measured 932-byte budget");
        rate.on_train_sent(500_000, 722);
        let serial = rate.train_serial().unwrap();

        // The head has 110 ms of extra transit time. Its tail is still outstanding.
        rate.on_arrival(500_000, 620_000, 210);
        rate.on_train_arrival(serial, 620_000);
        let delivered = rate.delivered_bps();
        // The head and its outstanding tail share the last send timestamp.
        rate.set_window_sent(rate.delivered_bytes as u64 + 722, 0);
        let cut = rate.update(660_000, 40_000, 414_400);
        assert_eq!(rate.loss_events().tested_cuts, 1);
        assert_eq!(cut, (0.85 * delivered) as u64);
        assert!(cut < (0.9 * delivered) as u64, "the startup seed must allow the queue to drain");
    }

    #[test]
    fn the_shortest_recent_audio_period_and_every_head_limit_the_pair() {
        let mut rate = RateEstimator::unmeasured();
        for at in [0, 20_000, 30_000, 50_000] { rate.on_audio_sent(at, 150); }
        // 10 ms period minus 2 ms gives 300 B. Both heads in this wake count.
        rate.on_audio_sent(50_000, 60);
        assert!(!rate.train_allowance(50_000, 91));
        assert!(rate.train.phase == TrainPhase::Pair && !rate.measured());
        rate.on_audio_sent(160_000, 210);
        assert!(rate.train_allowance(160_000, 465), "a waiting pair rechecks at the next eligible audio head");
        rate.on_train_sent(160_000, 465);
        assert!(!rate.train_allowance(160_000, 1), "a delayed pair still sends exactly one video");
        let mut rate = RateEstimator::unmeasured();
        for at in [0, 10_000, 120_000] { rate.on_audio_sent(at, 210); }
        assert!(rate.train_allowance(120_000, 465), "the old short interval has aged out");
    }

    #[test]
    fn trend_distinguishes_constant_delay_from_a_growing_queue() {
        let mut trend = Trend::new();
        let group = |trend: &mut Trend, at: u64, extra_us: u64| {
            for within in [0, 2_000, 5_000] {
                trend.record(Packet {
                    send_us: 1_000_000 + at + within,
                    arrival_us: 20_000 + at + within + extra_us,
                });
            }
            (trend.slope, trend.overuse)
        };
        for i in 0..65 {
            let (slope, overuse) = group(&mut trend, i * 10_000, 0);
            assert!(slope.abs() < 1e-10 && !overuse, "constant transit time gave slope {slope}, overuse {overuse}");
        }
        let mut at = 64 * 10_000;
        for i in 0..40 {
            at += 25_000;
            let packets = if i < 10 { 1 } else { 3 };
            for k in 0..packets {
                trend.record(Packet {
                    send_us: 1_000_000 + at,
                    arrival_us: 20_000 + at + k * 9_000,
                });
            }
            assert!(trend.slope.abs() < 1e-10 && !trend.overuse,
                "a larger burst alone read as a queue at group {i}: slope {}, overuse {}", trend.slope, trend.overuse);
        }
        let detected = (1..=12).find(|i| group(&mut trend, at + i * 10_000, i * 5_000).1);
        eprintln!("trend detected 5 ms/group growth at group {detected:?}");
        assert!(detected.is_some(), "5 ms more delay per group went undetected for 12 groups");
    }

    #[test]
    fn growth_waits_for_a_standing_queue_not_for_a_frames_own_tail() {
        let mut rate = RateEstimator::seeded(500_000, None);
        rate.set_wanted(2_000_000);
        let mut now = 20_000;
        rate.on_arrival(0, now, 1_000);
        rate.update(now, 40_000, rate.estimate_bps());

        let mut send_us = 0;
        let mut report = |rate: &mut RateEstimator, transit_us: u64, fall_us: u64| {
            for transit in [transit_us, transit_us - fall_us] {
                for tail_us in [0, 12_000, 24_000] {
                    rate.on_arrival(send_us, send_us + transit + tail_us, 1_000);
                }
                send_us += 25_000;
            }
            now += 50_000;
            let before = rate.estimate_bps();
            (before, rate.update(now, 40_000, before))
        };

        for i in 0..12 {
            let (before, after) = report(&mut rate, 20_000 - 2 * i * 200, 200);
            if i > 0 {
                assert!(rate.trend.slope < 0.0, "the leg needs a falling trend");
                assert_eq!(rate.queue_delay_us(), 24_000, "the last packet must see the frame's tail");
                assert!(after > before, "a frame's own tail held growth at report {i}: {before} to {after}");
            }
        }

        rate.trend = Trend::new();
        let minimum_transit = 20_000 - 23 * 200;
        for i in 0..8 {
            let (before, after) = report(&mut rate, minimum_transit + 40_000 - 2 * i * 500, 500);
            if i >= 2 {
                assert!(rate.trend.slope < 0.0, "the standing leg needs a falling trend by the third report");
            }
            if rate.trend.slope < 0.0 {
                assert_eq!(after, before, "growth did not wait for a queue that stood through the report");
            }
        }
        let before = rate.estimate_bps();
        assert_eq!(rate.update(now + 50_000, 40_000, before), before,
            "a report with no arrival forgot the standing queue");
    }

    #[test]
    fn an_app_limited_trend_blip_cuts_from_the_estimate() {
        // The cut report logged both spans and the trend detector's verdict. Its preceding
        // summary still had 225,008 bit/s sent over one second and 985,167 bit/s wanted.
        let cases = [
            ("still", 265_638, 499_537, 498_000, 9_194, 0, 4_694, 225_008),
            ("still with queue", 265_638, 499_537, 498_000, 9_194, 0, 120_000, 225_008),
            // Twenty 500-byte datagrams in 400 ms fill a 200 kbit/s estimate.
            ("filling", 200_000, 400_000, 400_000, 10_000, 0, 4_694, 200_000),
            ("20% loss", 200_000, 400_000, 400_000, 10_000, 1, 30_000, 200_000),
            ("40% loss", 200_000, 400_000, 400_000, 10_000, 2, 30_000, 200_000),
        ];
        let mut cuts = Vec::new();
        for (case, estimate, send_span, arrival_span, bytes, lost_per_five, queue, sent_bps) in cases {
            let mut rate = RateEstimator::seeded(estimate, None);
            rate.set_wanted(985_167);
            for i in 0..20 {
                // Keep the two endpoints even in the loss cases.
                if (1..=lost_per_five).contains(&(i % 5)) { continue; }
                let len = (i + 1) * bytes / 20 - i * bytes / 20;
                rate.on_arrival(2_300_000 + i * send_span / 19, 2_320_000 + i * arrival_span / 19, len as usize);
            }
            rate.on_settled(4 * lost_per_five, 20 - 4 * lost_per_five);
            rate.queue_delay_us = queue;
            rate.trend.overuse = true;
            assert_eq!(rate.delivery_spans_us(), (arrival_span, send_span));
            rate.set_window_sent(bytes, 0);
            let cut = rate.update(2_865_067, 40_000, sent_bps);
            eprintln!("{case}: delivered {} bit/s, cut to {cut} bit/s", rate.delivered_bps());
            cuts.push((cut, rate.events.tested_cuts, rate.events.untested_cuts));
        }
        // Steady traffic through a standing queue: each 500 ms carries 9,194 bytes.
        // The first probe establishes the empty-path transit time before the queue forms.
        let mut rate = RateEstimator::seeded(265_638, None);
        rate.set_wanted(147_104);
        rate.on_arrival(0, 0, 200);
        let mut backoffs = Vec::new();
        for hop in 0..220 {
            let send = 1_000_000 + hop * 10_000;
            let arrival = send + 150_000;
            let bytes = (hop + 1) * 9_194 / 50 - hop * 9_194 / 50;
            rate.on_arrival(send, arrival, bytes as usize);
            // Fill the one-second sending history, then back off once every 200 ms.
            if hop >= 99 && (hop - 99) % 20 == 0 {
                assert_eq!(rate.queue_delay_us(), 150_000);
                assert_eq!(rate.delivered_bps(), 147_104.0);
                rate.set_window_sent(9_194, 0);
                let bps = rate.update(arrival, 150_000, 147_104);
                if backoffs.is_empty() {
                    assert_eq!((bps, rate.events.untested_cuts), (225_792, 1),
                        "the first standing-queue report must cut from the estimate");
                }
                backoffs.push(bps);
            }
        }
        let events = rate.loss_events();
        eprintln!("standing queue: {backoffs:?} bit/s, {} tested, {} untested",
            events.tested_cuts, events.untested_cuts);
        let floor = 125_038;
        assert!(backoffs.iter().all(|&bps| bps >= floor), "a backoff crossed the floor: {backoffs:?}");
        let reached = backoffs[..6].iter().position(|&bps| bps == floor).expect("six backoffs must reach the floor");
        assert!(backoffs[reached..].iter().all(|&bps| bps == floor), "the floor must hold: {backoffs:?}");
        assert_eq!(cuts, [(225_792, 0, 1), (225_792, 0, 1), (136_000, 1, 0),
                          (108_800, 1, 0), (81_600, 1, 0)]);

        // Each sender is idle until the packets at the end of the 500 ms delivery window.
        let mut sparse_cuts = Vec::new();
        for (case, packets, packet_bytes, spacing) in [
            ("one packet", 1, 1_200, 0),
            ("10 ms still burst", 2, 750, 10_000),
            ("200 ms at 200 kbit/s", 5, 1_000, 50_000),
        ] {
            let mut rate = RateEstimator::seeded(200_000, None);
            let span = (packets - 1) * spacing;
            for i in 0..packets {
                let send = 1_000_000 - span + i * spacing;
                rate.on_arrival(send, send + 20_000, packet_bytes as usize);
            }
            assert_eq!(rate.delivery_spans_us(), (span, span));
            assert_eq!(rate.queue_delay_us(), 0);
            rate.trend.overuse = true;
            let bytes = packets * packet_bytes;
            rate.set_window_sent(bytes, 0);
            let cut = rate.update(1_040_000, 40_000, bytes * 8);
            let events = rate.loss_events();
            eprintln!("{case}: delivered {} bit/s, cut to {cut} bit/s, {} tested, {} untested",
                rate.delivered_bps(), events.tested_cuts, events.untested_cuts);
            sparse_cuts.push((cut, events.tested_cuts, events.untested_cuts));
        }
        assert_eq!(sparse_cuts, [(170_000, 0, 1); 3], "a sparse window only justifies an untested cut");
    }

    #[test]
    fn a_failed_probe_returns_to_the_pre_probe_estimate() {
        let mut rate = RateEstimator::seeded(308_682, None);
        let probe = rate.probe_snapshot(4_580_000);
        rate.on_arrival(3_000_000, 3_037_000, 200);
        // Reconstruct the reported spans, with ten 1,036-byte sound packets at the tail.
        for i in 0..=22 {
            let bytes = if i < 13 { (i + 1) * 1_452 / 13 - i * 1_452 / 13 } else { 1_036 };
            rate.on_arrival(4_320_000 + i * 20_000, 4_360_000 + i * 497_300 / 22, bytes as usize);
        }
        assert_eq!(rate.delivery_spans_us(), (497_300, 440_000));
        assert_eq!((rate.delivered_bytes, rate.queue_delay_us()), (11_812, 60_300));
        rate.set_window_sent(11_812, 10_360);
        rate.set_window_probe(Some(probe));
        rate.trend.overuse = true;
        let after = rate.update(4_860_000, 100_000, 140_288);
        let events = rate.loss_events();
        eprintln!("4.86 s probe: 308682 -> {after} bit/s, {} failed probes, {} tested, {} untested",
            events.failed_probes, events.tested_cuts, events.untested_cuts);
        assert_eq!((after, events.failed_probes, events.tested_cuts, events.untested_cuts), (308_682, 1, 0, 0));
        assert_eq!((rate.failed_sound_probe(), rate.last_cut_us()), (Some(probe.start_us), None));
        // Discard a gain made during the probe, and preserve a lower intervening estimate.
        for (now, before, expected) in [(5_060_000, 330_000, 308_682), (5_260_000, 300_000, 300_000)] {
            rate.estimate = before as f64;
            assert_eq!(rate.update(now, 100_000, 140_288), expected);
        }
    }

    #[test]
    fn a_capacity_drop_during_a_probe_is_cut_once_the_probe_clears() {
        const START: u64 = 1_000_000;
        const FIRST_REPORT: u64 = START + 400_000;
        const REPORT_US: u64 = 50_000;
        const RTT_US: u64 = 150_000;
        const BYTES: u64 = 375;
        let mut rate = RateEstimator::seeded(300_000, None);
        let probe = rate.probe_snapshot(START);
        // 300 kbit/s for the probe. Halfway through, the link takes twice as long per packet.
        let mut packets = Vec::new();
        let mut arrival = START;
        for send in (START..FIRST_REPORT).step_by(10_000) {
            arrival = arrival.max(send) + if send < START + 200_000 { 10_000 } else { 20_000 };
            packets.push((send, arrival, true));
        }
        let last_probe_arrival = arrival;
        let gate = RTT_US.max(200_000);
        let deadline = last_probe_arrival + DELIVERY_WINDOW_US + gate + REPORT_US;
        let end = deadline + 6 * gate;
        // The first congested report ends the probe. Ordinary traffic keeps the 150k link busy.
        for send in (FIRST_REPORT..=end).step_by(20_000) {
            arrival = arrival.max(send) + 20_000;
            packets.push((send, arrival, false));
        }

        let mut received = 0;
        let mut holds = Vec::new();
        let mut cuts = Vec::new();
        for now in (FIRST_REPORT..=end).step_by(REPORT_US as usize) {
            let arrived = packets.partition_point(|&(_, at, _)| at <= now);
            for &(send, at, _) in &packets[received..arrived] {
                rate.on_arrival(send, at, BYTES as usize);
            }
            rate.on_settled(0, (arrived - received) as u64);
            received = arrived;
            let (from, to) = rate.delivery_send_span().unwrap();
            let window = packets.iter().filter(|&&(send, _, _)| (from..=to).contains(&send));
            let bytes = BYTES * window.clone().count() as u64;
            let probe_bytes = BYTES * window.filter(|p| p.2).count() as u64;
            rate.set_window_sent(bytes, probe_bytes);
            rate.set_window_probe((probe_bytes > 0).then_some(probe));
            let sent = packets.iter().filter(|&&(send, _, _)| (now - 1_000_000..=now).contains(&send)).count();
            let bps = rate.update(now, RTT_US, sent as u64 * BYTES * 8);
            if rate.last_overuse.is_some_and(|(at, _)| at == now) {
                if probe_bytes > 0 {
                    assert_eq!(bps, 300_000, "hold at {now} us with {probe_bytes} probe bytes");
                    holds.push(now);
                } else {
                    assert_eq!(rate.delivered_bps(), 150_000.0);
                    cuts.push((now, bps));
                }
            }
        }
        assert_eq!(holds.first(), Some(&FIRST_REPORT));
        assert_eq!(rate.events.failed_probes as usize, holds.len());
        let (first_cut, bps) = cuts[0];
        eprintln!("capacity drop: {} probe holds at 300000, first ordinary cut {} ms after last probe arrival (to {bps}, bound {} ms), ordinary decisions {cuts:?}", holds.len(),
            (first_cut - last_probe_arrival) / 1_000, (deadline - last_probe_arrival) / 1_000);
        assert!((last_probe_arrival + DELIVERY_WINDOW_US..=deadline).contains(&first_cut) && bps < 300_000);
        let floor = 127_500;
        assert!(cuts.iter().all(|&(_, bps)| bps >= floor));
        let at_floor = cuts.iter().position(|&(_, bps)| bps == floor).expect("persistent overuse reaches 0.85 × delivered");
        assert!(at_floor < 6 && cuts.len() > at_floor + 1);
        assert!(cuts[at_floor..].iter().all(|&(_, bps)| bps == floor));
    }

    #[test]
    fn bunched_arrivals_keep_startup_and_back_off_only_to_the_delivered_floor() {
        let mut rate = RateEstimator::new(3_000_000);
        rate.on_arrival(0, 0, 250);
        // A second of 100 kbit/s voice is stamped in a bunch after a receiver stall.
        for i in 0..50 {
            rate.on_arrival(1_000_000 + i * 20_000, 2_100_000 + i * 1_000, 250);
        }
        assert_eq!(rate.delivery_spans_us(), (49_000, 980_000));
        rate.set_window_sent(50 * 250, 0);
        assert_eq!(rate.update(2_200_000, 40_000, 100_000), 2_550_000);
        assert!(rate.startup, "a bunched report cannot establish the end of startup");
        assert_eq!(rate.events.untested_cuts, 1);

        let floor = 0.85 * rate.delivered_bps();
        // Repeat the same overuse signal past the point where 15% cuts would cross the floor.
        for i in 1..=20 {
            rate.update(2_200_000 + i * 200_000, 40_000, 100_000);
            assert!(rate.estimate >= floor, "backoff {i} crossed the delivered floor {floor}");
        }
        assert_eq!(rate.estimate, floor, "repeated overuse should reach the delivered floor");
        assert_eq!((rate.events.tested_cuts, rate.events.untested_cuts), (0, 21));
        assert!(rate.startup);
    }

    #[test]
    fn queue_backoff_uses_receiver_time_for_bytes_and_sender_time_for_rtt() {
        let mut rate = RateEstimator::new(300_000);
        rate.on_arrival(1_000_000, 10_000, 4_000);
        rate.on_arrival(1_200_000, 510_000, 3_000);
        rate.on_arrival(1_210_000, 480_000, 2_000);
        assert_eq!(rate.queue_delay_us(), 260_000, "the unknown clock offset cancels");
        assert_eq!(rate.delivery_send_span(), Some((1_200_000, 1_210_000)));
        rate.set_window_sent(3_000 + 2_000, 0);
        assert_eq!(rate.update(1_300_000, 350_000, 300_000), 68_000,
            "the half-second window includes the reordered packet and expires the oldest");

        rate.on_arrival(1_220_000, 1_030_000, 2_000);
        rate.set_window_sent(2_000, 0);
        assert_eq!(rate.update(1_500_000, 350_000, 300_000), 68_000, "a long RTT spaces the cuts");
        assert_eq!(rate.update(1_650_000, 350_000, 300_000), 57_800,
            "back off once the RTT has passed; a one-packet window is an untested cut");
        rate.on_settled(30, 0);
        assert_eq!(rate.update(1_950_000, 350_000, 300_000), 57_800, "loss from the recent queue backoff cannot cut again");

        rate.on_arrival(11_220_000, 11_030_000, 2_000);
        assert_eq!(rate.queue_delay_us(), 0, "the old transit minimum expires after ten seconds");
        assert_eq!(rate.update(11_300_000, 350_000, 0), 57_800, "the skipped loss decision consumed its counts");
        rate.on_arrival(11_230_000, 11_060_000, 2_000);
        assert_eq!(rate.queue_delay_us(), 20_000, "queue delay uses the new minimum");
        rate.reset_delay_base();
        assert_eq!(rate.queue_delay_us(), 0, "reset clears the old queue measurement");
        rate.on_arrival(11_240_000, 11_090_000, 2_000);
        assert_eq!(rate.queue_delay_us(), 0, "the first arrival on the new path sets its baseline");
    }

    #[test]
    fn loss_seed_pools_clean_counts_and_releases_startup_on_time_or_rate() {
        use crate::guard::{video_ask, Guard};

        // For 1/36 the Wilson formula gives 0.145218, rounded here to 0.145.
        let counts = [(0, 8, 333), (0, 12, 250), (1, 12, 361), (0, 16, 200),
                      (0, 24, 143), (1, 24, 207), (1, 36, 145), (10, 50, 333)];
        let readings = counts.map(|(lost, total, expected)| {
            let mut rate = RateEstimator::new(100_000);
            rate.update(0, 0, 0);
            rate.on_settled(lost, total - lost);
            rate.update(LOSS_INTERVAL_US, 0, 0);
            let level = rate.video_loss_level().unwrap_or_else(|| panic!("{lost}/{total} pooled packets must give a seed reading"));
            if (lost, total) == (0, 16) {
                let mut guard = Guard::new(Guard::rung_for(video_ask(100_000)));
                guard.tick(0, 100_000, 0, None);
                guard.tick(LOSS_INTERVAL_US, 200_000, 0, Some(level));
                assert_eq!(guard.ask_bps(), video_ask(200_000), "0/16 at {level} must release video to the full 200000 bit/s estimate");
            }
            (lost, total, expected, level)
        });
        for (lost, total, expected, level) in readings {
            assert_eq!((1000.0 * level).round() as u32, expected, "Wilson seed reading for {lost}/{total} was {level:.12}, expected {expected} thousandths");
        }

        let mut rate = RateEstimator::new(100_000);
        assert_eq!(rate.video_loss_level(), None, "video must wait for the first loss seed before any report");
        let at = |us: u64| 7_000_000 + us;
        rate.update(at(0), 40_000, 100_000);
        rate.on_settled(1, 0);
        rate.update(at(339_999), 40_000, 0);
        assert_eq!(rate.random_loss(), 0.0, "the pending loss must wait 300 ms plus the 40 ms RTT");
        rate.on_settled(0, 19);
        assert_eq!(rate.update(at(340_000), 40_000, 100_000), 100_000, "1/20 loss holds the seed rate");
        assert_eq!(rate.random_loss(), 0.05, "the first decision combines the settled reports into 1/20 loss");
        assert_eq!(rate.update(at(350_000), 40_000, 100_000), 100_000, "the seed hold lasts between decisions");
        rate.on_settled(7, 2);
        assert_eq!(rate.update(at(680_000), 40_000, 100_000), 100_000, "7/9 loss cannot cut the seed rate");
        rate.on_settled(1, 19);
        assert_eq!(rate.update(at(2_000_000), 40_000, 100_000), 100_000, "49 pooled packets still hold at two seconds");
        assert_eq!(rate.random_loss(), 9.0 / 49.0, "seed fractions must be pooled by packet count");
        rate.on_settled(1, 0);
        rate.update(at(2_340_000), 40_000, 0);
        assert_eq!(rate.random_loss(), 0.20, "the fiftieth packet completes a 10/50 seed");
        assert_eq!(rate.video_loss_level(), Some(0.20 + (0.20_f64 * 0.80 / 50.0).sqrt()), "video must use one standard error above 10/50 once seeded");
        rate.on_settled(1, 0);
        assert_eq!(rate.update(at(3_340_000), 40_000, 200_000), 200_000, "startup doubles while the 1/1 loss run stays open");
        assert_eq!(rate.random_loss(), 0.20, "the open run must leave the 10/50 seed alone");
        rate.on_settled(0, 9);
        rate.update(at(3_680_000), 40_000, 0);
        let decay = (-0.134_f64).exp();
        let expected = (10.0 * decay + 1.0) / (50.0 * decay + 10.0);
        assert!((rate.random_loss() - expected).abs() < 1e-12,
            "the cleared 1/10 run must join the seed decayed over 1.34 s, expected {expected}, got {}", rate.random_loss());

        let before_backoff = rate.random_loss();
        rate.on_arrival(0, 0, 1);
        rate.on_arrival(10_000, 120_000, 1);
        rate.set_window_sent(2, 0);
        assert_eq!(rate.update(at(3_740_000), 40_000, 200_000), MIN_BPS, "delay backoff respects the 16 kbit/s floor");
        rate.on_arrival(130_000, 130_000, 1);
        rate.set_window_sent(3, 0);
        rate.on_settled(0, 100);
        rate.update(at(4_140_000), 40_000, 0);
        assert_eq!(rate.random_loss(), before_backoff, "a 0/100 interval containing overuse must leave the level alone");

        let mut rate = RateEstimator::new(100_000);
        rate.update(at(0), 40_000, 100_000);
        rate.on_settled(1, 49);
        assert_eq!(rate.update(at(340_000), 40_000, 100_000), 100_000, "50 packets before two seconds still hold at exactly 2%");
        rate.on_settled(0, 1);
        assert_eq!(rate.update(at(1_340_000), 40_000, 100_000), 150_000, "a loss-free interval releases the hold up to 1.5 times sent");
        rate.on_settled(1, 0);
        let bps = rate.update(at(1_680_000), 40_000, 200_000);
        assert!(bps > 150_000, "at 1.5 times start the seed must end early even with 1/1 lost, got {bps} bit/s");
        assert_eq!(rate.random_loss(), 2.0 / 52.0, "the early seed pools all 52 packets at its last decision");
    }

    #[test]
    fn loss_alarm_accumulates_evidence_and_the_dip_distinguishes_random_from_clean() {
        let seeded = |lost, total| {
            let mut rate = RateEstimator::new(320_000);
            rate.update(0, 0, 0);
            rate.on_settled(lost, total - lost);
            rate.update(LOSS_SEED_US, 0, 0);
            assert!(rate.loss_seed.is_none(), "the {lost}/{total} seed must close before watching");
            rate
        };
        for (lost, total, per_interval, range) in [(0, 58, 2, 0.04..0.05), (6, 78, 6, 0.13..0.15)] {
            let mut rate = seeded(lost, total);
            for decision in 1..=40 {
                rate.on_settled(per_interval, 40 - per_interval);
                rate.update(LOSS_SEED_US + decision * LOSS_INTERVAL_US, 0, 0);
                assert_eq!(rate.events.alarms, 0, "{lost}/{total} seed with {per_interval}/40 lost must learn without an alarm on decision {decision}");
                if lost == 0 {
                    assert_eq!(rate.watch.sum, 0.0, "0/58 seed with 2/40 lost must clear on decision {decision}");
                }
            }
            let level = rate.random_loss();
            eprintln!("{lost}/{total} then 40 decisions of {per_interval}/40: final level {level:.10}");
            assert!(range.contains(&level), "{lost}/{total} seed after 40 decisions should learn loss in {range:?}, got {level}");
        }
        for (lost, total, expected) in [(0, 58, 723), (6, 78, 1499), (45, 300, 1706)] {
            let reference = seeded(lost, total).watch_reference();
            assert_eq!((reference * 10_000.0).round() as u64, expected, "{lost}/{total} watch reference was {reference}, expected {expected}/10000");
        }
        for low_losses in [5, 0] {
            // With 400 packets the young-level correction has faded at 1% loss.
            let mut rate = seeded(4, 400);
            rate.on_arrival(2_000_000, 2_000_000, 9_900);
            rate.set_window_sent(9_900, 0);
            // Taint only the first interval of the confirmed clean case.
            rate.interval_dirty = low_losses == 0;
            for interval in 1..=3 {
                rate.on_settled(5, 35);
                let bps = rate.update(2_000_000 + interval * LOSS_INTERVAL_US, 0, 0);
                let expected = if interval == 3 { 136_000 } else { 320_000 };
                assert_eq!(bps, expected, "5/40 interval {interval} at 1% level, expected {expected} bit/s for low case {low_losses}/40");
                assert_eq!(rate.events.alarms, u32::from(interval == 3), "only the third 5/40 interval should alarm, interval {interval}");
                assert_eq!(rate.random_loss(), 0.01, "open 5/40 run must preserve the 4/400 level on interval {interval}");
            }
            rate.on_settled(40, 0);
            assert_eq!(rate.update(3_200_000, 0, 320_000), 136_000, "skip the mixed 40/40 interval and hold the dip rate");
            rate.on_settled(low_losses, 40 - low_losses);
            let bps = rate.update(3_500_000, 0, 320_000);
            if low_losses == 5 {
                assert_eq!((rate.events.random, rate.events.clean), (1, 0), "5/40 after the cut should give one random verdict");
                assert_eq!(rate.random_loss(), 20.0 / 160.0, "random verdict must replace 4/400 with pooled high and low 20/160");
                assert_eq!(bps, 320_000, "random verdict must restore the pre-dip rate");
                assert!(rate.startup, "the random verdict at {bps} bit/s must preserve startup");
            } else {
                assert_eq!((rate.events.random, rate.events.clean), (0, 1), "0/40 after the cut should give one clean verdict");
                let decay = (-0.15_f64).exp();
                let expected = 4.0 * decay / (400.0 * decay + 40.0);
                assert!((rate.random_loss() - expected).abs() < 1e-12, "clean verdict must learn only 0/40, expected {expected}, got {}", rate.random_loss());
                assert_eq!(bps, 136_000, "confirmed clean verdict must keep the dip rate");
                assert!(!rate.startup, "confirmed clean verdict at {bps} bit/s must end startup");
            }
        }
    }

    #[test]
    fn a_cleared_loss_run_teaches_its_clean_intervals() {
        let intervals = [(10, 27), (14, 39), (13, 42), (14, 39), (18, 51), (8, 27),
            (11, 31), (16, 53), (12, 30), (10, 27), (28, 67), (12, 41), (19, 55),
            (12, 25), (8, 41), (15, 43), (6, 37)];
        for mixed in [false, true] {
            let mut rate = RateEstimator::new(300_000);
            rate.update(0, 0, 0);
            rate.on_settled(17, 65);
            rate.update(LOSS_SEED_US, 0, 0);
            rate.suspect = Some(LossSuspect { sent_bps: 300_000, needed: 100, cleared: 0, old_level: None });
            let mut now = LOSS_SEED_US;
            for (i, (lost, total)) in intervals.into_iter().enumerate() {
                now += 360_000;
                let dirty = mixed && (1..=2).contains(&i);
                rate.watch_loss(now, LossSample { lost, delivered: total - lost }, dirty, 300_000, None);
                assert_eq!(rate.events.alarms, 0, "decision {} of the 226/675 run raised an alarm, mixed={mixed}", i + 1);
                assert_eq!(rate.watch.sum == 0.0, i + 1 == intervals.len(),
                    "the 226/675 run should clear only on its last decision, got sum {} on decision {}, mixed={mixed}", rate.watch.sum, i + 1);
            }
            assert_eq!(rate.events.suspects_cleared, u32::from(!mixed),
                "only the fully clean run should clear the suspect at its qualifying sent rate, mixed={mixed}");
            let decay = (-((now - LOSS_SEED_US) as f64) / LOSS_DECAY_US).exp();
            let (lost, total) = if mixed { (199.0, 594.0) } else { (226.0, 675.0) };
            let expected = (17.0 * decay + lost) / (82.0 * decay + total);
            let level = rate.random_loss();
            assert!((level - expected).abs() < 1e-12 && (0.31..=0.34).contains(&level),
                "a cleared run should learn its {lost}/{total} clean packets, expected {expected} in 31–34%, got {level}");
        }
    }

    #[test]
    fn a_delivery_plateau_confirms_the_suspect_before_its_drops_are_learned() {
        let intervals = [(22, 68), (28, 78), (30, 79), (32, 82), (35, 85), (38, 87),
            (40, 90), (43, 93), (46, 96), (48, 98), (52, 102), (55, 105)];
        let saved = (36.3139, 234.3787, 5_370_000);
        for plateau in [false, true] {
            let mut rate = RateEstimator::new(1_488_676);
            rate.update(6_520_000, 0, 0);
            if plateau {
                // The preceding decision delivered 44 packets in 350 ms, or 125.714 packets/s.
                rate.on_settled(19, 44);
            }
            rate.update(6_870_000, 0, 0);
            rate.update(7_570_000, 0, 0);
            rate.loss_seed = None;
            (rate.level_lost, rate.level_total, rate.level_at_us) = (90.0, 301.0, 7_570_000);
            rate.suspect = Some(LossSuspect {
                sent_bps: 1_440_000, needed: 1_036, cleared: 0, old_level: Some(saved),
            });

            for (i, (lost, total)) in intervals.into_iter().enumerate() {
                let decision = i + 1;
                let now = 7_570_000 + decision as u64 * 400_000;
                let delivered = total - lost;
                let sent_bps = 8_000 * total * 1_000_000 / 400_000;
                if plateau {
                    rate.on_settled(lost, delivered);
                    rate.update(now, 0, sent_bps);
                } else {
                    // Exercise the watch alone so none of these intervals establishes a plateau.
                    rate.watch_loss(now, LossSample { lost, delivered }, false, sent_bps, None);
                }
                let taught = rate.level_at_us == now;
                let level = rate.random_loss();
                eprintln!("plateau={plateau} decision {decision}: {lost}/{total} lost, sum {:.3}, taught={taught}, level {:.4}%",
                    rate.watch.sum, 100.0 * level);
                if !plateau || decision <= 4 {
                    assert!(taught && rate.watch.sum == 0.0 && rate.events.alarms == 0,
                        "decision {decision} ({lost}/{total}, plateau={plateau}) must clear and teach, got level {level} and sum {}", rate.watch.sum);
                }
                if decision == 4 {
                    assert!((0.334..=0.335).contains(&level), "the fourth clear must teach 33.4–33.5% loss, got {level} (plateau={plateau})");
                }
                if plateau && decision > 6 {
                    assert!(!taught, "no clear after the sixth decision on the plateau: decision {decision} taught {lost}/{total}, level {:.4}%", 100.0 * level);
                }
                if let Some(dip) = &rate.dip {
                    assert!(dip.confirmed && rate.events.reverted == 1 && (rate.level_lost, rate.level_total, rate.level_at_us) == saved,
                        "alarm on decision {decision} must confirm and restore {saved:?}, got confirmed={}, reverted={}, level {}/{} at {}",
                        dip.confirmed, rate.events.reverted, rate.level_lost, rate.level_total, rate.level_at_us);
                    break;
                }
            }
            if plateau {
                assert_eq!(rate.events.alarms, 1, "the delivery plateau must alarm by decision twelve, got level {}", rate.random_loss());
            }
        }
    }

    #[test]
    fn clean_dips_retest_the_suspected_sent_rate_and_clear_on_qualifying_packets() {
        let mut rate = RateEstimator::new(320_000);
        rate.update(0, 0, 0);
        // An established level uses clamped level + se. The loss_alarm_accumulates test covers young levels.
        rate.on_settled(4, 396);
        let mut now = 2_000_000;
        rate.update(now, 0, 0);
        assert_eq!(rate.watch_reference(), rate.upper_loss_level(rate.random_loss()).clamp(0.02, 0.95),
            "the retest must start with the established 4/400 reference");
        rate.on_arrival(now, now, 9_900);
        rate.set_window_sent(9_900, 0);
        let mut report = |rate: &mut RateEstimator, dt, lost, delivered, sent| {
            now += dt;
            rate.on_settled(lost, delivered);
            rate.update(now, 0, sent)
        };
        let suspect = |rate: &RateEstimator| rate.suspect.as_ref().map(|s| (s.sent_bps, s.needed, s.cleared));

        let cut = report(&mut rate, LOSS_INTERVAL_US, 10, 0, 200_000);
        assert_eq!(cut, 136_000, "a first 10/10 alarm must probe at 136000 bit/s");
        report(&mut rate, LOSS_INTERVAL_US, 0, 40, 200_000);
        let restored = report(&mut rate, LOSS_INTERVAL_US, 0, 40, 200_000);
        assert_eq!((restored, rate.startup), (320_000, true), "a first clean verdict must restore the rate and startup");
        assert_eq!(suspect(&rate), Some((200_000, 100, 0)), "the 10-packet alarm needs the 100-packet minimum at its sent rate");
        assert_eq!(report(&mut rate, 1_000_000, 0, 0, 320_000), 345_600, "startup with a suspect must grow 8% in one second");

        report(&mut rate, LOSS_INTERVAL_US, 0, 100, 179_999);
        assert_eq!(suspect(&rate), Some((200_000, 100, 0)), "100 packets below 90% of 200000 must not clear the suspect");
        report(&mut rate, LOSS_INTERVAL_US, 0, 99, 180_000);
        assert_eq!(suspect(&rate), Some((200_000, 100, 99)), "99 qualifying packets must leave one more to clear");
        report(&mut rate, LOSS_INTERVAL_US, 0, 1, 180_000);
        assert_eq!((suspect(&rate), rate.events.suspects_cleared), (None, 1), "the hundredth packet at exactly 90% must clear the suspect");

        report(&mut rate, LOSS_INTERVAL_US, 15, 105, 200_000);
        report(&mut rate, LOSS_INTERVAL_US, 0, 40, 200_000);
        let restored = report(&mut rate, LOSS_INTERVAL_US, 0, 40, 200_000);
        assert_eq!(restored, 345_600, "after clearance a new clean dip must restore the last cleared 345600 bit/s");
        assert_eq!(suspect(&rate), Some((200_000, 480, 0)), "the 120-packet alarm needs four times its high sample");
        let cut = report(&mut rate, LOSS_INTERVAL_US, 15, 105, 150_000);
        assert!(cut < restored, "a second alarm at exactly 75% must dip again, got {cut} from {restored} bit/s");
        assert_eq!(rate.dip.as_ref().map(|d| d.confirmed), Some(true), "the 150000 bit/s alarm must confirm the 200000 bit/s suspect");
        assert_eq!(suspect(&rate), None, "the confirming alarm at {cut} bit/s must remove the suspect");
        report(&mut rate, LOSS_INTERVAL_US, 0, 40, 150_000);
        let settled = report(&mut rate, LOSS_INTERVAL_US, 0, 40, 150_000);
        assert_eq!((settled, rate.startup), (cut, false), "a confirmed clean dip must keep {cut} bit/s and end startup");

        for confirm_retest in [false, true] {
            // During doubling the run's packets settled at very different rates.
            let mut rate = RateEstimator::new(100_000);
            report(&mut rate, 0, 0, 0, 0);
            rate.on_arrival(0, 0, 10_000);
            rate.set_window_sent(10_000, 0);
            assert_eq!(report(&mut rate, 2_000_000, 4, 396, 400_000), 400_000, "a completed 4/400 seed must grow to 400000 bit/s");
            assert_eq!(report(&mut rate, 1_000_000, 0, 100, 800_000), 800_000, "the cleared 0/100 interval must double the 400000 bit/s estimate");
            for expected in [1_600_000, 3_200_000] {
                assert_eq!(report(&mut rate, 1_000_000, 4, 36, expected), expected, "startup must still double to {expected} bit/s during the open 4/40 loss run");
            }
            report(&mut rate, LOSS_INTERVAL_US, 4, 36, 1_000_000);
            assert_eq!(rate.dip.as_ref().map(|d| (d.clear_bps, d.pre_estimate, d.confirmed)), Some((400_000.0, 3_200_000.0, false)),
                "the third 4/40 interval must alarm at 3200000 bit/s with the 400000 bit/s cleared decision");
            report(&mut rate, LOSS_INTERVAL_US, 0, 40, 1_000_000);
            assert_eq!(report(&mut rate, LOSS_INTERVAL_US, 0, 40, 1_000_000), 400_000, "the unconfirmed clean dip must restore the cleared 400000 bit/s");
            assert_eq!(suspect(&rate), Some((400_000, 480, 0)), "a 120-packet alarm sent at 1000000 bit/s must retest at the restored 400000 bit/s");

            assert_eq!(report(&mut rate, 1_000_000, 0, 0, 400_000), 432_000, "the suspect retest must grow to 432000 bit/s");
            report(&mut rate, LOSS_INTERVAL_US, 15, 105, 300_000);
            assert_eq!(rate.dip.as_ref().map(|d| d.confirmed), Some(true), "300000 bit/s must confirm the retest at 75% of its reachable rate");
            report(&mut rate, LOSS_INTERVAL_US, 0, 40, 300_000);
            let saved = (rate.level_lost, rate.level_total, rate.level_at_us);
            assert_eq!(report(&mut rate, LOSS_INTERVAL_US, 5, 35, 300_000), 432_000, "a random verdict must return the full 432000 bit/s pre-alarm estimate");
            assert_eq!((rate.events.random, rate.startup), (1, false), "a confirmed random verdict must end doubling at the restored 432000 bit/s");
            assert_eq!(report(&mut rate, 1_000_000, 0, 0, 500_000), 466_560, "one second after the confirmed random verdict must grow 432000 bit/s by 8%");

            assert_eq!(suspect(&rate), Some((300_000, 480, 0)), "the random verdict at 432000 bit/s must retest the lower 300000 bit/s sent rate for 480 packets");
            assert_eq!(rate.suspect.as_ref().and_then(|s| s.old_level), Some(saved), "a random verdict must save its previous loss counts and sample time {saved:?}");
            assert_eq!(rate.random_loss(), 20.0 / 160.0, "the random verdict must pool the 15/120 high and 5/40 low samples");
            if confirm_retest {
                report(&mut rate, LOSS_INTERVAL_US, 40, 0, 225_000);
                assert_eq!((rate.level_lost, rate.level_total, rate.level_at_us), saved, "the alarm at exactly 75% of 300000 bit/s must restore all three saved level fields");
                let expected_cap = 160_000.0 / (1.0 - saved.0 / saved.1);
                assert_eq!(rate.dip.as_ref().map(|d| (d.confirmed, d.reference, d.cap)), Some((true, 0.02, expected_cap)),
                    "the retest alarm must confirm with the old 2% reference and 160000 bit/s delivered divided by the old surviving fraction");
                assert_eq!(rate.events.reverted, 1, "the alarm at 225000 bit/s must count one reverted random verdict");
            } else {
                report(&mut rate, LOSS_INTERVAL_US, 60, 420, 270_000);
                assert_eq!((suspect(&rate), rate.events.suspects_cleared, rate.events.reverted), (None, 1, 0),
                    "480 qualifying packets at 90% of 300000 bit/s must clear the random verdict's suspect");
                assert_eq!(rate.random_loss(), 20.0 / 160.0, "a cleared 60/480 run must preserve the pooled level of 20/160");
            }
        }
    }

    #[test]
    fn confirmed_capacity_slows_growth_confirms_a_nearby_alarm_and_clears_on_random_loss() {
        let mut rate = RateEstimator::new(320_000);
        rate.update(0, 0, 0);
        // An established level uses clamped level + se. The loss_alarm_accumulates test covers young levels.
        rate.on_settled(0, 400);
        rate.update(2_000_000, 0, 0);
        assert_eq!(rate.watch_reference(), rate.upper_loss_level(rate.random_loss()).clamp(0.02, 0.95),
            "the capacity test must start with the established 0/400 reference");
        rate.on_arrival(2_000_000, 2_000_000, 15_000);
        rate.set_window_sent(15_000, 0);
        rate.interval_dirty = true;
        rate.on_settled(10, 30);
        assert_eq!(rate.update(2_300_000, 0, 0), 204_000, "the tainted alarm must dip to 85% of 240000 bit/s");
        rate.update(2_600_000, 0, 0);
        // The delivery window changes before the verdict; the dip remembers the alarm's cap.
        rate.on_arrival(2_800_000, 2_800_000, 12_000);
        rate.set_window_sent(12_000, 0);
        rate.on_settled(0, 40);
        assert_eq!(rate.update(2_900_000, 0, 0), 204_000, "the confirmed clean verdict must keep the cut rate");
        assert_eq!(rate.loss_cap, Some(240_000.0), "the saved cap must be the alarm's 240000 bit/s");

        assert_eq!(rate.update(5_900_000, 0, 160_000), 240_000, "the sent ceiling should bring the estimate exactly to the remembered cap");
        assert_eq!(rate.update(6_900_000, 0, 250_000), 249_600, "one second at the remembered cap must grow by 4%");
        assert!(rate.suspect.is_none() && !rate.interval_dirty, "the next alarm must rely on the cap alone at {} bit/s", rate.estimate_bps());
        rate.on_settled(10, 30);
        assert_eq!(rate.update(7_200_000, 0, 0), 163_200, "the new 192000 bit/s cap must give a 163200 bit/s dip");
        assert_eq!(rate.dip.as_ref().map(|d| d.confirmed), Some(true), "192000 is exactly 80% of the saved 240000 bit/s and must confirm");
        rate.update(7_500_000, 0, 0);
        rate.on_settled(10, 30);
        assert_eq!(rate.update(7_800_000, 0, 0), 249_600, "10/40 loss at both rates must restore the pre-dip estimate");
        assert_eq!(rate.loss_cap, None, "a random verdict on the confirmed dip must clear the 240000 bit/s cap");
    }

    #[test]
    fn path_change_restarts_loss_seeding_at_the_current_estimate() {
        // An open watch and a pending dip occur at different points in the retest.
        for pending_dip in [false, true] {
            let mut rate = RateEstimator::new(320_000);
            rate.update(0, 0, 0);
            // An established level uses clamped level + se. The loss_alarm_accumulates test covers young levels.
            rate.on_settled(4, 396);
            rate.update(2_000_000, 0, 0);
            assert_eq!(rate.watch_reference(), rate.upper_loss_level(rate.random_loss()).clamp(0.02, 0.95),
                "the old path must start with the established 4/400 reference");
            rate.interval_dirty = true;
            for (at, bytes) in [(2_000_000, 9_900), (2_900_000, 4_500)] {
                rate.on_arrival(at, at, bytes);
                rate.set_window_sent(bytes as u64, 0);
                rate.on_settled(10, 0);
                rate.update(at + 300_000, 0, 90_000);
                rate.update(at + 600_000, 0, 90_000);
                rate.on_settled(0, 40);
                rate.update(at + 900_000, 0, 90_000);
            }
            rate.on_settled(if pending_dip { 10 } else { 1 }, 0);
            rate.update(4_100_000, 0, 0);
            assert_eq!((rate.loss_cap, rate.suspect.is_some(), rate.dip.is_some(), rate.watch.sum > 0.0),
                (Some(160_000.0), true, pending_dip, !pending_dip), "the old path must exercise its cap, suspect and pending evidence");
            rate.on_settled(3, 7);
            rate.interval_dirty = true;
            let before = rate.estimate;
            rate.reset_delay_base();
            assert_eq!(rate.video_loss_level(), None, "the reset must leave video waiting for the new path's seed");
            assert_eq!(rate.estimate, before, "reset must preserve the current estimate, including during a dip");
            assert_eq!(rate.clear_bps, before, "the new path's cleared rate must start at its reset estimate of {before} bit/s");
            assert_eq!((rate.random_loss(), rate.level_lost, rate.level_total, rate.level_at_us), (0.0, 0.0, 0.0, 0), "old level counts must be forgotten");
            assert_eq!((rate.interval.packets(), rate.interval_dirty, rate.last_loss_decision_us), (0, false, None), "old settled verdicts and their window must be forgotten");
            assert_eq!((rate.watch.sum, rate.watch.sample.packets(), rate.watch.tainted), (0.0, 0, false), "reset must discard the open watch run");
            assert_eq!((rate.dip.is_some(), rate.suspect.is_some(), rate.loss_cap), (false, false, None), "reset must forget the old dip, suspect and cap");

            let first = 20_000_000;
            rate.update(first, 0, 1_000_000);
            assert_eq!(rate.estimate, before, "the first new-path report must not grow across the idle gap");
            assert_eq!(rate.loss_seed.as_ref().map(|s| (s.since_us, s.start_bps, s.hold)), Some((first, before, false)),
                "the new seed must use the first report's clock and the exact reset estimate {before}");
            rate.on_settled(5, 45);
            rate.update(first + 1_000_000, 0, 1_000_000);
            assert_eq!(rate.estimate, before, "a lossy 50-packet seed must still hold one second after restarting");
            rate.on_settled(5, 45);
            rate.update(first + 2_000_000, 0, 1_000_000);
            assert_eq!((rate.random_loss(), rate.loss_seed.is_some()), (0.10, false), "two new-path seconds must complete the pooled 10/100 seed");
        }

        let mut results = Vec::new();
        for seed in SEEDS {
            let mut call = Call::new(PathConfig { loss_ppm: 10_000, ..Default::default() }, seed);
            call.app_bps = 4_000_000;
            call.change_path_at(6_000_000, |path| path.loss_ppm = 100_000);
            let before = call.rate.estimate_bps();
            call.rate.reset_delay_base();
            assert_eq!((call.rate.estimate_bps(), call.rate.random_loss()), (before, 0.0), "seed {seed} must start the new path at {before} bit/s with an empty level");
            let (_, level) = call.run_to(15, |_| {});
            call.print_window("path_reset", seed);
            results.push((seed, level));
        }
        for (seed, level) in results {
            assert!((0.07..=0.13).contains(&level), "1% to 10% at reset seed {seed}: 15 s level {level} outside 7–13%");
        }
    }

    const TICK_US: u64 = 5_000;
    const REPORT_US: u64 = 50_000;
    const SEEDS: [u64; 8] = [1, 3, 5, 7, 9, 11, 13, 15];
    const PACKET_BYTES: usize = 1_000;
    const PACKET_BITS: u64 = PACKET_BYTES as u64 * 8;

    struct Report {
        due_us: u64,
        arrivals: Vec<(u64, u64)>,
        lost: u64,
        delivered: u64,
    }

    #[derive(Clone, Copy)]
    struct RateWindow {
        min: u64,
        peak: u64,
        sum: u64,
        ticks: u64,
    }

    impl RateWindow {
        fn new(bps: u64) -> Self {
            Self { min: bps, peak: bps, sum: 0, ticks: 0 }
        }

        fn sample(&mut self, bps: u64) {
            self.min = self.min.min(bps);
            self.peak = self.peak.max(bps);
            self.sum += bps;
            self.ticks += 1;
        }

        fn mean(self) -> u64 {
            self.sum / self.ticks
        }
    }

    #[derive(Default)]
    struct PolicerTrace {
        closed_seed: Option<(u64, u64)>,
        before_alarm_peak: u64,
        retest_peak: Option<u64>,
        random_at_us: Option<u64>,
        random_restored: u64,
        unreverted_restore: Option<u64>,
        // Time and estimate immediately before the first reverting alarm after the early random verdict.
        first_revert: Option<(u64, u64)>,
        late_peak: u64,
        peak_bps: u64,
        peak_at_us: u64,
        peak_queue_us: u64,
        peak_interval: Option<(u64, u64, LossSample)>,
        previous_decision: PathStats,
        queue_drops_at_cut: u64,
        decisions: Vec<String>,
    }

    impl PolicerTrace {
        fn sample(&mut self, now: u64, rate: &RateEstimator) {
            let bps = rate.estimate_bps();
            if rate.events.alarms == 0 {
                self.before_alarm_peak = self.before_alarm_peak.max(bps);
            } else if now <= 8_000_000 {
                self.retest_peak = Some(self.retest_peak.unwrap_or(0).max(bps));
            }
            if now >= 8_000_000 {
                self.late_peak = self.late_peak.max(bps);
            }
        }

        fn update(&mut self, rate: &mut RateEstimator, now: u64, rtt: u64, sent: u64, path: PathStats) {
            let from = rate.last_loss_decision_us;
            let sample = rate.interval;
            let before = rate.estimate_bps();
            let seed = rate.loss_seed.as_ref().map(|s| (s.since_us, 1.5 * s.start_bps <= rate.estimate));
            let dip = rate.dip.as_ref().map(|d| (d.confirmed, d.skip));
            let events = rate.events;
            let after = rate.update(now, rtt, sent);
            if seed.is_some() && rate.loss_seed.is_none() {
                self.closed_seed = Some((rate.level_lost as u64, rate.level_total as u64));
            }
            if rate.events.random > events.random {
                self.unreverted_restore = Some(after);
                if now <= 8_000_000 && self.random_at_us.is_none() {
                    self.random_at_us = Some(now);
                    self.random_restored = after;
                }
            }
            if rate.events.reverted > events.reverted {
                self.unreverted_restore = None;
                if self.random_at_us.is_some() {
                    self.first_revert.get_or_insert((now, before));
                }
            }
            if now <= 5_000_000 && after > self.peak_bps {
                self.peak_bps = after;
                self.peak_at_us = now;
                self.peak_queue_us = rate.queue_delay_us();
                self.peak_interval = None;
            }
            if rate.last_loss_decision_us != Some(now) {
                return;
            }
            let previous_path = std::mem::replace(&mut self.previous_decision, path);
            let Some(from) = from else { return };
            // Decisions include the report at their right endpoint. The last
            // interval containing a peak before 5 s can settle after 5 s.
            if from < self.peak_at_us && self.peak_at_us <= now {
                self.peak_interval = Some((from, now, sample));
            }
            if now > 5_000_000 && dip.is_none() && rate.dip.is_none() {
                return;
            }
            let event = if let Some((since, reached_rate)) = seed {
                if rate.loss_seed.is_some() {
                    "seed".to_owned()
                } else {
                    let timed = now - since >= LOSS_SEED_US && rate.level_total >= LOSS_SEED_PACKETS;
                    format!("seed ended: time+packets={timed} ({} µs, {} packets), 1.5x start={reached_rate}", now - since, rate.level_total)
                }
            } else if let Some((confirmed, skip)) = dip {
                if rate.events.random > events.random {
                    format!("random; restored {after} bit/s, pooled {:.0}/{:.0} lost", rate.level_lost, rate.level_total)
                } else if rate.events.clean > events.clean {
                    if confirmed { "confirmed clean".to_owned() } else { format!("unconfirmed clean; restored {after} bit/s") }
                } else if rate.events.dirty > events.dirty {
                    "dirty; dip dropped".to_owned()
                } else if skip {
                    "dip: skip".to_owned()
                } else {
                    "dip: collecting".to_owned()
                }
            } else if let Some(d) = &rate.dip {
                self.queue_drops_at_cut = path.queue_drops;
                format!("alarm cap={:.0} bit/s clear={:.0} bit/s confirmed={} reverted={}", d.cap, d.clear_bps, d.confirmed, rate.events.reverted != events.reverted)
            } else {
                format!("watch sum={:.2}", rate.watch.sum)
            };
            let mut line = format!("{now} µs {event}, settled {} lost/{} delivered, level {:.3}%, estimate {before}->{after} bit/s, sent {sent} bit/s, queue {} µs, path sent {} random {} queue drops {}",
                sample.lost, sample.delivered, 100.0 * rate.random_loss(), rate.queue_delay_us(),
                path.sent - previous_path.sent, path.lost - previous_path.lost, path.queue_drops - previous_path.queue_drops);
            if dip.is_some() && rate.dip.is_none() {
                use std::fmt::Write;
                write!(line, ", queue drops since cut {}", path.queue_drops - self.queue_drops_at_cut).unwrap();
            }
            self.decisions.push(line);
        }
    }

    struct Call {
        now_us: u64,
        rate: RateEstimator,
        window: RateWindow,
        path: Path,
        app_bps: u64,
        // With fill on, the app's pending bits get first use of each wire slot.
        app_credit_with_fill: Option<u64>,
        fill_packets: u64,
        // Each run uses one datagram size for both pacing and delivery accounting.
        packet_bits: u64,
        credit: u64,
        drop_hop: Option<usize>,
        policer_trace: Option<PolicerTrace>,
        // Indexed by hop, carrying send time and the receiver's first observation.
        packets: Vec<(u64, Option<u64>)>,
        highest_end: usize,
        last_report_end: usize,
        settled_end: usize,
        incoming: Vec<Vec<u8>>,
        reports: VecDeque<Report>,
    }

    impl Call {
        fn new(config: PathConfig, seed: u64) -> Self {
            Self::with_start_bps(config, seed, 300_000)
        }

        fn with_start_bps(config: PathConfig, seed: u64, start_bps: u64) -> Self {
            let rate = RateEstimator::new(start_bps);
            Self {
                now_us: 0,
                window: RateWindow::new(rate.estimate_bps()),
                rate,
                path: Path::new(config, seed),
                app_bps: u64::MAX,
                app_credit_with_fill: None,
                fill_packets: 0,
                packet_bits: PACKET_BITS,
                credit: 0,
                drop_hop: None,
                policer_trace: None,
                packets: Vec::new(),
                highest_end: 0,
                last_report_end: 0,
                settled_end: 0,
                incoming: Vec::new(),
                reports: VecDeque::new(),
            }
        }

        // Return the newly settled counts from reports reaching the sender on this tick.
        fn step(&mut self) -> LossSample {
            self.now_us += TICK_US;
            let packet_bytes = (self.packet_bits / 8) as usize;
            // Bit-microseconds of pacing credit carry across both ticks and rate changes.
            let estimate = self.rate.estimate_bps();
            let cost = self.packet_bits * 1_000_000;
            let app_bits_us = estimate.min(self.app_bps) * TICK_US;
            if let Some(app) = &mut self.app_credit_with_fill {
                *app += app_bits_us;
                self.credit = (self.credit + estimate * TICK_US).min(2 * crate::wire::MAX_DATAGRAM as u64 * 8_000_000);
            } else {
                self.credit += app_bits_us;
            }
            while self.credit >= cost {
                self.credit -= cost;
                if let Some(app) = &mut self.app_credit_with_fill {
                    if *app >= cost { *app -= cost; } else { self.fill_packets += 1; }
                }
                let mut datagram = vec![0; packet_bytes];
                datagram[..8].copy_from_slice(&(self.packets.len() as u64).to_be_bytes());
                self.path.send(self.now_us, datagram);
                self.packets.push((self.now_us, None));
            }
            self.path.poll(self.now_us, &mut self.incoming);
            for datagram in self.incoming.drain(..) {
                let hop = u64::from_be_bytes(datagram[..8].try_into().unwrap()) as usize;
                if self.drop_hop == Some(hop) {
                    continue;
                }
                self.packets[hop].1 = Some(self.now_us);
                self.highest_end = self.highest_end.max(hop + 1);
            }
            if self.now_us % REPORT_US == 0 {
                self.report();
            }
            let mut settled = LossSample::default();
            while self.reports.front().is_some_and(|r| r.due_us <= self.now_us) {
                let report = self.reports.pop_front().unwrap();
                let latency = self.path.config.latency_us;
                let mut rtt = None;
                for (send, arrival) in report.arrivals {
                    let sample = arrival - send + latency;
                    rtt = Some(rtt.map_or(sample, |r: u64| r.min(sample)));
                    self.rate.on_arrival(send, arrival, packet_bytes);
                }
                self.rate.on_settled(report.lost, report.delivered);
                settled.add(LossSample { lost: report.lost, delivered: report.delivered });
                let first = self.packets.partition_point(|&(sent, _)| self.now_us - sent >= 1_000_000);
                let sent_bps = (self.packets.len() - first) as u64 * self.packet_bits;
                let window_sent_bytes = self.rate.delivery_send_span().map_or(0, |(from, to)| {
                    let start = self.packets.partition_point(|&(sent, _)| sent < from);
                    let end = self.packets.partition_point(|&(sent, _)| sent <= to);
                    (end - start) as u64 * packet_bytes as u64
                });
                self.rate.set_window_sent(window_sent_bytes, 0);
                let rtt = rtt.unwrap_or(2 * latency);
                if let Some(trace) = &mut self.policer_trace {
                    trace.update(&mut self.rate, self.now_us, rtt, sent_bps, self.path.stats);
                } else {
                    self.rate.update(self.now_us, rtt, sent_bps);
                }
            }
            self.window.sample(self.rate.estimate_bps());
            if let Some(trace) = &mut self.policer_trace {
                trace.sample(self.now_us, &self.rate);
            }
            settled
        }

        fn begin_window(&mut self) {
            self.window = RateWindow::new(self.rate.estimate_bps());
        }

        fn print_window(&self, case: &str, seed: u64) {
            let config = self.path.config;
            eprintln!("{case} seed={seed} ppm={} queue_us={} end_us={} peak={} mean={} level={:.8} {:?}",
                config.loss_ppm, config.queue_us, self.now_us, self.window.peak, self.window.mean(), self.rate.random_loss(), self.rate.events);
        }

        fn run_to(&mut self, second: u64, mut sample: impl FnMut(&Self)) -> (u64, f64) {
            while self.now_us < second * 1_000_000 {
                self.step();
                sample(self);
            }
            (self.rate.estimate_bps(), self.rate.random_loss())
        }

        fn change_path_at(&mut self, at_us: u64, change: impl FnOnce(&mut PathConfig)) {
            while self.now_us + TICK_US < at_us {
                self.step();
            }
            change(&mut self.path.config);
            self.step();
        }

        fn report(&mut self) {
            // As in ARRIVALS, the range ends at the highest observed hop. It appears
            // in two reports, so a packet still in the router is not declared lost.
            let mut arrivals = Vec::new();
            for &(sent, arrived) in &self.packets[self.settled_end..self.highest_end] {
                if let Some(at) = arrived {
                    if at > self.now_us - REPORT_US {
                        arrivals.push((sent, at));
                    }
                }
            }
            let settled = &self.packets[self.settled_end..self.last_report_end];
            let lost = settled.iter().filter(|(_, at)| at.is_none()).count() as u64;
            self.reports.push_back(Report {
                due_us: self.now_us + self.path.config.latency_us,
                arrivals,
                lost,
                delivered: settled.len() as u64 - lost,
            });
            self.settled_end = self.last_report_end;
            self.last_report_end = self.highest_end;
        }
    }

    #[test]
    fn padding_an_app_limited_sender_tracks_a_filling_sender() {
        for loss_ppm in [0, 50_000] {
            for seed in SEEDS {
                let config = PathConfig { rate_bps: 1_000_000, loss_ppm, ..Default::default() };
                let measure = |fill| {
                    let mut call = Call::new(config, seed);
                    if fill {
                        call.app_bps = 100_000;
                        call.app_credit_with_fill = Some(0);
                    }
                    let mut crossing = None;
                    call.run_to(10, |c| {
                        if c.rate.estimate_bps() >= config.rate_bps {
                            crossing.get_or_insert(c.now_us);
                        }
                    });
                    assert!(crossing.is_some(), "seed {seed}, loss {loss_ppm}: never reached the bottleneck");
                    assert_eq!(call.fill_packets > 0, fill);
                    (crossing, call.rate.estimate_bps(), call.rate.loss_events())
                };
                assert_eq!(measure(true), measure(false), "fill changed the ramp or its decisions at {loss_ppm} ppm, seed {seed}");
            }
        }
    }

    #[test]
    fn voice_and_sparse_share_bursts_do_not_test_capacity_on_clean_jitter() {
        let config = PathConfig { latency_us: 3_000, jitter_us: 20_000, ..Default::default() };
        for seed in SEEDS {
            let mut call = Call::with_start_bps(config, seed, 3_000_000);
            call.packet_bits = 250 * 8;
            let (mut worst, mut worst_full) = (0.0_f64, 0.0_f64);
            while call.now_us < 60_000_000 {
                // One voice datagram per 20 ms, plus 4 KB of share at the end of every two seconds.
                call.app_bps = if call.now_us % 2_000_000 >= 1_960_000 { 900_000 } else { 100_000 };
                let before = call.rate.estimate;
                let cuts = call.rate.events.untested_cuts;
                call.step();
                if call.rate.last_update_us != Some(call.now_us) {
                    continue;
                }
                let (arrival, send) = call.rate.delivery_spans_us();
                if arrival > 0 {
                    let ratio = arrival as f64 / send as f64;
                    worst = worst.max(ratio);
                    if call.now_us >= DELIVERY_WINDOW_US + REPORT_US + config.latency_us {
                        worst_full = worst_full.max(ratio);
                    }
                }
                let events = call.rate.events;
                assert_eq!(events.tested_cuts, 0,
                    "clean jitter seed {seed} at {} µs tested a cut: arrival/send {arrival}/{send} µs, {events:?}", call.now_us);
                if events.untested_cuts != cuts {
                    assert!(call.rate.estimate >= 0.85 * before,
                        "clean jitter seed {seed} cut {before} to {} bit/s at {} µs", call.rate.estimate, call.now_us);
                }
            }
            assert_eq!(call.path.stats.sent, 60 * 50 + 30 * 16, "seed {seed} should send every voice packet and share burst");
            assert!(worst_full > 0.0, "seed {seed} should measure full delivery windows");
            eprintln!("clean jitter seed {seed}: worst arrival/send {worst:.6}, full windows {worst_full:.6}, {:?}", call.rate.events);
        }
    }

    #[test]
    fn dispersion_tracks_an_app_limited_capacity_drop_and_a_burst_after_idle() {
        let mut call = Call::with_start_bps(PathConfig { rate_bps: 10_000_000, ..Default::default() }, 7, 8_000_000);
        call.app_bps = 2_000_000;
        call.run_to(2, |_| {});
        assert_eq!(call.rate.estimate_bps(), 8_000_000, "the app cap should leave the starting estimate untested");
        let drop_us = call.now_us;
        call.path.config.rate_bps = 1_000_000;
        // The ramp-and-drop test allows one second. Allow one more 200 ms backoff interval.
        while call.rate.estimate_bps() > call.path.config.rate_bps && call.now_us < drop_us + 1_200_000 {
            call.step();
        }
        let elapsed = call.now_us - drop_us;
        let bps = call.rate.estimate_bps();
        let events = call.rate.events;
        eprintln!("app-limited capacity drop reached {bps} bit/s after {elapsed} µs, {events:?}");
        assert!(bps <= 1_000_000, "still at {bps} bit/s after {elapsed} µs, {events:?}");
        assert!(events.dispersed_cuts > 0, "the 2 Mbit/s sender must expose the drop through dispersion");

        let mut burst = Call::with_start_bps(PathConfig { latency_us: 3_000, rate_bps: 200_000, ..Default::default() }, 7, 250_000);
        // A 1,250-byte packet takes 50 ms on this path, exactly ten packets per delivery window.
        burst.packet_bits = 1_250 * 8;
        burst.app_bps = 0;
        burst.run_to(2, |_| {});
        assert_eq!(burst.path.stats.sent, 0, "the burst starts on an idle path");
        let start = burst.now_us;
        burst.app_bps = u64::MAX;
        let burst_bits = 150_000 * 8;
        let deadline = start + burst_bits * 1_000_000 / MIN_BPS + TICK_US;
        let mut first_cut = None;
        while burst.path.stats.sent * burst.packet_bits < burst_bits && burst.now_us < deadline {
            burst.step();
            if first_cut.is_none() && burst.rate.last_overuse.is_some() {
                first_cut = Some((burst.now_us - start, burst.rate.delivered_bps(), burst.rate.estimate_bps(), burst.rate.events));
            }
        }
        assert_eq!(burst.path.stats.sent * burst.packet_bits, burst_bits, "one 150 KB burst at the current estimate");
        let (at, delivered, cut, events) = first_cut.expect("the 150 KB burst must trigger a delay backoff");
        eprintln!("idle burst first cut after {at} µs: delivered {delivered} bit/s, estimate {cut} bit/s, {events:?}");
        assert_eq!(delivered, burst.path.config.rate_bps as f64, "the spread-out burst should measure the path's service rate");
        assert_eq!(cut, (0.85 * delivered) as u64, "the first burst backoff should cut to the measured rate");
        assert_eq!(events.dispersed_cuts, 1, "the idle sender's first cut should be tested by dispersion alone");
    }

    #[test]
    fn rate_ramps_to_the_bottleneck_and_tracks_a_capacity_drop() {
        let drop_us = 12_000_000;
        let mut call = Call::new(PathConfig { rate_bps: 2_000_000, queue_us: 300_000, ..Default::default() }, 7);
        let mut ramp_us = None;
        let mut cut_us = None;
        let mut sum_bps = 0;
        let mut queues = Vec::new();
        let mut after_one_bps = 0;
        let mut after_three_bps = 0;
        let mut after_three_queue = 0;
        let mut trace = Vec::new();
        while call.now_us < drop_us + 4_000_000 {
            if call.now_us == drop_us {
                call.path.config.rate_bps = 700_000;
            }
            call.step();
            let now = call.now_us;
            let bps = call.rate.estimate_bps();
            let queue = call.rate.queue_delay_us();
            if now <= drop_us && bps >= 1_600_000 {
                ramp_us.get_or_insert(now);
            }
            if (8_000_000..drop_us).contains(&now) && now % REPORT_US == 0 {
                sum_bps += bps;
                queues.push(queue);
            }
            if now > drop_us && bps <= 800_000 && cut_us.is_none() {
                cut_us = Some(now - drop_us);
                eprintln!("first drop crossing at {now} µs, {bps} bit/s, queue {queue} µs");
            }
            if now == drop_us + 1_000_000 {
                after_one_bps = bps;
            }
            if now == drop_us + 3_000_000 {
                after_three_bps = bps;
                after_three_queue = queue;
            }
            if now % 1_000_000 == 0 {
                trace.push((now / 1_000_000, bps, queue));
            }
        }
        queues.sort_unstable();
        let mean_bps = sum_bps / queues.len() as u64;
        let median_queue = (queues[queues.len() / 2 - 1] + queues[queues.len() / 2]) / 2;
        eprintln!("(s, bit/s, queue µs) {trace:?}");
        call.print_window("ramp_and_drop", 7);
        eprintln!("1.6 Mbit/s at {ramp_us:?} µs, mean {mean_bps} bit/s, median queue {median_queue} µs; drop crossed 800 kbit/s after {cut_us:?} µs");
        assert!(ramp_us.is_some_and(|at| at <= 6_000_000), "1.6 Mbit/s should be reached by 6 s, got {ramp_us:?} µs");
        assert!((1_400_000..=2_200_000).contains(&mean_bps), "8–12 s mean on the 2 Mbit/s path was {mean_bps} bit/s");
        assert!(median_queue < 60_000, "8–12 s median queue was {median_queue} µs");
        assert!(after_one_bps <= 800_000, "one second after the drop the estimate was {after_one_bps} bit/s");
        assert!(after_three_bps >= 500_000, "three seconds after the drop the estimate was starved at {after_three_bps} bit/s");
        assert!(after_three_queue < 100_000, "three seconds after the drop the queue was {after_three_queue} µs");
    }

    #[test]
    fn random_loss_without_a_queue_grows_and_is_learned() {
        for loss_ppm in [10_000, 50_000, 150_000, 250_000, 500_000] {
            for seed in SEEDS {
                let mut call = Call::new(PathConfig { loss_ppm, ..Default::default() }, seed);
                let start = call.rate.estimate_bps();
                let mut previous = start;
                let mut events = LossEvents::default();
                let mut pre_alarm = start;
                let mut peak_after_six = 0;
                let mut largest_drop = 0;
                let mut sample = |c: &Call| {
                    let bps = c.rate.estimate_bps();
                    let next = c.rate.loss_events();
                    if next.alarms > events.alarms {
                        pre_alarm = previous;
                    }
                    let verdict = if next.random > events.random {
                        assert_eq!(bps, pre_alarm, "{loss_ppm} ppm seed {seed}: a random verdict at {} µs must give back the whole pre-alarm estimate", c.now_us);
                        Some("random")
                    } else if next.clean > events.clean {
                        Some("clean")
                    } else if next.dirty > events.dirty {
                        Some("dirty")
                    } else {
                        None
                    };
                    if let Some(verdict) = verdict {
                        eprintln!("unqueued {loss_ppm} ppm seed {seed}: {verdict} verdict at {} µs, {bps} bit/s, pre-alarm {pre_alarm}", c.now_us);
                    }
                    events = next;
                    if c.now_us >= 6_000_000 {
                        peak_after_six = peak_after_six.max(bps);
                    }
                    if bps < previous {
                        eprintln!("unqueued {loss_ppm} ppm seed {seed} dip at {} µs: {previous} to {bps} bit/s", c.now_us);
                        largest_drop = largest_drop.max(previous - bps);
                    }
                    previous = bps;
                };
                let (six, level6) = call.run_to(6, &mut sample);
                let (ten, level10) = call.run_to(10, sample);
                eprintln!("unqueued {loss_ppm} ppm seed {seed}: 6 s {six} {level6:.6}, 10 s {ten} {level10:.6}");
                call.print_window("unqueued", seed);
                let (low, peak) = (call.window.min, call.window.peak);
                assert_eq!(events.reverted, 0, "{loss_ppm} ppm seed {seed}: random loss must never revert a learned level");
                assert!(call.rate.loss_cap.is_none(), "{loss_ppm} ppm seed {seed}: random loss left a remembered capacity of {:?} bit/s", call.rate.loss_cap);
                match loss_ppm {
                    10_000 => assert!(six > start, "{loss_ppm} ppm seed {seed} should grow from {start} by 6 s, got {six} bit/s"),
                    50_000 => assert!(peak > 3_000_000, "{loss_ppm} ppm seed {seed} should pass 3 Mbit/s within 10 s, peak {peak} bit/s"),
                    _ => assert!(low >= 9 * start / 10, "{loss_ppm} ppm seed {seed} fell below 90% of {start}, min {low} bit/s"),
                }
                // At 15% and up: the growth an alarm legitimately interrupts, or in its place the
                // peak after 6 s (an open dip at 10 s or a 6 s reading inside one decides nothing).
                if loss_ppm >= 150_000 && events.alarms > 0 {
                    assert!(peak_after_six > six, "{loss_ppm} ppm seed {seed}: after an alarm the 6–10 s peak {peak_after_six} must exceed the 6 s estimate {six} bit/s");
                } else if loss_ppm >= 150_000 {
                    assert!(six >= 1_500_000, "{loss_ppm} ppm seed {seed} should reach 1.5 Mbit/s by 6 s, got {six} bit/s");
                    assert!(ten > six, "{loss_ppm} ppm seed {seed} should grow between 6 s and 10 s, got {six} then {ten} bit/s");
                }
                if loss_ppm == 250_000 || loss_ppm == 500_000 {
                    let range = if loss_ppm == 250_000 { 0.19..=0.31 } else { 0.40..=0.60 };
                    assert!(range.contains(&level10), "{loss_ppm} ppm seed {seed} should learn {range:?} by 10 s, got {level10}");
                    if events.alarms == 0 {
                        assert_eq!(largest_drop, 0, "{loss_ppm} ppm seed {seed} should never cut without an alarm, largest cut {largest_drop} bit/s");
                    }
                }
            }
        }
    }

    #[test]
    fn short_loss_bursts_allow_growth_without_inflating_the_medium_loss_level() {
        let config = PathConfig { loss_ppm: 10_000, good_mean_us: 3_000_000, bad_mean_us: 100_000,
            burst_loss_ppm: 500_000, ..Default::default() };
        for seed in 1..=32 {
            let mut call = Call::new(config, seed);
            let start = call.rate.estimate_bps();
            let mut random = 0;
            let mut last_random_us = None;
            let (estimate, level) = call.run_to(10, |c| {
                if c.rate.events.random > random {
                    random = c.rate.events.random;
                    last_random_us = Some(c.now_us);
                }
            });
            eprintln!("bursty path seed {seed}: 10 s estimate {estimate} bit/s, level {level:.8}, last random {last_random_us:?} µs, {:?}", call.rate.loss_events());
            assert!(estimate > 2 * start, "bursty path seed {seed}: 10 s estimate {estimate} bit/s must exceed twice the {start} bit/s start");
            assert!(level < 0.10 || last_random_us.is_some_and(|at| at >= 7_000_000),
                "bursty path seed {seed}: 10 s learned loss {level:.8} must stay below 10% unless a random verdict fell in the last 3 s, last {last_random_us:?} µs");
        }
    }

    #[test]
    fn five_percent_loss_settles_at_the_bottleneck() {
        for seed in SEEDS {
            let mut call = Call::new(PathConfig { rate_bps: 2_000_000, queue_us: 300_000, loss_ppm: 50_000, ..Default::default() }, seed);
            let (six, level6) = call.run_to(6, |_| {});
            call.run_to(8, |_| {});
            call.begin_window();
            let mut sum = call.rate.estimate_bps();
            let mut queues = vec![call.rate.queue_delay_us()];
            let mut sample = |c: &Call| {
                if (8_000_000..12_000_000).contains(&c.now_us) && c.now_us % REPORT_US == 0 {
                    sum += c.rate.estimate_bps();
                    queues.push(c.rate.queue_delay_us());
                }
            };
            let (ten, level10) = call.run_to(10, &mut sample);
            call.run_to(12, sample);
            let mean = sum / queues.len() as u64;
            queues.sort_unstable();
            let mid = queues.len() / 2;
            let median = (queues[mid - 1] + queues[mid]) / 2;
            eprintln!("2 Mbit/s 5% loss seed {seed}: 6 s {six} {level6:.6}, 10 s {ten} {level10:.6}, mean {mean} bit/s, median queue {median} µs");
            call.print_window("bottleneck", seed);
            assert!((1_400_000..=2_200_000).contains(&mean), "5% loss seed {seed} should settle within 1.4–2.2 Mbit/s at 8–12 s, mean {mean} bit/s");
            assert!(median < 60_000, "5% loss seed {seed} should keep the 8–12 s median queue below 60 ms, got {median} µs");
        }
    }

    #[test]
    fn losing_the_fourth_hop_preserves_startup() {
        for seed in SEEDS {
            let mut clean = Call::new(PathConfig::default(), seed);
            let (reference, _) = clean.run_to(4, |_| {});
            let mut call = Call::new(PathConfig::default(), seed);
            call.drop_hop = Some(3);
            let (four, _) = call.run_to(4, |_| {});
            let losses = call.packets[..call.settled_end].iter().filter(|(_, at)| at.is_none()).count();
            let (six, level6) = call.run_to(6, |_| {});
            let (ten, level10) = call.run_to(10, |_| {});
            eprintln!("lost fourth hop seed {seed}: 4 s {four} clean {reference}, 6 s {six} {level6:.8}, 10 s {ten} {level10:.8}");
            call.print_window("fourth", seed);
            assert_eq!(losses, 1, "seed {seed} should have settled just the fourth hop as lost by 4 s, got {losses} losses");
            assert!(10 * four >= 7 * reference, "seed {seed} one early loss should retain 70% of the clean 4 s estimate, got {four} vs {reference} bit/s");
        }
    }

    // Sum binomial probabilities from zero losses to the first count covering 99.9% of draws.
    fn binomial_loss_cutoff(packets: u64, loss_ppm: u32) -> u64 {
        let p = f64::from(loss_ppm) / 1_000_000.0;
        let mut probability = (1.0 - p).powf(packets as f64);
        let mut cumulative = probability;
        for k in 0..packets {
            if cumulative >= 0.999 {
                return k;
            }
            probability *= (packets - k) as f64 / (k + 1) as f64 * p / (1.0 - p);
            cumulative += probability;
        }
        packets
    }

    #[test]
    fn a_policer_limits_rate_and_preserves_the_medium_loss_level() {
        let mut results = Vec::new();
        for loss_ppm in [10_000, 150_000] {
            let (start, end) = if loss_ppm == 10_000 { (5, 15) } else { (8, 20) };
            for queue_us in [2_000, 12_000] {
                let mut extreme_seeds = Vec::new();
                let seeds: Vec<_> = if loss_ppm == 10_000 { (1..=32).collect() } else {
                    SEEDS.into_iter().chain((queue_us == 12_000).then_some(12)).collect()
                };
                for seed in seeds {
                    let mut call = Call::new(PathConfig { rate_bps: 1_000_000, queue_us, loss_ppm, ..Default::default() }, seed);
                    call.policer_trace = Some(PolicerTrace { peak_bps: call.window.peak, ..Default::default() });
                    call.run_to(5, |_| {});
                    let early_peak = call.window.peak;
                    call.run_to(start, |_| {});
                    let mut extreme = false;
                    if loss_ppm == 10_000 {
                        let (lost, packets) = call.policer_trace.as_ref().unwrap().closed_seed
                            .unwrap_or_else(|| panic!("1% loss {queue_us} µs policer seed {seed}: loss seed still open at {start} s"));
                        let cutoff = binomial_loss_cutoff(packets, loss_ppm);
                        extreme = lost > cutoff;
                        if extreme {
                            extreme_seeds.push(seed);
                            eprintln!("1% loss {queue_us} µs policer seed {seed}: extreme start {lost}/{packets}, 99.9th percentile {cutoff}");
                        }
                    }
                    let peak_start = if extreme { 8 } else { start };
                    call.begin_window();
                    let mut max_level = 0.0_f64;
                    let mut peak = 0;
                    let mut restore_peak_ratio = 0.0_f64;
                    let seed_12_case = (loss_ppm, queue_us, seed) == (150_000, 12_000, 12);
                    let mut seed_12_checked = false;
                    let mut sample = |c: &Call| {
                        if seed_12_case && c.now_us == 13_000_000 {
                            seed_12_checked = true;
                            let level = c.rate.random_loss();
                            let reverted = c.rate.events.reverted;
                            eprintln!("15% / 12 ms policer seed 12 at 13 s: level {level:.8}, reverted {reverted}");
                            assert!(level <= 0.24, "15% / 12 ms policer seed 12 at 13 s: level {level:.8} exceeded 24%, reverted {reverted}");
                            assert_eq!(reverted, 1, "15% / 12 ms policer seed 12 at 13 s must revert once, level {level:.8}");
                        }
                        if c.now_us < peak_start * 1_000_000 {
                            return;
                        }
                        if c.now_us % 1_000_000 == 0 {
                            max_level = max_level.max(c.rate.random_loss());
                        }
                        let bps = c.rate.estimate_bps();
                        // A random retest may grow from its restore until the reverting alarm cuts it.
                        if let Some(restored) = c.policer_trace.as_ref().unwrap().unreverted_restore.filter(|_| !extreme && c.now_us >= 8_000_000) {
                            restore_peak_ratio = restore_peak_ratio.max(bps as f64 / restored as f64);
                        } else {
                            peak = peak.max(bps);
                        }
                    };
                    sample(&call);
                    let (_, level) = call.run_to(end, sample);
                    assert!(!seed_12_case || seed_12_checked, "15% / 12 ms policer seed 12: the 13 s check never ran");
                    call.print_window("policer", seed);
                    eprintln!("policer {loss_ppm} ppm {queue_us} µs seed {seed}: first 5 s peak {early_peak}, max whole-second level {max_level:.8} from {peak_start} s, cell-bound peak {peak}, random retest ratio {restore_peak_ratio:.6}");
                    let window = call.window;
                    call.run_to(20, |_| {});
                    let trace = call.policer_trace.unwrap();
                    eprintln!("policer {loss_ppm} ppm {queue_us} µs seed {seed}: pre-alarm {}, first alarm to 8 s {:?}, 8–20 s {}, 20 s level {:.8} suspect={} {:?}",
                        trace.before_alarm_peak, trace.retest_peak, trace.late_peak, call.rate.random_loss(), call.rate.suspect.is_some(), call.rate.events);
                    if queue_us == 12_000 || loss_ppm == 150_000 {
                        if let Some((from, to, sample)) = trace.peak_interval {
                            eprintln!("policer {loss_ppm} ppm {queue_us} µs seed {seed}: peak {early_peak} bit/s at {} µs, loss {}/{} in ({from}, {to}] µs, peak queue {} µs",
                                trace.peak_at_us, sample.lost, sample.packets(), trace.peak_queue_us);
                        }
                    }
                    eprintln!("policer {loss_ppm} ppm {queue_us} µs seed {seed} decisions through 5 s and later dips:\n  {}", trace.decisions.join("\n  "));
                    if let Some(at) = trace.random_at_us {
                        let elapsed = trace.first_revert.map(|(revert, _)| revert - at);
                        eprintln!("policer {loss_ppm} ppm {queue_us} µs seed {seed}: random at {at} µs restored {} bit/s, reverted rose={}, time to reverting alarm {elapsed:?} µs",
                            trace.random_restored, elapsed.is_some());
                        if let Some((revert, before)) = trace.first_revert {
                            eprintln!("policer {loss_ppm} ppm {queue_us} µs seed {seed}: reverting alarm at {revert} µs, pre-alarm {before}, random restore {}, ratio {:.6}",
                                trace.random_restored, before as f64 / trace.random_restored as f64);
                        }
                    }
                    results.push((loss_ppm, queue_us, seed, extreme, peak, restore_peak_ratio, window.mean(), level, max_level, trace));
                }
                if loss_ppm == 10_000 {
                    eprintln!("1% loss {queue_us} µs policer: extreme starts {extreme_seeds:?} over 32 seeds");
                    assert!(extreme_seeds.len() <= 1, "1% loss {queue_us} µs policer: at most one of 32 starts should exceed its 99.9th percentile, got {extreme_seeds:?}");
                }
            }
        }
        for (loss_ppm, queue_us, seed, extreme, peak, restore_peak_ratio, mean, level, max_level, trace) in results {
            let before_alarm = trace.before_alarm_peak;
            let retest_limit = match (loss_ppm, queue_us) {
                (150_000, 12_000) => Some(1_900_000),
                (10_000, 12_000) => Some(1_400_000),
                (150_000, 2_000) => Some(1_300_000),
                _ => None,
            };
            // An alarm later than 8 s leaves this measurement window empty.
            if let Some(bps) = trace.retest_peak.filter(|_| !extreme) {
                if let Some(at) = trace.random_at_us {
                    let restored = trace.random_restored;
                    assert!(restored <= before_alarm, "{loss_ppm} ppm {queue_us} µs seed {seed}: random restore {restored} exceeded pre-alarm peak {before_alarm} bit/s");
                    let ceiling = restored as f64 * 1.08_f64.powf((8_000_000 - at) as f64 / 1e6);
                    assert!(bps as f64 <= ceiling, "{loss_ppm} ppm {queue_us} µs seed {seed}: retest peak {bps} exceeded 8%/s growth from {restored} at {at} µs, ceiling {ceiling} bit/s");
                } else if let Some(limit) = retest_limit {
                    assert!(bps <= limit, "{loss_ppm} ppm {queue_us} µs seed {seed}: peak from first alarm to 8 s was {bps} bit/s, limit {limit}");
                }
            }
            if (loss_ppm, queue_us) == (150_000, 12_000) {
                assert!(before_alarm <= 2_600_000, "15% loss 12 ms policer seed {seed}: pre-alarm peak {before_alarm} exceeds 2600000 bit/s");
            }
            let (cap, floor) = match (loss_ppm, queue_us) {
                (10_000, 2_000) => (1_300_000, 600_000),
                (10_000, _) => (1_700_000, 900_000),
                (_, 2_000) => (1_400_000, 550_000),
                _ => (1_700_000, 550_000),
            };
            assert!(restore_peak_ratio <= 1.45, "{loss_ppm} ppm {queue_us} µs policer seed {seed}: after 8 s the peak before revert was {restore_peak_ratio:.6} times the random restore, limit 1.45");
            assert!(peak <= cap, "{loss_ppm} ppm {queue_us} µs policer seed {seed}: peak {peak} outside a random retest exceeds {cap} bit/s");
            assert!(mean >= floor, "{loss_ppm} ppm {queue_us} µs policer seed {seed}: mean {mean} below {floor} bit/s");
            if loss_ppm == 10_000 {
                let from = if extreme { 8 } else { 5 };
                assert!(max_level < 0.04, "1% loss {queue_us} µs policer seed {seed}: peak whole-second level {max_level} must be below 4% from {from} s");
                assert!(level < 0.025, "1% loss {queue_us} µs policer seed {seed}: 15 s level {level} must be below 2.5%");
            } else {
                assert!((0.07..=0.24).contains(&level), "15% loss {queue_us} µs policer seed {seed}: 20 s level {level} outside 7–24%");
            }
        }
    }

    #[test]
    fn a_policer_that_drops_from_four_megabits_limits_the_rate_again_by_fourteen_seconds() {
        let mut results = Vec::new();
        for seed in SEEDS {
            let mut call = Call::new(PathConfig { rate_bps: 4_000_000, queue_us: 12_000, loss_ppm: 10_000, ..Default::default() }, seed);
            call.policer_trace = Some(PolicerTrace::default());
            call.run_to(5, |_| {});
            let early_peak = call.window.peak;
            call.change_path_at(10_000_000, |path| path.rate_bps = 1_500_000);
            let ten = call.rate.estimate_bps();
            call.begin_window();
            let (fourteen, _) = call.run_to(14, |_| {});
            let recovery_peak = call.window.peak;
            call.begin_window();
            let mut tail = vec![fourteen];
            let (_, level) = call.run_to(20, |c| {
                if c.now_us % 1_000_000 == 0 {
                    tail.push(c.rate.estimate_bps());
                }
            });
            call.print_window("policer_drop", seed);
            let trace = call.policer_trace.unwrap();
            eprintln!("dropping policer seed {seed}: pre-alarm {}, first alarm to 8 s {:?}, 8–20 s {}, 14–20 s {}",
                trace.before_alarm_peak, trace.retest_peak, trace.late_peak, call.window.peak);
            if call.rate.events.reverted > 0 || call.window.peak > 2_000_000 || level >= 0.03 {
                eprintln!("dropping policer seed {seed} decisions through 5 s and later dips:\n  {}", trace.decisions.join("\n  "));
                eprintln!("dropping policer seed {seed} estimates each second from 14 to 20 s: {tail:?} bit/s");
            }
            eprintln!("4 to 1.5 Mbit/s seed {seed}: first 5 s peak {early_peak}, 10 s {ten}, 10–14 s peak {recovery_peak}, 14 s {fourteen}");
            results.push((seed, call.window.peak, level));
        }
        for (seed, peak, level) in results {
            assert!(peak <= 2_000_000, "4 to 1.5 Mbit/s policer seed {seed}: 14–20 s peak {peak} bit/s exceeds 2 Mbit/s");
            assert!(level < 0.03, "4 to 1.5 Mbit/s policer seed {seed}: 20 s level {level} must be below 3%");
        }
    }

    #[test]
    fn a_change_in_random_loss_replaces_the_level_and_restores_the_rate() {
        let mut results = Vec::new();
        for seed in SEEDS {
            let mut call = Call::new(PathConfig { loss_ppm: 10_000, ..Default::default() }, seed);
            call.app_bps = 4_000_000;
            call.change_path_at(6_000_000, |path| path.loss_ppm = 100_000);
            let six = call.rate.estimate_bps();
            call.begin_window();
            let (nine, _) = call.run_to(9, |_| {});
            let (_, level10) = call.run_to(10, |_| {});
            let (_, level12) = call.run_to(12, |_| {});
            let (_, level15) = call.run_to(15, |_| {});
            call.print_window("level_change", seed);
            eprintln!("level change seed {seed}: 6 s {six}, 9 s {nine}, minimum {} bit/s, levels at 10/12/15 s {level10:.8}/{level12:.8}/{level15:.8}", call.window.min);
            results.push((seed, six, nine, level15, call.window.min, call.rate.events.reverted));
        }
        for (seed, six, nine, level, low, reverted) in results {
            assert_eq!(reverted, 0, "1% to 10% seed {seed} must keep the learned level after a true level change, got {reverted} reverts");
            assert!((0.07..=0.13).contains(&level), "1% to 10% seed {seed}: 15 s level {level} outside 7–13%");
            assert!(nine >= six, "1% to 10% seed {seed}: 9 s estimate {nine} below the 6 s rate {six} bit/s");
            assert!(100 * low >= 45 * six, "1% to 10% seed {seed}: minimum {low} below 45% of {six} bit/s");
        }
    }

    #[test]
    fn a_step_to_heavy_random_loss_is_learned() {
        const STEP_US: u64 = 10_000_000;
        for rate_bps in [0, 2_000_000] {
            for loss_ppm in [200_000, 350_000, 500_000] {
                for seed in SEEDS {
                    let case = format!("1% to {loss_ppm} ppm, path {rate_bps} bit/s, seed {seed}");
                    let mut call = Call::new(PathConfig {
                        rate_bps, queue_us: 300_000, loss_ppm: 10_000, ..Default::default()
                    }, seed);
                    call.app_bps = 4_000_000;
                    call.change_path_at(STEP_US, |path| path.loss_ppm = loss_ppm);
                    let mut counted = LossSample::default();
                    let mut first_alarm = None;
                    let mut first_verdict = None;
                    let mut pre_alarm = None;
                    let mut reading_at = None;
                    let mut last_dip_free = None;
                    while call.now_us < 30_000_000 {
                        let events = call.rate.loss_events();
                        let before = call.rate.estimate_bps();
                        let settled = call.step();
                        let now = call.now_us;
                        let rate = &call.rate;
                        // Alarms and verdicts of the 1% start before the step don't count.
                        if rate.events.alarms > events.alarms {
                            pre_alarm = Some(before);
                            if now > STEP_US {
                                first_alarm.get_or_insert(now);
                            }
                        }
                        let random = rate.events.random > events.random;
                        if random || rate.events.clean > events.clean {
                            let verdict = if random { "random" } else { "clean" };
                            let after = rate.estimate_bps();
                            if now > STEP_US {
                                first_verdict.get_or_insert((now, verdict, after, pre_alarm));
                            }
                            eprintln!("{case}: {verdict} at {now} µs, estimate {after} bit/s, pre-alarm {pre_alarm:?}");
                        } else if rate.events.dirty > events.dirty {
                            eprintln!("{case}: dip abandoned as dirty at {now} µs");
                        }
                        if now < 11_000_000 {
                            continue;
                        }
                        counted.add(settled);
                        if reading_at.is_none() && counted.lost > 0 {
                            let m = counted.lost as f64 / counted.total();
                            if rate.video_loss_level().is_some_and(|level| level >= 0.8 * m) {
                                reading_at = Some(now);
                            }
                        }
                        // In 32 paired seeds per cell a 33/250 draw sat near the watch's neutral
                        // point: the worst ratio at 18 s was 0.678 (0.669 at 21 s), above 0.6.
                        // Skip open dips: a retest can hold the old level until its verdict.
                        if now >= 18_000_000 && now % 1_000_000 == 0 && rate.dip.is_none() {
                            let level = rate.random_loss();
                            let m = counted.lost as f64 / counted.total();
                            let sample = format!("{case} at {} s: level {level}, counted m {m}, pooled {}/{}, dip open {}",
                                now / 1_000_000, rate.level_lost, rate.level_total, rate.dip.is_some());
                            assert!((0.6 * m..=1.25 * m + 0.02).contains(&level), "{sample}: level outside the in-run band");
                            last_dip_free = Some((level, m, sample));
                        }
                    }
                    eprintln!("{case}: first alarm {first_alarm:?} µs, reading reached 0.8m at {reading_at:?} µs, loss_cap {:?} bit/s, {:?}",
                        call.rate.loss_cap, call.rate.loss_events());
                    assert!(first_alarm.is_some_and(|at| at < 11_500_000), "{case}: expected an alarm before 11.5 s, got {first_alarm:?} µs");
                    let Some((at, verdict, after, before)) = first_verdict else { panic!("{case}: no statistical verdict by 30 s") };
                    assert_eq!(verdict, "random", "{case}: first statistical verdict at {at} µs should recognize random loss");
                    assert_eq!(Some(after), before, "{case}: first random verdict at {at} µs should restore its dip's pre-alarm estimate");
                    let Some((level, m, sample)) = last_dip_free else { panic!("{case}: dip open at every whole second from 18 to 30 s") };
                    // The neutral point is 1.25 times the reference, giving a settled lower
                    // ratio of 0.8 with a two-percentage-point allowance for sampling.
                    assert!((0.8 * m - 0.02..=1.25 * m + 0.02).contains(&level), "{sample}: level outside the settled band");
                }
            }
        }
    }

    #[test]
    fn a_two_hundred_millisecond_burst_recovers_its_rate_by_eight_seconds() {
        let mut results = Vec::new();
        for seed in SEEDS {
            let mut call = Call::new(PathConfig { loss_ppm: 10_000, ..Default::default() }, seed);
            call.app_bps = 4_000_000;
            call.change_path_at(6_000_000, |path| path.loss_ppm = 1_000_000);
            let six = call.rate.estimate_bps();
            call.begin_window();
            call.change_path_at(6_200_000, |path| path.loss_ppm = 10_000);
            let (eight, _) = call.run_to(8, |_| {});
            call.print_window("burst", seed);
            eprintln!("burst seed {seed}: 6 s {six}, 8 s {eight}, minimum {} bit/s", call.window.min);
            results.push((seed, six, eight));
        }
        for (seed, six, eight) in results {
            assert!(10 * eight >= 9 * six, "200 ms outage seed {seed}: 8 s estimate {eight} below 90% of the 6 s rate {six} bit/s");
        }
    }

    #[test]
    fn rate_growth_is_limited_by_what_the_application_sends() {
        let mut call = Call::new(PathConfig::default(), 7);
        call.app_bps = 200_000;
        while call.now_us < 6_000_000 {
            call.step();
            let bps = call.rate.estimate_bps();
            assert!(bps <= 300_000, "a 200 kbit/s application grew to {bps} bit/s at {} µs", call.now_us);
        }
        assert_eq!(call.path.stats.sent, 150, "the pacer should send exactly 200 kbit/s over six seconds");
        call.print_window("app_limited", 7);
    }

    #[test]
    fn a_bursty_window_share_cut_uses_the_service_rate_of_a_short_train() {
        // The previous capacity estimate is high. After an idle second one click
        // puts a roughly 300 kbit picture through a lossless 1.5 Mbit/s router.
        let capacity = 1_500_000;
        let mut call = Call::with_start_bps(PathConfig { rate_bps: capacity, ..Default::default() }, 1, 4_000_000);
        call.app_bps = 0;
        call.run_to(1, |_| {});
        while call.now_us < 2_000_000 {
            call.app_bps = if call.now_us < 1_075_000 { u64::MAX } else { 0 };
            call.step();
            if call.rate.events.dispersed_cuts > 0 {
                let (receive_us, send_us) = call.rate.delivery_spans_us();
                let delivered = call.rate.delivered_bps();
                let after = call.rate.estimate_bps();
                // The first timestamp is already the end of the first datagram.
                let observed_bits = (call.rate.arrivals.len() as u64 - 1) * call.packet_bits;
                let service_bps = observed_bits * 1_000_000 / receive_us;
                eprintln!("partial share train at {} µs: sent {} bits, arrival/send spans {receive_us}/{send_us} µs, service {service_bps} bit/s, 500 ms delivered {delivered} bit/s, cut to {after} bit/s",
                    call.now_us, call.path.stats.sent * call.packet_bits);
                assert_eq!(call.path.stats.lost + call.path.stats.queue_drops, 0);
                // Allow one datagram of measurement error over the observed train.
                let tolerance = call.packet_bits * 1_000_000 / receive_us;
                assert!(service_bps.abs_diff(capacity) <= tolerance, "the train should measure the bottleneck");
                assert!(after.abs_diff(capacity * 85 / 100) <= tolerance,
                    "the train drained at {service_bps} bit/s; a 15% backoff left {after} bit/s");
                return;
            }
        }
        panic!("the overspeed train should trigger an app-limited dispersion backoff");
    }
}
