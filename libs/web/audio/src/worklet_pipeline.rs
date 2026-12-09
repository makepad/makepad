//! Ring handoff between the audio thread and a live worklet's JS worker.
//!
//! The mixer writes each quantum's inputs into the slot its frame names and reads back the
//! result it submitted `latency` quanta earlier. A slot belongs to one side at a time and changes
//! hands through a release store of its state. A host callback renders several quanta back to
//! back, so a fixed one-quantum latency left the worker no time inside the burst and dropped most
//! of it. A result that is not ready yet costs one silent quantum and raises the latency by one;
//! the quantum it was computing is still played next, so no input is lost and the latency settles
//! at the host burst size. Only a worker that falls a whole ring behind loses quanta.
//!
//! `process()` returning false only clears the node's active source flag: the graph keeps calling
//! the processor while any of its inputs is actively processing (W3C AudioWorkletNode lifetime).

use crate::{WorkletProcessorBridge, MAX_CHANNELS, RENDER_QUANTUM_FRAMES as Q};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread::Thread;

/// Quanta in flight per node: covers host callbacks of up to `(DEPTH - 1) * 128` frames (3,968 frames).
const DEPTH: usize = 32;
const EMPTY: u8 = 0;
const SUBMITTED: u8 = 1;
const COMPLETE: u8 = 2;

type Block = [f32; Q];

struct Samples([AtomicU32; Q]);

impl Samples {
    fn new() -> Self {
        Self(std::array::from_fn(|_| AtomicU32::new(0)))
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
}

struct Bus {
    count: AtomicUsize,
    channels: Vec<Samples>,
}

impl Bus {
    fn new(capacity: usize) -> Self {
        Self { count: AtomicUsize::new(0), channels: (0..capacity).map(|_| Samples::new()).collect() }
    }

    fn active(&self) -> &[Samples] {
        &self.channels[..self.count.load(Ordering::Relaxed)]
    }

