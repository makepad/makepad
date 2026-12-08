//! Single-packet handoff for a live worklet. Each side owns the packet until it
//! publishes the next state with release ordering. A late worker can finish its
//! quantum without making the mixer wait or letting stale output reach the graph.

use crate::{WorkletProcessorBridge, MAX_CHANNELS, RENDER_QUANTUM_FRAMES as Q};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread::Thread;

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
        Self {
            count: AtomicUsize::new(0),
            channels: (0..capacity).map(|_| Samples::new()).collect(),
        }
    }

    fn active(&self) -> &[Samples] {
        &self.channels[..self.count.load(Ordering::Relaxed)]
    }

    fn set_count(&self, channels: usize) {
        self.count.store(channels.min(self.channels.len()), Ordering::Relaxed);
    }
}

struct Parameter {
    name: String,
    len: AtomicUsize,
    values: Samples,
}

struct Packet {
    state: AtomicU8,
    frame: AtomicU64,
    mixer_closed: AtomicBool,
    endpoint_closed: AtomicBool,
    keep_alive: AtomicBool,
    inputs: Vec<Bus>,
    outputs: Vec<Bus>,
    parameters: Vec<Parameter>,
}

struct LiveBridge {
    packet: Arc<Packet>,
    worker: Thread,
    frame: u64,
    finished: bool,
}

/// Worker-side half of the single producer/consumer packet. The worker can
/// drive several endpoints from its own event loop.
pub struct WorkletEndpoint {
    packet: Arc<Packet>,
    inputs: Vec<Vec<Block>>,
    outputs: Vec<Vec<Block>>,
    parameters: Vec<Block>,
}

/// Allocate the PCM storage before attaching the bridge to the mixer. An
/// output with a dynamic channel count reserves room for the graph maximum.
pub fn pipeline(
    inputs: usize,
    output_channels: &[usize],
    parameter_names: Vec<String>,
    worker: Thread,
) -> (Box<dyn WorkletProcessorBridge>, WorkletEndpoint) {
    let packet = Arc::new(Packet {
        state: AtomicU8::new(EMPTY),
        frame: AtomicU64::new(0),
        mixer_closed: AtomicBool::new(false),
        endpoint_closed: AtomicBool::new(false),
        keep_alive: AtomicBool::new(true),
        inputs: (0..inputs).map(|_| Bus::new(MAX_CHANNELS)).collect(),
        outputs: output_channels.iter().map(|&n| Bus::new(
            if n == 0 { MAX_CHANNELS } else { n.min(MAX_CHANNELS) }
        )).collect(),
        parameters: parameter_names.into_iter().map(|name| Parameter {
            name, len: AtomicUsize::new(0), values: Samples::new(),
        }).collect(),
    });
    let endpoint = WorkletEndpoint {
        inputs: packet.inputs.iter().map(|bus| vec![[0.0; Q]; bus.channels.len()]).collect(),
        outputs: packet.outputs.iter().map(|bus| vec![[0.0; Q]; bus.channels.len()]).collect(),
        parameters: vec![[0.0; Q]; packet.parameters.len()],
        packet: packet.clone(),
    };
    (Box::new(LiveBridge { packet, worker, frame: 0, finished: false }), endpoint)
}

impl Drop for LiveBridge {
    fn drop(&mut self) {
        self.packet.mixer_closed.store(true, Ordering::Release);
        self.worker.unpark();
    }
}

impl Drop for WorkletEndpoint {
    fn drop(&mut self) {
        self.packet.endpoint_closed.store(true, Ordering::Release);
    }
}

impl WorkletEndpoint {
    pub fn closed(&self) -> bool {
        self.packet.mixer_closed.load(Ordering::Acquire)
    }

    /// Process one submitted quantum. Only one can be outstanding, so returning
    /// after publishing it also lets the worker service its other nodes.
    pub fn drain(
        &mut self,
        mut process: impl FnMut(u64, &[&[&[f32]]], &mut [&mut [&mut [f32]]], &[(&str, &[f32])]) -> bool,
    ) {
        let packet = &self.packet;
        if self.closed() || packet.state.load(Ordering::Acquire) != SUBMITTED {
            return;
        }
        let input_channels: Vec<Vec<&[f32]>> = packet.inputs.iter().zip(&mut self.inputs)
            .map(|(bus, scratch)| bus.active().iter().zip(scratch).map(|(samples, block)| {
                samples.read(block);
                block.as_slice()
            }).collect()).collect();
        let inputs: Vec<_> = input_channels.iter().map(Vec::as_slice).collect();
        let mut output_channels: Vec<Vec<&mut [f32]>> = packet.outputs.iter().zip(&mut self.outputs)
            .map(|(bus, scratch)| scratch[..bus.active().len()].iter_mut().map(|block| {
                block.fill(0.0);
                block.as_mut_slice()
            }).collect()).collect();
        let mut outputs: Vec<_> = output_channels.iter_mut().map(Vec::as_mut_slice).collect();
        let parameters: Vec<_> = packet.parameters.iter().zip(&mut self.parameters)
            .map(|(param, scratch)| {
                let values = &mut scratch[..param.len.load(Ordering::Relaxed)];
                param.values.read(values);
                (param.name.as_str(), &*values)
            }).collect();
        let keep_alive = process(packet.frame.load(Ordering::Relaxed), &inputs, &mut outputs, &parameters);
        for (bus, channels) in packet.outputs.iter().zip(outputs) {
            for (slot, block) in bus.active().iter().zip(channels) {
                slot.write(block);
            }
        }
        packet.keep_alive.store(keep_alive, Ordering::Relaxed);
        packet.state.store(COMPLETE, Ordering::Release);
    }
}

