//! Ring handoff between the audio thread and a live worklet's JS worker.
//!
//! The mixer writes each quantum's inputs into the slot its frame names and reads back the
//! result it submitted `latency` quanta earlier. A slot belongs to one side at a time and changes
//! hands through a release store of its state. A host callback renders several quanta back to
//! back, so a fixed one-quantum latency left the worker no time inside the burst and dropped most
//! of it. A result that is not ready yet costs one silent quantum and raises the latency by one;
//! the quantum it was computing is still played next, so no input is lost and the latency settles
//! at the host burst size. Only a worker that falls a whole ring behind loses quanta. Once the
//! worker has been a whole quantum early for a while, the latency shrinks by one again: the due
//! result fades over into the next.
//!
//! `process()` returning false only clears the node's active source flag: the graph keeps calling
//! the processor while any of its inputs is actively processing (W3C AudioWorkletNode lifetime).

use crate::{WorkletProcessorBridge, MAX_CHANNELS, RENDER_QUANTUM_FRAMES as Q};
use std::sync::atomic::{fence, AtomicBool, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread::Thread;

/// Quanta in flight per node: covers host callbacks of up to `(DEPTH - 1) * 128` frames (3,968 frames).
const DEPTH: usize = 32;
const EMPTY: u8 = 0;
const SUBMITTED: u8 = 1;
const COMPLETE: u8 = 2;

/// Frames the worker has to be a quantum early for, without a break, before the latency shrinks.
/// Each time that proves too soon doubles the wait, up to the longest.
const PATIENCE: u64 = 16_384;
const LONGEST_PATIENCE: u64 = PATIENCE << 8;

type Block = Vec<f32>;

/// Wakes a worker from the audio thread, which calls into the OS only when the worker sleeps.
#[derive(Clone)]
pub struct WorkerWaker {
    thread: Thread,
    asleep: Arc<AtomicBool>,
}

impl WorkerWaker {
    /// `asleep` is shared by every waker of `thread`.
    pub(crate) fn new(thread: Thread, asleep: Arc<AtomicBool>) -> Self {
        Self { thread, asleep }
    }

    /// Call after publishing the work. Answers whether the worker had to be woken.
    fn wake(&self) -> bool {
        // Pairs with the fence in `sleep_unless`: the worker sees the work, or this sees it asleep.
        fence(Ordering::SeqCst);
        let asleep = self.asleep.load(Ordering::Relaxed) && self.asleep.swap(false, Ordering::Relaxed);
        if asleep {
            self.thread.unpark();
        }
        asleep
    }

    /// Wake the worker for something `sleep_unless` does not look at.
    pub(crate) fn unpark(&self) {
        self.thread.unpark();
    }

    /// The worker's side: sleep until woken, unless there is work.
    pub(crate) fn sleep_unless(&self, has_work: impl FnOnce() -> bool) {
        self.asleep.store(true, Ordering::Relaxed);
        fence(Ordering::SeqCst);
        if !has_work() {
            std::thread::park();
        }
        self.asleep.store(false, Ordering::Relaxed);
    }
}

struct Samples(Box<[AtomicU32]>);

impl Samples {
    fn new(frames: usize) -> Self {
        Self((0..frames).map(|_| AtomicU32::new(0)).collect())
    }

    fn write(&self, source: &[f32]) {
        for (slot, &value) in self.0.iter().zip(source) {
            slot.store(value.to_bits(), Ordering::Relaxed);
        }
    }

    fn read(&self, destination: &mut [f32]) {
        for (slot, value) in self.0.iter().zip(destination) {
            *value = f32::from_bits(slot.load(Ordering::Relaxed));
        }
    }

    /// Fade from what `destination` holds into these samples over its length.
    fn fade_into(&self, destination: &mut [f32]) {
        let step = 1.0 / destination.len() as f32;
        for (i, (slot, value)) in self.0.iter().zip(destination).enumerate() {
            *value += (f32::from_bits(slot.load(Ordering::Relaxed)) - *value) * (i + 1) as f32 * step;
        }
    }
}

struct Bus {
    count: AtomicUsize,
    channels: Vec<Samples>,
}

impl Bus {
    fn new(capacity: usize, frames: usize) -> Self {
        Self { count: AtomicUsize::new(0), channels: (0..capacity).map(|_| Samples::new(frames)).collect() }
    }

    fn active(&self) -> &[Samples] {
        &self.channels[..self.count.load(Ordering::Relaxed)]
    }

    fn set_count(&self, channels: usize) {
        self.count.store(channels.min(self.channels.len()), Ordering::Relaxed);
    }
}

// Source rank and output port are local to the submitted quantum. The worker
// finishes the parameter after rendering that source, before running the consumer.
#[derive(Default)]
struct ParamRoute {
    rank: AtomicUsize,
    port: AtomicU8,
    default: AtomicU32,
    min: AtomicU32,
    max: AtomicU32,
}

struct Slot {
    rank: AtomicUsize,
    routes: Vec<ParamRoute>,
    state: AtomicU8,
    frame: AtomicU64,
    keep_alive: AtomicBool,
    inputs: Vec<Bus>,
    outputs: Vec<Bus>,
    parameters: Vec<(AtomicUsize, Samples)>,
}

struct Shared {
    mixer_closed: AtomicBool,
    endpoint_closed: AtomicBool,
    names: Vec<String>,
    slots: Vec<Slot>,
}

struct Source {
    rank: usize,
    port: u8,
    default: f32,
    min: f32,
    max: f32,
}

pub struct LiveBridge {
    rank: usize,
    sources: Vec<Option<Source>>,
    shared: Arc<Shared>,
    worker: WorkerWaker,
    /// Frames per quantum: the length of every block that crosses the ring.
    quantum: u64,
    frame: u64,
    /// Quanta between submitting a block and playing its result.
    latency: u64,
    /// Frames in a row for which the result after the due one was ready too.
    early: u64,
    /// How many of those the latency shrinks after.
    patience: u64,
    /// The last change of the latency was a shrink.
    shrunk: bool,
    /// The active source flag: what `process()` returned for the newest result played.
    active: bool,
    /// Monotonic SPSC write cursor (`write_idx % DEPTH`).
    write_idx: usize,
    /// FIFO of submitted `(frame, slot_idx)` awaiting playback/collection.
    pending: [(u64, usize); DEPTH],
    pending_head: usize,
    pending_len: usize,
}

/// Worker-side half of the ring. The worker can drive several endpoints from its own loop.
pub struct WorkletEndpoint {
    shared: Arc<Shared>,
    read_idx: usize,
    single_step: bool,
    rendered: Option<(u64, usize)>,
    widths: Vec<usize>,
    inputs: Vec<Vec<Block>>,
    outputs: Vec<Vec<Block>>,
    parameters: Vec<Block>,
}

/// Allocate the PCM storage before attaching the bridge to the mixer. An output with a dynamic
/// channel count reserves room for the graph maximum.
pub fn pipeline(
    inputs: usize,
    output_channels: &[usize],
    parameter_names: Vec<String>,
    worker: WorkerWaker,
    quantum: usize,
) -> (Box<dyn WorkletProcessorBridge>, WorkletEndpoint) {
    let width = |n: usize| if n == 0 { MAX_CHANNELS } else { n.min(MAX_CHANNELS) };
    let params = parameter_names.len();
    let frames = quantum.max(1);
    // Large quanta need few in flight, and each slot is correspondingly large.
    let depth = (DEPTH * Q / frames).clamp(4.min(DEPTH), DEPTH);
    let depth = if frames < Q { DEPTH } else { depth };
    let shared = Arc::new(Shared {
        mixer_closed: AtomicBool::new(false),
        endpoint_closed: AtomicBool::new(false),
        names: parameter_names,
        slots: (0..depth).map(|_| Slot {
            rank: AtomicUsize::new(0),
            routes: (0..params).map(|_| ParamRoute::default()).collect(),
            state: AtomicU8::new(EMPTY),
            frame: AtomicU64::new(u64::MAX),
            keep_alive: AtomicBool::new(true),
            inputs: (0..inputs).map(|_| Bus::new(MAX_CHANNELS, frames)).collect(),
            outputs: output_channels.iter().map(|&n| Bus::new(width(n), frames)).collect(),
            parameters: (0..params).map(|_| (AtomicUsize::new(0), Samples::new(frames))).collect(),
        }).collect(),
    });
    let endpoint = WorkletEndpoint {
        read_idx: 0,
        single_step: false,
        rendered: None,
        widths: vec![0; output_channels.len()],
        inputs: vec![vec![vec![0.0; frames]; MAX_CHANNELS]; inputs],
        outputs: output_channels.iter().map(|&n| vec![vec![0.0; frames]; width(n)]).collect(),
        parameters: vec![vec![0.0; frames]; params],
        shared: shared.clone(),
    };
    (
        Box::new(LiveBridge {
            rank: 0,
            sources: (0..params).map(|_| None).collect(),
            shared,
            worker,
            quantum: frames as u64,
            frame: 0,
            latency: 1,
            early: 0,
            patience: PATIENCE,
            shrunk: false,
            active: true,
            write_idx: 0,
            pending: [(0, 0); DEPTH],
            pending_head: 0,
            pending_len: 0,
        }),
        endpoint,
    )
}

impl Drop for LiveBridge {
    fn drop(&mut self) {
        self.shared.mixer_closed.store(true, Ordering::Release);
        self.worker.unpark();
    }
}

impl Drop for WorkletEndpoint {
    fn drop(&mut self) {
        self.shared.endpoint_closed.store(true, Ordering::Release);
    }
}

impl WorkletEndpoint {
    pub fn closed(&self) -> bool {
        self.shared.mixer_closed.load(Ordering::Acquire)
    }

    pub(crate) fn set_single_step(&mut self, single_step: bool) {
        self.single_step = single_step;
    }

    /// Whether a quantum waits here, or the node is gone.
    pub(crate) fn has_work(&self) -> bool {
        self.closed() || self.next_position().is_some()
    }

    /// Graph order, independent of the order in which the processors were created.
    fn next_position(&self) -> Option<(u64, usize)> {
        if self.closed() {
            return None;
        }
        let slot = &self.shared.slots[self.read_idx % self.shared.slots.len()];
        (slot.state.load(Ordering::Acquire) == SUBMITTED).then(|| {
            (slot.frame.load(Ordering::Relaxed), slot.rank.load(Ordering::Relaxed))
        })
    }

    /// Select the next processor and apply direct AudioParam connections while
    /// the producer's output is still in its worker-local scratch planes.
    pub(crate) fn prepare_next(nodes: &mut [(u64, Self)]) -> Option<usize> {
        let earliest = || nodes.iter().enumerate()
            .filter_map(|(i, (_, p))| p.next_position().map(|pos| (pos, i))).min();
        // Submissions are published in graph order. After the first acquire, a
        // second pass sees any earlier submission missed during that scan.
        earliest()?;
        let ((frame, _), index) = earliest()?;
        let (before, tail) = nodes.split_at_mut(index);
        let ((_, dst), after) = tail.split_first_mut()?;
        let slot = &dst.shared.slots[dst.read_idx % dst.shared.slots.len()];
        for ((route, (len, samples)), scratch) in slot.routes.iter().zip(&slot.parameters).zip(&mut dst.parameters) {
            let Some(rank) = route.rank.load(Ordering::Relaxed).checked_sub(1) else { continue };
            let mut modulation = [0.0; Q];
            if let Some((_, src)) = before.iter().chain(after.iter())
                .find(|(_, src)| src.rendered == Some((frame, rank)))
            {
                let port = route.port.load(Ordering::Relaxed) as usize;
                if let Some(planes) = src.outputs.get(port) {
                    crate::AudioBus::mix_planes_to_mono(&planes[..src.widths[port]], &mut modulation[..scratch.len()]);
                }
            }
            let values = &mut scratch[..len.load(Ordering::Relaxed)];
            samples.read(values);
            let float = |a: &AtomicU32| f32::from_bits(a.load(Ordering::Relaxed));
            for (value, input) in values.iter_mut().zip(modulation) {
                *value = crate::AudioParamState::constrain(
                    *value + input, float(&route.default), float(&route.min), float(&route.max),
                );
            }
            samples.write(values);
        }
        Some(index)
    }

    /// Process the submitted quanta in strict FIFO order (one if `single_step`, else up to `DEPTH`)
    /// so the worker can interleave endpoints frame-by-frame and service control tasks.
    pub fn drain(
        &mut self,
        mut process: impl FnMut(u64, &[&[&[f32]]], &mut [&mut [&mut [f32]]], &[(&str, &[f32])]) -> bool,
    ) {
        let limit = if self.single_step { 1 } else { DEPTH };
        for _ in 0..limit {
            if !self.drain_one(&mut process) {
                return;
            }
        }
    }

    /// Process the oldest submitted quantum in strict FIFO order; false when none is ready.
    pub fn drain_one(
        &mut self,
        process: &mut impl FnMut(u64, &[&[&[f32]]], &mut [&mut [&mut [f32]]], &[(&str, &[f32])]) -> bool,
    ) -> bool {
        if self.closed() {
            return false;
        }
        let shared = &*self.shared;
        let slot = &shared.slots[self.read_idx % shared.slots.len()];
        if slot.state.load(Ordering::Acquire) != SUBMITTED {
            return false;
        }
        let inputs: Vec<Vec<&[f32]>> = slot.inputs.iter().zip(&mut self.inputs)
            .map(|(bus, scratch)| bus.active().iter().zip(scratch).map(|(samples, block)| {
                samples.read(block);
                &block[..]
            }).collect()).collect();
        let inputs: Vec<&[&[f32]]> = inputs.iter().map(Vec::as_slice).collect();
        let params: Vec<(&str, &[f32])> = slot.parameters.iter().zip(&shared.names).zip(&mut self.parameters)
            .map(|(((len, samples), name), scratch)| {
                let values = &mut scratch[..len.load(Ordering::Relaxed)];
                samples.read(values);
                (name.as_str(), &*values)
            }).collect();
        let mut outputs: Vec<Vec<&mut [f32]>> = slot.outputs.iter().zip(&mut self.outputs)
            .map(|(bus, scratch)| scratch[..bus.active().len()].iter_mut().map(|block| {
                block.fill(0.0);
                block.as_mut_slice()
            }).collect()).collect();
        let mut ports: Vec<&mut [&mut [f32]]> = outputs.iter_mut().map(Vec::as_mut_slice).collect();
        let keep_alive = process(slot.frame.load(Ordering::Relaxed), &inputs, &mut ports, &params);
        self.rendered = Some((slot.frame.load(Ordering::Relaxed), slot.rank.load(Ordering::Relaxed)));
        for ((bus, channels), width) in slot.outputs.iter().zip(&outputs).zip(&mut self.widths) {
            *width = channels.len();
            for (samples, block) in bus.active().iter().zip(channels) {
                samples.write(block);
            }
        }
        slot.keep_alive.store(keep_alive, Ordering::Relaxed);
        slot.state.store(COMPLETE, Ordering::Release);
        self.read_idx = self.read_idx.wrapping_add(1);
        true
    }
}

impl LiveBridge {
    pub(crate) fn begin_block(&mut self, rank: usize) -> std::thread::ThreadId {
        self.rank = rank;
        for source in &mut self.sources { *source = None; }
        self.worker.thread.id()
    }

    pub(crate) fn route(&mut self, index: usize, rank: usize, port: u8, param: &crate::AudioParamState) {
        self.sources[index] = Some(Source {
            rank, port, default: param.default_value, min: param.min_value, max: param.max_value,
        });
    }

    /// Play the result submitted `latency` quanta ago, or wait one more quantum for it.
    /// Returns `true` when a completed block was copied into `outputs`.
    fn collect(&mut self, outputs: &mut [&mut [&mut [f32]]]) -> bool {
        let Some(due) = self.frame.checked_sub(self.latency * self.quantum) else {
            return false;
        };
        while self.pending_len > 0 {
            let (sub_frame, slot_idx) = self.pending[self.pending_head];
            if sub_frame > due {
                return false;
            }
            let state = self.shared.slots[slot_idx].state.load(Ordering::Acquire);
            if sub_frame < due {
                self.release_oldest(state);
                continue;
            }
            return match state {
                COMPLETE => {
                    self.play(slot_idx, outputs, Samples::read);
                    self.release_oldest(state);
                    match self.ready_after(sub_frame) {
                        Some(next) => {
                            self.early += self.quantum;
                            let same_width = {
                                let width = |slot: usize, port: usize| self.shared.slots[slot].outputs[port].active().len();
                                (0..outputs.len()).all(|port| width(slot_idx, port) == width(next, port))
                            };
                            if self.early >= self.patience.max(8 * self.quantum) && same_width && self.latency > 1 {
                                self.play(next, outputs, Samples::fade_into);
                                self.release_oldest(COMPLETE);
                                self.latency -= 1;
                                self.early = 0;
                                if self.shrunk {
                                    // The shrink before this one held.
                                    self.patience = (self.patience / 2).max(PATIENCE);
                                }
                                self.shrunk = true;
                            }
                        }
                        None => self.early = 0,
                    }
                    true
                }
                SUBMITTED => {
                    self.early = 0;
                    if self.latency + 1 < self.shared.slots.len() as u64 {
                        self.latency += 1;
                        if self.shrunk {
                            self.patience = (self.patience * 2).min(LONGEST_PATIENCE);
                        }
                        self.shrunk = false;
                    }
                    false
                }
                _ => false,
            };
        }
        false
    }

    fn play(&self, slot: usize, outputs: &mut [&mut [&mut [f32]]], mix: fn(&Samples, &mut [f32])) {
        for (port, bus) in outputs.iter_mut().zip(&self.shared.slots[slot].outputs) {
            for (channel, samples) in port.iter_mut().zip(bus.active()) {
                mix(samples, channel);
            }
        }
    }

    /// Done with the oldest pending quantum, whose slot was in `state`.
    fn release_oldest(&mut self, state: u8) {
        let (_, slot) = self.pending[self.pending_head];
        if state == COMPLETE {
            let slot = &self.shared.slots[slot];
            self.active = slot.keep_alive.load(Ordering::Relaxed);
            slot.state.store(EMPTY, Ordering::Release);
        }
        self.pending_head = (self.pending_head + 1) % DEPTH;
        self.pending_len -= 1;
    }

    /// The slot of the oldest pending quantum, if it is the one after `frame` and finished.
    fn ready_after(&self, frame: u64) -> Option<usize> {
        let (next, slot) = self.pending[self.pending_head];
        (self.pending_len > 0
            && next == frame + self.quantum
            && self.shared.slots[slot].state.load(Ordering::Acquire) == COMPLETE)
            .then_some(slot)
    }
}

impl WorkletProcessorBridge for LiveBridge {
    fn live_pipeline(&mut self) -> Option<&mut Self> { Some(self) }

    fn set_current_frame(&mut self, frame: u64) {
        self.frame = frame;
    }

    fn has_pending_output(&self) -> bool {
        self.pending_len > 0
    }

    fn due_output_channels(&self, port: usize) -> usize {
        if self.pending_len == 0 {
            return 0;
        }
        let Some(due) = self.frame.checked_sub(self.latency * self.quantum) else {
            return 0;
        };
        let (sub_frame, slot_idx) = self.pending[self.pending_head];
        if sub_frame > due {
            return 0;
        }
        self.shared.slots[slot_idx]
            .outputs
            .get(port)
            .map_or(0, |bus| bus.count.load(Ordering::Relaxed))
    }

    fn collect_pending(&mut self, outputs: &mut [&mut [&mut [f32]]]) -> bool {
        for channel in outputs.iter_mut().flat_map(|bus| bus.iter_mut()) {
            channel.fill(0.0);
        }
        if self.shared.endpoint_closed.load(Ordering::Acquire) {
            return false;
        }
        let played = self.collect(outputs);
        played || self.active || self.pending_len > 0
    }

    fn process(
        &mut self,
        inputs: &[&[&[f32]]],
        outputs: &mut [&mut [&mut [f32]]],
        params: &[(&str, &[f32])],
    ) -> bool {
        for channel in outputs.iter_mut().flat_map(|bus| bus.iter_mut()) {
            channel.fill(0.0);
        }
        if self.shared.endpoint_closed.load(Ordering::Acquire) {
            return false;
        }
        self.collect(outputs);
        // If the ring or target slot is still held by a stalled worker, skip submitting this quantum.
        let depth = self.shared.slots.len();
        let slot_idx = self.write_idx % depth;
        let slot = &self.shared.slots[slot_idx];
        if self.pending_len == depth || slot.state.load(Ordering::Acquire) == SUBMITTED {
            return self.active;
        }
        // The counts describe this submission even if the topology changes before it returns.
        for (bus, channels) in slot.inputs.iter().zip(inputs) {
            bus.set_count(channels.len());
            for (samples, channel) in bus.active().iter().zip(channels.iter()) {
                samples.write(channel);
            }
        }
        for (bus, channels) in slot.outputs.iter().zip(outputs.iter()) {
            bus.set_count(channels.len());
        }
        for (((len, samples), &(name, values)), expected) in slot.parameters.iter().zip(params).zip(&self.shared.names) {
            debug_assert_eq!(name, expected);
            len.store(values.len(), Ordering::Relaxed);
            samples.write(values);
        }
        slot.rank.store(self.rank, Ordering::Relaxed);
        for (route, source) in slot.routes.iter().zip(&self.sources) {
            if let Some(source) = source {
                route.rank.store(source.rank + 1, Ordering::Relaxed);
                route.port.store(source.port, Ordering::Relaxed);
                route.default.store(source.default.to_bits(), Ordering::Relaxed);
                route.min.store(source.min.to_bits(), Ordering::Relaxed);
                route.max.store(source.max.to_bits(), Ordering::Relaxed);
            } else {
                route.rank.store(0, Ordering::Relaxed);
            }
        }
        slot.frame.store(self.frame, Ordering::Relaxed);
        slot.state.store(SUBMITTED, Ordering::Release);
        let tail = (self.pending_head + self.pending_len) % DEPTH;
        self.pending[tail] = (self.frame, slot_idx);
        self.pending_len += 1;
        self.write_idx = self.write_idx.wrapping_add(1);
        self.worker.wake();
        self.active
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Bridge = Box<dyn WorkletProcessorBridge>;

    /// Of a worker that runs when the test says so.
    fn waker() -> WorkerWaker {
        WorkerWaker::new(std::thread::current(), Arc::default())
    }

    fn render(bridge: &mut Bridge, frame: u64, sample: f32, gain: &[f32]) -> ([f32; Q], bool) {
        bridge.set_current_frame(frame);
        let mut result = [9.0; Q];
        let active = bridge.process(&[&[&[sample; Q]]], &mut [&mut [&mut result]], &[("gain", gain)]);
        (result, active)
    }

    /// The worker multiplies input by gain and records which frames it saw.
    fn drain(endpoint: &mut WorkletEndpoint, seen: &mut Vec<u64>, keep_alive: impl Fn(u64) -> bool) {
        endpoint.drain(|frame, inputs, outputs, params| {
            let gain = params[0].1;
            for (i, sample) in outputs[0][0].iter_mut().enumerate() {
                *sample = inputs[0][0][i] * gain[i % gain.len()];
            }
            seen.push(frame);
            keep_alive(frame)
        });
    }

    #[test]
    fn late_results_cost_one_silent_quantum_and_bursts_settle_without_gaps() {
        let (mut bridge, mut endpoint) = pipeline(1, &[0], vec!["gain".into()], waker(), Q);
        let mut seen = Vec::new();

        // An a-rate change at the last frame checks the whole block crosses the ring.
        let mut gain = [0.25; Q];
        gain[Q - 1] = 0.75;
        assert_eq!(render(&mut bridge, 0, 1.0, &gain), ([0.0; Q], true));
        drain(&mut endpoint, &mut seen, |_| true);
        assert_eq!(render(&mut bridge, Q as u64, 2.0, &[1.0]).0, gain);

        // The worker misses the next deadline: one silent quantum, then frame Q plays late
        // instead of being discarded, and every later quantum still reaches the processor.
        assert_eq!(render(&mut bridge, 2 * Q as u64, 3.0, &[1.0]).0, [0.0; Q]);
        drain(&mut endpoint, &mut seen, |_| true);
        assert_eq!(render(&mut bridge, 3 * Q as u64, 4.0, &[1.0]).0, [2.0; Q]);

        // Host bursts of six quanta with no worker time inside a burst: the latency grows
        // until a whole burst is served from the previous one, then output is gapless.
        let mut frame = 4 * Q as u64;
        let mut played = Vec::new();
        for _ in 0..8 {
            for _ in 0..6 {
                let value = (frame / Q as u64) as f32;
                played.push(render(&mut bridge, frame, value, &[1.0]).0[0]);
                frame += Q as u64;
            }
            drain(&mut endpoint, &mut seen, |_| true);
        }
        let tail = &played[played.len() - 18..];
        assert!(tail.windows(2).all(|w| w[1] == w[0] + 1.0), "gapless after settling: {tail:?}");
        let expected: Vec<u64> = (0..frame / Q as u64).map(|q| q * Q as u64).collect();
        assert_eq!(seen, expected, "the processor saw every quantum in order");
    }

    #[test]
    fn a_worker_that_stays_early_earns_the_latency_back() {
        let (mut bridge, mut endpoint) = pipeline(1, &[0], vec!["gain".into()], waker(), Q);
        let mut seen = Vec::new();
        let mut quantum = 0;
        // Each quantum's input is its number, so the output says how far behind it is.
        let mut play = |bridge: &mut Bridge, worker_runs: bool| {
            let played = render(bridge, quantum * Q as u64, quantum as f32, &[1.0]).0;
            quantum += 1;
            if worker_runs {
                drain(&mut endpoint, &mut seen, |_| true);
            }
            (quantum as f32 - 1.0 - played[Q - 1], played)
        };
        let state = |bridge: &mut Bridge| {
            let pipe = bridge.live_pipeline().unwrap();
            (pipe.latency, pipe.patience)
        };
        for _ in 0..4 {
            play(&mut bridge, false);
        }
        play(&mut bridge, true);
        assert_eq!(state(&mut bridge).0, 5);
        assert_eq!(play(&mut bridge, true).0, 5.0);

        // The worker is on time from here: no sample is lost or repeated on the way back to one.
        let wait = (PATIENCE / Q as u64) as usize;
        let mut last = 0.0;
        for _ in 0..4 * wait + 8 {
            for sample in play(&mut bridge, true).1 {
                assert!((0.0..=1.0 + 1.0 / Q as f32).contains(&(sample - last)), "{sample} after {last}");
                last = sample;
            }
        }
        assert_eq!(state(&mut bridge), (1, PATIENCE));
        assert_eq!(play(&mut bridge, true).0, 1.0);

        // Late again after the last shrink: the next one waits twice as long.
        play(&mut bridge, false);
        play(&mut bridge, true);
        assert_eq!(state(&mut bridge), (2, 2 * PATIENCE));
        for _ in 0..wait + 8 {
            play(&mut bridge, true);
        }
        assert_eq!(state(&mut bridge).0, 2);
        for _ in 0..wait {
            play(&mut bridge, true);
        }
        assert_eq!(state(&mut bridge).0, 1);
    }

    #[test]
    fn only_a_sleeping_worker_is_woken() {
        let waker = waker();
        assert!(!waker.wake(), "awake");
        waker.sleep_unless(|| true);
        assert!(!waker.wake(), "kept awake by its work");

        let (asleep, looked) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
        let (sleeping, looking) = (asleep.clone(), looked.clone());
        let worker = std::thread::spawn(move || {
            WorkerWaker::new(std::thread::current(), sleeping).sleep_unless(|| {
                looking.store(true, Ordering::Release);
                false
            });
        });
        let waker = WorkerWaker::new(worker.thread().clone(), asleep);
        // From its last look on, only a wake ends the sleep.
        while !looked.load(Ordering::Acquire) {
            std::thread::yield_now();
        }
        assert!(waker.wake());
        assert!(!waker.wake(), "once is enough");
        worker.join().unwrap();
    }

    #[test]
    fn work_published_as_the_worker_lies_down_is_never_missed() {
        const ROUNDS: usize = 5_000;
        let (published, done) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let asleep = Arc::new(AtomicBool::new(false));
        let (work, finished, sleeping) = (published.clone(), done.clone(), asleep.clone());
        let worker = std::thread::spawn(move || {
            let sleeper = WorkerWaker::new(std::thread::current(), sleeping);
            for round in 0..ROUNDS {
                while work.load(Ordering::Relaxed) <= round {
                    sleeper.sleep_unless(|| work.load(Ordering::Relaxed) > round);
                }
                finished.store(round + 1, Ordering::Release);
            }
        });
        let waker = WorkerWaker::new(worker.thread().clone(), asleep);
        let start = std::time::Instant::now();
        for round in 1..=ROUNDS {
            published.store(round, Ordering::Relaxed);
            waker.wake();
            while done.load(Ordering::Acquire) < round {
                assert!(start.elapsed().as_secs() < 10, "asleep over round {round}");
                std::thread::yield_now();
            }
        }
        worker.join().unwrap();
    }

    #[test]
    fn false_clears_the_active_flag_and_the_processor_keeps_running() {
        let (mut bridge, mut endpoint) = pipeline(1, &[0], vec!["gain".into()], waker(), Q);
        let mut seen = Vec::new();
        render(&mut bridge, 0, 1.0, &[1.0]);
        render(&mut bridge, Q as u64, 2.0, &[1.0]);
        drain(&mut endpoint, &mut seen, |frame| frame != 0);
        assert_eq!(seen, [0, Q as u64]);

        // The flag follows the result being played: frame 0 said false, frame Q said true.
        assert_eq!(render(&mut bridge, 2 * Q as u64, 3.0, &[1.0]), ([1.0; Q], false));
        assert_eq!(render(&mut bridge, 3 * Q as u64, 4.0, &[1.0]), ([2.0; Q], true));
        // A processor that said false is still called for the quanta the graph submits.
        drain(&mut endpoint, &mut seen, |_| false);
        assert_eq!(seen, [0, Q as u64, 2 * Q as u64, 3 * Q as u64]);

        // A gap (the node stopped actively processing) leaves stale slots behind; the ring
        // reuses them and a later submission still plays after its (now two-quantum) latency.
        let later = 40 * Q as u64;
        assert_eq!(render(&mut bridge, later, 7.0, &[1.0]).0, [0.0; Q]);
        drain(&mut endpoint, &mut seen, |_| true);
        assert_eq!(render(&mut bridge, later + Q as u64, 8.0, &[1.0]).0, [0.0; Q]);
        assert_eq!(render(&mut bridge, later + 2 * Q as u64, 9.0, &[1.0]), ([7.0; Q], true));

        drop(bridge);
        assert!(endpoint.closed());
        endpoint.drain(|_, _, _, _| panic!("closed endpoint called its processor"));
    }

    #[test]
    fn live_param_uses_the_same_frame_in_graph_order_and_disconnects() {
        use crate::{AudioGraph, AudioLimits, AutomationRate, EdgeTarget, GraphEdge, NodeSpec, ParamIndex, WorkletParameter};
        let mut graph = AudioGraph::new(48000.0, 1, AudioLimits::default(), None, None);
        let worker = waker();
        let (consumer, dst) = pipeline(0, &[1], vec!["gain".into()], worker.clone(), Q);
        let (producer, src) = pipeline(0, &[1, 2], vec![], worker, Q);
        let mut nodes = [(0, dst), (1, src)];
        let node = graph.add_node(NodeSpec::Worklet {
            number_of_inputs: 0, output_channels: vec![1], processor: consumer,
            parameters: vec![WorkletParameter {
                name: "gain".into(), default_value: 0.25, min_value: 0.0, max_value: 1.0,
                automation_rate: AutomationRate::ARate,
            }],
        }).unwrap();
        let source = graph.add_node(NodeSpec::Worklet {
            number_of_inputs: 0, output_channels: vec![1, 2], processor: producer, parameters: vec![],
        }).unwrap();
        let edge = GraphEdge { src_node: source, src_output: 1, target: EdgeTarget::Param { node, param: ParamIndex(0) } };
        graph.connect(edge).unwrap();
        graph.render_quantum(&mut [&mut [0.0; Q]]);
        assert!(graph.disconnect_edge(edge));
        graph.render_quantum(&mut [&mut [0.0; Q]]);
        let mut seen = Vec::new();
        while let Some(i) = WorkletEndpoint::prepare_next(&mut nodes) {
            assert!(nodes[i].1.drain_one(&mut |frame, _, outputs, params| {
                if i == 1 {
                    outputs[1][0].fill(0.5);
                    outputs[1][1][1] = 2.0;
                } else {
                    seen.push((frame, params[0].1.to_vec()));
                }
                true
            }));
        }
        let mut expected = vec![0.5; Q];
        expected[1] = 1.0;
        assert_eq!(seen, [(0, expected), (Q as u64, vec![0.25])]);
    }

    #[test]
    fn collect_pending_drains_final_block_and_single_step_preserves_fifo_order() {
        let (mut bridge, mut endpoint) = pipeline(1, &[0], vec![], waker(), Q);
        // Submit stereo frame 0, then return false so live submission stops.
        bridge.set_current_frame(0);
        let (mut l0, mut r0) = ([0.0f32; Q], [0.0f32; Q]);
        bridge.process(&[&[&[1.0; Q], &[2.0; Q]]], &mut [&mut [&mut l0, &mut r0]], &[]);
        assert_eq!(endpoint.next_position(), Some((0, 0)));
        endpoint.set_single_step(true);
        endpoint.drain(|frame, inputs, outputs, _| {
            assert_eq!(frame, 0);
            outputs[0][0].copy_from_slice(inputs[0][0]);
            outputs[0][1].copy_from_slice(inputs[0][1]);
            false
        });
        assert_eq!(endpoint.next_position(), None);

        // Input goes inactive/mono before frame Q plays: due_output_channels keeps width=2
        // and collect_pending drains the final block once, then settles to false.
        bridge.set_current_frame(Q as u64);
        assert!(bridge.has_pending_output());
        assert_eq!(bridge.due_output_channels(0), 2);
        let (mut l1, mut r1) = ([0.0f32; Q], [0.0f32; Q]);
        assert!(bridge.collect_pending(&mut [&mut [&mut l1, &mut r1]]));
        assert_eq!((l1[0], r1[0]), (1.0, 2.0));
        assert!(!bridge.has_pending_output());
        assert!(!bridge.collect_pending(&mut [&mut [&mut l1, &mut r1]]));
    }
}