    fn set_count(&self, channels: usize) {
        self.count.store(channels.min(self.channels.len()), Ordering::Relaxed);
    }
}

struct Slot {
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

struct LiveBridge {
    shared: Arc<Shared>,
    worker: Thread,
    frame: u64,
    /// Quanta between submitting a block and playing its result.
    latency: u64,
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
    worker: Thread,
) -> (Box<dyn WorkletProcessorBridge>, WorkletEndpoint) {
    let width = |n: usize| if n == 0 { MAX_CHANNELS } else { n.min(MAX_CHANNELS) };
    let params = parameter_names.len();
    let shared = Arc::new(Shared {
        mixer_closed: AtomicBool::new(false),
        endpoint_closed: AtomicBool::new(false),
        names: parameter_names,
        slots: (0..DEPTH).map(|_| Slot {
            state: AtomicU8::new(EMPTY),
            frame: AtomicU64::new(u64::MAX),
            keep_alive: AtomicBool::new(true),
            inputs: (0..inputs).map(|_| Bus::new(MAX_CHANNELS)).collect(),
            outputs: output_channels.iter().map(|&n| Bus::new(width(n))).collect(),
            parameters: (0..params).map(|_| (AtomicUsize::new(0), Samples::new())).collect(),
        }).collect(),
    });
    let endpoint = WorkletEndpoint {
        read_idx: 0,
        single_step: false,
        inputs: vec![vec![[0.0; Q]; MAX_CHANNELS]; inputs],
        outputs: output_channels.iter().map(|&n| vec![[0.0; Q]; width(n)]).collect(),
        parameters: vec![[0.0; Q]; params],
        shared: shared.clone(),
    };
    (
        Box::new(LiveBridge {
            shared,
            worker,
            frame: 0,
            latency: 1,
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

    /// Frame of the oldest submitted quantum ready in FIFO order, if any.
    pub(crate) fn peek_next_frame(&self) -> Option<u64> {
        if self.closed() {
            return None;
        }
        let slot = &self.shared.slots[self.read_idx % DEPTH];
        (slot.state.load(Ordering::Acquire) == SUBMITTED).then(|| slot.frame.load(Ordering::Relaxed))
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
        let slot = &shared.slots[self.read_idx % DEPTH];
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
        for (bus, channels) in slot.outputs.iter().zip(&outputs) {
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
    /// Play the result submitted `latency` quanta ago, or wait one more quantum for it.
    /// Returns `true` when a completed block was copied into `outputs`.
    fn collect(&mut self, outputs: &mut [&mut [&mut [f32]]]) -> bool {
        let Some(due) = self.frame.checked_sub(self.latency * Q as u64) else {
            return false;
        };
        while self.pending_len > 0 {
            let (sub_frame, slot_idx) = self.pending[self.pending_head];
            if sub_frame > due {
                return false;
            }
            let slot = &self.shared.slots[slot_idx];
            let state = slot.state.load(Ordering::Acquire);
            if sub_frame < due {
                if state == COMPLETE {
                    self.active = slot.keep_alive.load(Ordering::Relaxed);
                    slot.state.store(EMPTY, Ordering::Release);
                }
                self.pending_head = (self.pending_head + 1) % DEPTH;
                self.pending_len -= 1;
                continue;
            }
            return match state {
                COMPLETE => {
                    for (port, bus) in outputs.iter_mut().zip(&slot.outputs) {
                        for (channel, samples) in port.iter_mut().zip(bus.active()) {
                            samples.read(channel);
                        }
                    }
                    self.active = slot.keep_alive.load(Ordering::Relaxed);
                    slot.state.store(EMPTY, Ordering::Release);
                    self.pending_head = (self.pending_head + 1) % DEPTH;
                    self.pending_len -= 1;
                    true
                }
                SUBMITTED if self.latency + 1 < DEPTH as u64 => {
                    self.latency += 1;
                    false
                }
                _ => false,
            };
        }
        false
    }
}

impl WorkletProcessorBridge for LiveBridge {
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
        let Some(due) = self.frame.checked_sub(self.latency * Q as u64) else {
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
        let slot_idx = self.write_idx % DEPTH;
        let slot = &self.shared.slots[slot_idx];
        if self.pending_len == DEPTH || slot.state.load(Ordering::Acquire) == SUBMITTED {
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
        slot.frame.store(self.frame, Ordering::Relaxed);
        slot.state.store(SUBMITTED, Ordering::Release);
        let tail = (self.pending_head + self.pending_len) % DEPTH;
        self.pending[tail] = (self.frame, slot_idx);
        self.pending_len += 1;
        self.write_idx = self.write_idx.wrapping_add(1);
        self.worker.unpark();
        self.active
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Bridge = Box<dyn WorkletProcessorBridge>;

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
        let (mut bridge, mut endpoint) = pipeline(1, &[0], vec!["gain".into()], std::thread::current());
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
    fn false_clears_the_active_flag_and_the_processor_keeps_running() {
        let (mut bridge, mut endpoint) = pipeline(1, &[0], vec!["gain".into()], std::thread::current());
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
    fn collect_pending_drains_final_block_and_single_step_preserves_fifo_order() {
        let (mut bridge, mut endpoint) = pipeline(1, &[0], vec![], std::thread::current());
        // Submit stereo frame 0, then return false so live submission stops.
        bridge.set_current_frame(0);
        let (mut l0, mut r0) = ([0.0f32; Q], [0.0f32; Q]);
        bridge.process(&[&[&[1.0; Q], &[2.0; Q]]], &mut [&mut [&mut l0, &mut r0]], &[]);
        assert_eq!(endpoint.peek_next_frame(), Some(0));
        endpoint.set_single_step(true);
        endpoint.drain(|frame, inputs, outputs, _| {
            assert_eq!(frame, 0);
            outputs[0][0].copy_from_slice(inputs[0][0]);
            outputs[0][1].copy_from_slice(inputs[0][1]);
            false
        });
        assert_eq!(endpoint.peek_next_frame(), None);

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