impl WorkletProcessorBridge for LiveBridge {
    fn set_current_frame(&mut self, frame: u64) {
        self.frame = frame;
    }

    fn process(
        &mut self,
        inputs: &[&[&[f32]]],
        outputs: &mut [&mut [&mut [f32]]],
        params: &[(&str, &[f32])],
    ) -> bool {
        for bus in outputs.iter_mut() {
            for channel in bus.iter_mut() {
                channel.fill(0.0);
            }
        }
        let packet = &self.packet;
        let state = packet.state.load(Ordering::Acquire);
        if state == COMPLETE && !self.finished {
            if packet.frame.load(Ordering::Relaxed).checked_add(Q as u64) == Some(self.frame) {
                for (port, bus) in outputs.iter_mut().zip(&packet.outputs) {
                    for (channel, source) in port.iter_mut().zip(bus.active()) {
                        source.read(channel);
                    }
                }
            }
            self.finished = !packet.keep_alive.load(Ordering::Relaxed);
        }
        if self.finished || packet.endpoint_closed.load(Ordering::Acquire) {
            return false;
        }
        if state == SUBMITTED {
            return true;
        }

        // At EMPTY or COMPLETE we own the packet. Its channel counts describe
        // this submission even if the topology changes before the result arrives.
        for (bus, channels) in packet.inputs.iter().zip(inputs) {
            bus.set_count(channels.len());
            for (slot, samples) in bus.active().iter().zip(channels.iter()) {
                slot.write(samples);
            }
        }
        for (bus, channels) in packet.outputs.iter().zip(outputs) {
            bus.set_count(channels.len());
        }
        for (param, &(name, samples)) in packet.parameters.iter().zip(params) {
            debug_assert_eq!(name, param.name);
            param.len.store(samples.len(), Ordering::Relaxed);
            param.values.write(samples);
        }
        packet.frame.store(self.frame, Ordering::Relaxed);
        packet.state.store(SUBMITTED, Ordering::Release);
        self.worker.unpark();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_quantum_latency_discards_a_late_result_and_preserves_final_output() {
        let (mut bridge, mut endpoint) =
            pipeline(1, &[0], vec!["gain".to_string()], std::thread::current());
        let mut render = |frame: u64, sample: f32, gain: &[f32]| {
            bridge.set_current_frame(frame);
            let mut result = [9.0; Q];
            let keep_alive = bridge.process(
                &[&[&[sample; Q]]],
                &mut [&mut [&mut result]],
                &[("gain", gain)],
            );
            (result, keep_alive)
        };
        let mut render_packet = |want_frame: u64, gain: &[f32], keep_alive: bool| {
            let mut ran = false;
            endpoint.drain(|frame, inputs, outputs, params| {
                assert_eq!(frame, want_frame);
                assert_eq!(params, &[("gain", gain)]);
                for (i, sample) in outputs[0][0].iter_mut().enumerate() {
                    *sample = inputs[0][0][i] * gain[i % gain.len()];
                }
                ran = true;
                keep_alive
            });
            assert!(ran, "worker should have a quantum");
        };

        // Make an a-rate change at the last frame to check the full packet copy.
        let mut gain = [0.25; Q];
        gain[Q - 1] = 0.75;
        assert_eq!(render(0, 1.0, &gain), ([0.0; Q], true));
        render_packet(0, &gain, true);
        assert_eq!(render(Q as u64, 2.0, &[1.0]), (gain, true));

        // The second packet stays worker-owned across a missed deadline.
        assert_eq!(render(2 * Q as u64, 3.0, &[1.0]), ([0.0; Q], true));
        render_packet(Q as u64, &[1.0], true);
        assert_eq!(render(3 * Q as u64, 4.0, &[0.5]), ([0.0; Q], true));
        render_packet(3 * Q as u64, &[0.5], false);
        assert_eq!(render(4 * Q as u64, 5.0, &[1.0]), ([2.0; Q], false));
        assert_eq!(render(5 * Q as u64, 6.0, &[1.0]), ([0.0; Q], false));

        drop(bridge);
        assert!(endpoint.closed());
        endpoint.drain(|_, _, _, _| panic!("closed endpoint called its processor"));
    }
}
