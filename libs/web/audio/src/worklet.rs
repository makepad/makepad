//! Render-thread boundary for user-defined Web Audio processors.

use crate::param::CurveSink;
use crate::{
    AudioBus, AudioError, AudioParamState, AutomationRate, MAX_CHANNELS, RENDER_QUANTUM_FRAMES,
};

/// One call per render quantum, with planar channel slices grouped by port.
/// An input with no actively processing connection has no channels. Output channels start at zero.
/// A parameter that is constant over the quantum has one value. The return value is the node's
/// active source flag: false stops the calls once no input is actively processing either.
pub trait WorkletProcessorBridge: Send {
    fn set_current_frame(&mut self, _frame: u64) {}

    fn live_pipeline(&mut self) -> Option<&mut crate::worklet_pipeline::LiveBridge> {
        None
    }

    fn has_pending_output(&self) -> bool {
        false
    }

    fn due_output_channels(&self, _port: usize) -> usize {
        0
    }

    fn collect_pending(&mut self, _outputs: &mut [&mut [&mut [f32]]]) -> bool {
        false
    }

    fn process(
        &mut self,
        inputs: &[&[&[f32]]],
        outputs: &mut [&mut [&mut [f32]]],
        params: &[(&str, &[f32])],
    ) -> bool;
}

#[derive(Clone, Debug)]
pub struct WorkletParameter {
    pub name: String,
    pub default_value: f32,
    pub min_value: f32,
    pub max_value: f32,
    pub automation_rate: AutomationRate,
}

struct Parameter {
    name: String,
    state: AudioParamState,
    /// One quantum of values.
    values: Vec<f32>,
    len: usize,
    source: Option<(usize, u8)>,
}

pub struct WorkletNodeState {
    pub(crate) number_of_inputs: usize,
    pub(crate) output_channels: Vec<usize>,
    /// The active source flag: what the processor's last call returned.
    pub(crate) active: bool,
    parameters: Vec<Parameter>,
    processor: Option<Box<dyn WorkletProcessorBridge>>,
    // The rank is unique within this worker and graph quantum.
    position: Option<(std::thread::ThreadId, u64, usize)>,
    /// Present when a quantum spans several render blocks.
    reblock: Option<Box<Reblock>>,
}

/// Collects a quantum of input over its blocks and plays a quantum of output the same way. The
/// processor runs at the start of each quantum, so inputs reach it one quantum late.
struct Reblock {
    inputs: Vec<Planes>,
    input_active: Vec<bool>,
    /// At the quantum boundary, consume these sums before collecting the next block.
    modulation: Vec<(bool, Vec<f32>)>,
    outputs: Vec<Planes>,
}

/// A port's sample planes for one quantum.
struct Planes {
    width: usize,
    data: Vec<Vec<f32>>,
}

impl Planes {
    /// Storage for the most channels the port can have: none is added while rendering.
    fn new(capacity: usize, frames: usize) -> Self {
        Self { width: 0, data: (0..capacity).map(|_| vec![0.0; frames]).collect() }
    }

    /// Change the active width, zeroing planes that become active.
    fn widen(&mut self, width: usize) {
        for plane in self.data.iter_mut().take(width).skip(self.width) {
            plane.fill(0.0);
        }
        self.width = width;
    }
}

trait Port {
    fn width(&self) -> usize;
    fn plane(&self, index: usize) -> &[f32];
    fn planes_mut(&mut self) -> impl Iterator<Item = &mut [f32]>;
}

impl Port for AudioBus {
    fn width(&self) -> usize {
        self.channels()
    }

    fn plane(&self, index: usize) -> &[f32] {
        self.channel(index)
    }

    fn planes_mut(&mut self) -> impl Iterator<Item = &mut [f32]> {
        let frames = self.frames();
        self.active_planes_mut().iter_mut().map(move |plane| &mut plane[..frames])
    }
}

impl Port for Planes {
    fn width(&self) -> usize {
        self.width
    }

    fn plane(&self, index: usize) -> &[f32] {
        &self.data[index]
    }

    fn planes_mut(&mut self) -> impl Iterator<Item = &mut [f32]> {
        self.data.iter_mut().take(self.width).map(Vec::as_mut_slice)
    }
}

impl WorkletNodeState {
    pub(crate) fn new(
        number_of_inputs: usize,
        output_channels: Vec<usize>,
        parameters: Vec<WorkletParameter>,
        processor: Box<dyn WorkletProcessorBridge>,
        max_events: usize,
        quantum: usize,
    ) -> Result<Self, AudioError> {
        // The graph and JS connection API address ports and parameters by u8.
        if (number_of_inputs == 0 && output_channels.is_empty())
            || number_of_inputs > u8::MAX as usize
            || output_channels.len() > u8::MAX as usize
        {
            return Err(AudioError::NotSupported(
                "invalid worklet port counts".into(),
            ));
        }
        let computed_width = number_of_inputs == 1 && output_channels.as_slice() == [0];
        if !computed_width
            && output_channels
                .iter()
                .any(|c| !(1..=MAX_CHANNELS).contains(c))
        {
            return Err(AudioError::NotSupported(
                "invalid worklet output channel count".into(),
            ));
        }
        if parameters.len() > u8::MAX as usize + 1 {
            return Err(AudioError::NotSupported(
                "too many worklet parameters".into(),
            ));
        }
        let mut states = Vec::<Parameter>::with_capacity(parameters.len());
        for descriptor in parameters {
            let WorkletParameter {
                name,
                default_value,
                min_value,
                max_value,
                automation_rate,
            } = descriptor;
            if !min_value.is_finite()
                || !max_value.is_finite()
                || !(min_value..=max_value).contains(&default_value)
                || states.iter().any(|p| p.name == name)
            {
                return Err(AudioError::NotSupported(
                    "invalid worklet parameter descriptor".into(),
                ));
            }
            let mut state = AudioParamState::new(
                default_value,
                min_value,
                max_value,
                automation_rate,
                false,
                max_events,
            );
            state.set_quantum(quantum);
            states.push(Parameter { name, state, values: vec![0.0; quantum], len: quantum, source: None });
        }
        let reblock = (quantum > RENDER_QUANTUM_FRAMES).then(|| {
            let capacity = |channels: usize| if channels == 0 { MAX_CHANNELS } else { channels };
            Box::new(Reblock {
                inputs: (0..number_of_inputs).map(|_| Planes::new(MAX_CHANNELS, quantum)).collect(),
                input_active: vec![false; number_of_inputs],
                modulation: states.iter().map(|_| (false, vec![0.0; quantum])).collect(),
                outputs: output_channels.iter().map(|&n| Planes::new(capacity(n), quantum)).collect(),
            })
        });
        Ok(Self {
            number_of_inputs,
            output_channels,
            active: true,
            parameters: states,
            processor: Some(processor),
            position: None,
            reblock,
        })
    }

    pub(crate) fn begin_block(&mut self, frame: u64, rank: usize) {
        if self.reblock.is_some() { return; }
        if let Some(pipe) = self.processor.as_mut().and_then(|p| p.live_pipeline()) {
            self.position = Some((pipe.begin_block(rank), frame, rank));
            for param in &mut self.parameters {
                param.source = None;
            }
        }
    }

    // Only a single direct edge bypasses the mixer. Fan-in, offline processors and
    // multi-block render quanta retain their normal speaker mix on the graph.
    pub(crate) fn param_input(&mut self, index: usize, first: bool, source: &crate::NodeKind, port: u8) {
        let Some((worker, frame, rank)) = self.position else { return };
        self.parameters[index].source = match source {
            crate::NodeKind::Worklet(w) if first => w.position.and_then(|(thread, at, order)| {
                (worker == thread && frame == at && order < rank).then_some((order, port))
            }),
            _ => None,
        };
    }

    pub(crate) fn finish_offline(&mut self) {
        self.active = false;
        self.processor.take();
    }

    pub(crate) fn is_callable(&self) -> bool {
        self.processor.is_some()
    }

    pub(crate) fn num_params(&self) -> usize {
        self.parameters.len()
    }

    pub(crate) fn param_mut(&mut self, index: usize) -> Option<&mut AudioParamState> {
        self.parameters.get_mut(index).map(|p| &mut p.state)
    }

    /// Render one block; answers whether the node is actively processing in it: its processor
    /// still exists and either its active source flag is set or one of its inputs is active.
    pub(crate) fn process(
        &mut self,
        frame: u64,
        sample_rate: f32,
        inputs: &[AudioBus],
        input_active: &[bool],
        outputs: &mut [AudioBus],
        has_modulation: &[bool],
        modulation: &[[f32; RENDER_QUANTUM_FRAMES]],
        retire_curve: &mut impl CurveSink,
    ) -> bool {
        if self.processor.is_none() {
            for (bus, &width) in outputs.iter_mut().zip(&self.output_channels) {
                bus.silence(if width == 0 { inputs[0].channels() } else { width });
            }
            return false;
        }
        if let Some(mut reblock) = self.reblock.take() {
            let active = self.process_reblocked(&mut reblock, frame, sample_rate, inputs, input_active, outputs, has_modulation, modulation, retire_curve);
            self.reblock = Some(reblock);
            return active;
        }
        let Some(processor) = self.processor.as_mut() else { return false };
        let any_input = input_active.iter().any(|&a| a);
        let frames = outputs.first().map_or_else(|| inputs.first().map_or(RENDER_QUANTUM_FRAMES, AudioBus::frames), AudioBus::frames);
        for (port, (bus, &width)) in outputs.iter_mut().zip(&self.output_channels).enumerate() {
            let w = if width == 0 {
                inputs[0].channels().max(processor.due_output_channels(port))
            } else {
                width
            };
            bus.silence(w);
        }
        if !self.active && !any_input {
            if processor.has_pending_output() {
                processor.set_current_frame(frame);
                return with_outputs(outputs, |output_views| processor.collect_pending(output_views));
            }
            return false;
        }
        for (index, param) in self.parameters.iter_mut().enumerate() {
            if let Some((rank, port)) = param.source {
                if let Some(pipe) = processor.live_pipeline() {
                    pipe.route(index, rank, port, &param.state);
                    param.len = param.state.intrinsic_quantum(
                        frame, sample_rate, &mut param.values[..frames], retire_curve,
                    );
                    continue;
                }
            }
            let constant = param.state.compute_quantum(
                frame,
                sample_rate,
                has_modulation[index].then(|| &modulation[index][..frames]),
                &mut param.values[..frames],
                retire_curve,
            );
            param.len = if constant { 1 } else { frames };
        }
        self.active = call_processor(
            processor.as_mut(), frame, &self.parameters, inputs, input_active, outputs,
        );
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn process_reblocked(
        &mut self,
        reblock: &mut Reblock,
        frame: u64,
        sample_rate: f32,
        inputs: &[AudioBus],
        input_active: &[bool],
        outputs: &mut [AudioBus],
        has_modulation: &[bool],
        modulation: &[[f32; RENDER_QUANTUM_FRAMES]],
        retire_curve: &mut impl CurveSink,
    ) -> bool {
        let Some(processor) = self.processor.as_mut() else { return false };
        let quantum = self.parameters.first().map_or_else(
            || reblock.inputs.first().or(reblock.outputs.first()).map_or(1, |p| p.data[0].len()),
            |p| p.values.len(),
        );
        let offset = (frame % quantum as u64) as usize;
        let start = frame - offset as u64;
        if offset == 0 {
            for (port, (planes, &width)) in reblock.outputs.iter_mut().zip(&self.output_channels).enumerate() {
                let w = if width == 0 {
                    reblock.inputs[0].width.max(1).max(processor.due_output_channels(port))
                } else {
                    width
                };
                planes.width = 0;
                planes.widen(w);
            }
            let Reblock { inputs, input_active, modulation: previous, outputs } = reblock;
            if self.active || input_active.iter().any(|&a| a) {
                for (index, param) in self.parameters.iter_mut().enumerate() {
                    let (modulated, values) = &previous[index];
                    let constant = param.state.compute_quantum(
                        start,
                        sample_rate,
                        modulated.then_some(&values[..]),
                        &mut param.values,
                        retire_curve,
                    );
                    param.len = if constant { 1 } else { quantum };
                }
                self.active = call_processor(
                    processor.as_mut(), start, &self.parameters, inputs, input_active, outputs,
                );
            } else if processor.has_pending_output() {
                processor.set_current_frame(start);
                with_outputs(outputs, |output_views| processor.collect_pending(output_views));
            }
            reblock.input_active.fill(false);
            for planes in &mut reblock.inputs {
                planes.width = 0;
            }
            for (modulated, values) in previous {
                *modulated = false;
                values.fill(0.0);
            }
        }
        for (bus, planes) in outputs.iter_mut().zip(&reblock.outputs) {
            bus.silence(planes.width);
            let frames = bus.frames();
            for (c, plane) in planes.data.iter().take(planes.width).enumerate() {
                bus.channel_mut(c).copy_from_slice(&plane[offset..offset + frames]);
            }
        }
        for ((planes, was_active), (bus, &active)) in
            reblock.inputs.iter_mut().zip(&mut reblock.input_active).zip(inputs.iter().zip(input_active))
        {
            if !active {
                continue;
            }
            *was_active = true;
            if bus.channels() > planes.width {
                planes.widen(bus.channels());
            }
            for (c, plane) in planes.data.iter_mut().take(bus.channels()).enumerate() {
                plane[offset..offset + bus.frames()].copy_from_slice(bus.channel(c));
            }
        }
        for (index, (modulated, values)) in reblock.modulation.iter_mut().enumerate() {
            if has_modulation[index] {
                *modulated = true;
                let frames = inputs.first().or(outputs.first()).map_or(RENDER_QUANTUM_FRAMES, AudioBus::frames);
                values[offset..offset + frames].copy_from_slice(&modulation[index][..frames]);
            }
        }
        self.active || input_active.iter().any(|&a| a)
    }
}

fn call_processor<P: Port>(
    processor: &mut dyn WorkletProcessorBridge,
    frame: u64,
    parameters: &[Parameter],
    inputs: &[P],
    input_active: &[bool],
    outputs: &mut [P],
) -> bool {
    processor.set_current_frame(frame);
    with_slots(parameters.len(), |params: &mut [(&str, &[f32])]| {
        for (slot, param) in params.iter_mut().zip(parameters) {
            *slot = (&param.name, &param.values[..param.len]);
        }
        with_inputs(inputs, input_active, |input_views| {
            with_outputs(outputs, |output_views| processor.process(input_views, output_views, params))
        })
    })
}

// Borrowed slices cannot live in the node across callbacks. Allocate their descriptors
// on the stack, sized in tiers so a mono node pays for only a handful of references.
// Sample storage stays in the graph's preallocated AudioBus and parameter buffers.
fn with_slots<T: Default>(count: usize, visit: impl FnOnce(&mut [T]) -> bool) -> bool {
    #[inline(never)]
    fn on_stack<T: Default, const N: usize>(
        count: usize,
        visit: impl FnOnce(&mut [T]) -> bool,
    ) -> bool {
        let mut slots: [T; N] = std::array::from_fn(|_| T::default());
        visit(&mut slots[..count])
    }
    const MAX_PLANES: usize = u8::MAX as usize * MAX_CHANNELS;
    match count {
        0 => visit(&mut []),
        1..=4 => on_stack::<T, 4>(count, visit),
        5..=32 => on_stack::<T, 32>(count, visit),
        33..=256 => on_stack::<T, 256>(count, visit),
        257..=1024 => on_stack::<T, 1024>(count, visit),
        _ => on_stack::<T, MAX_PLANES>(count, visit),
    }
}

fn with_inputs<P: Port>(
    inputs: &[P],
    input_active: &[bool],
    visit: impl FnOnce(&[&[&[f32]]]) -> bool,
) -> bool {
    let widths = inputs
        .iter()
        .zip(input_active)
        .map(|(port, &active)| if active { port.width() } else { 0 });
    let count = widths.clone().sum();
    with_slots(count, |channels: &mut [&[f32]]| {
        with_slots(inputs.len(), |ports: &mut [&[&[f32]]]| {
            let mut remaining = channels;
            for ((port, input), width) in ports.iter_mut().zip(inputs).zip(widths) {
                let (planes, rest) = remaining.split_at_mut(width);
                remaining = rest;
                for (index, slot) in planes.iter_mut().enumerate() {
                    *slot = input.plane(index);
                }
                *port = planes;
            }
            visit(ports)
        })
    })
}

fn with_outputs<P: Port>(
    outputs: &mut [P],
    visit: impl FnOnce(&mut [&mut [&mut [f32]]]) -> bool,
) -> bool {
    let count = outputs.iter().map(Port::width).sum();
    with_slots(count, |channels: &mut [&mut [f32]]| {
        with_slots(outputs.len(), |ports: &mut [&mut [&mut [f32]]]| {
            let mut remaining = channels;
            for (port, output) in ports.iter_mut().zip(outputs) {
                let (planes, rest) = remaining.split_at_mut(output.width());
                remaining = rest;
                for (slot, plane) in planes.iter_mut().zip(output.planes_mut()) {
                    *slot = plane;
                }
                *port = planes;
            }
            visit(ports)
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AudioGraph, AudioLimits, EdgeTarget, GraphEdge, NodeId, NodeKind, NodeSpec, ParamIndex,
    };

    #[test]
    fn multi_block_worklet_consumes_the_previous_quantum_of_modulation_once() {
        struct Echo;
        impl WorkletProcessorBridge for Echo {
            fn process(
                &mut self,
                _: &[&[&[f32]]],
                outputs: &mut [&mut [&mut [f32]]],
                params: &[(&str, &[f32])],
            ) -> bool {
                match params[0].1 {
                    [value] => outputs[0][0].fill(*value),
                    values => outputs[0][0].copy_from_slice(values),
                }
                true
            }
        }

        let param = WorkletParameter {
            name: "value".into(), default_value: 0.0, min_value: 0.0, max_value: 1.0,
            automation_rate: AutomationRate::ARate,
        };
        let mut node = WorkletNodeState::new(0, vec![1], vec![param], Box::new(Echo), 8, 192).unwrap();
        let mut outputs = [AudioBus::new(1, 1)];
        for (frame, input, expected) in [
            (0, 0.25, 0.0), (128, 0.5, 0.0),
            (192, 0.0, 0.25), (320, 0.0, 0.5),
            (384, 0.0, 0.0), (512, 0.0, 0.0),
        ] {
            outputs[0].set_frames(if frame % 192 == 0 { 128 } else { 64 });
            node.process(
                frame, 48_000.0, &[], &[], &mut outputs, &[frame < 192],
                &[[input; RENDER_QUANTUM_FRAMES]], &mut drop,
            );
            assert!(outputs[0].channel(0).iter().all(|&sample| sample == expected));
        }
    }

    struct ModulatedGain {
        frame: u64,
    }

    impl WorkletProcessorBridge for ModulatedGain {
        fn set_current_frame(&mut self, frame: u64) {
            self.frame = frame;
        }

        fn process(
            &mut self,
            inputs: &[&[&[f32]]],
            outputs: &mut [&mut [&mut [f32]]],
            params: &[(&str, &[f32])],
        ) -> bool {
            assert!(
                matches!(self.frame, 0 | 128),
                "processor called while the node was not actively processing"
            );
            assert_eq!(inputs.len(), 2);
            assert!(
                inputs[0].is_empty(),
                "unconnected input must have no channels"
            );
            assert_eq!(inputs[1].len(), 1);
            assert_eq!(outputs.len(), 2);
            assert_eq!(outputs[0].len(), 1);
            assert_eq!(outputs[1].len(), 2);
            assert_eq!(params[0].0, "gain");
            assert_eq!(params[0].1.len(), RENDER_QUANTUM_FRAMES);
            assert_eq!(params[1], ("bias", &[0.25][..]));
            for (i, &gain) in params[0].1.iter().enumerate() {
                outputs[1][0][i] = inputs[1][0][i] * gain;
                outputs[1][1][i] += params[1].1[0];
            }
            outputs[1][1][0] = f32::NAN;
            self.frame == 0
        }
    }

    #[test]
    fn worklet_routes_ports_renders_automation_and_follows_active_inputs() {
        let sample_rate = 48_000.0;
        let mut graph = AudioGraph::new(sample_rate, 2, AudioLimits::default(), None, None);
        let source = graph.add_node(NodeSpec::ConstantSource).unwrap();
        let NodeKind::ConstantSource(state) = &mut graph.node_mut(source).unwrap().kind else {
            unreachable!()
        };
        state.start(0.0).unwrap();
        // The processor returns false at frame 128; its input stays active until frame 256.
        state.stop(256.0 / sample_rate as f64).unwrap();
        let descriptor = |name: &str, default_value, automation_rate| WorkletParameter {
            name: name.into(),
            default_value,
            min_value: 0.0,
            max_value: 2.0,
            automation_rate,
        };
        let node = graph
            .add_node(NodeSpec::Worklet {
                number_of_inputs: 2,
                output_channels: vec![1, 2],
                parameters: vec![
                    descriptor("gain", 0.0, AutomationRate::ARate),
                    descriptor("bias", 0.25, AutomationRate::KRate),
                ],
                processor: Box::new(ModulatedGain { frame: u64::MAX }),
            })
            .unwrap();
        let gain = graph
            .node_mut(node)
            .unwrap()
            .kind
            .param_mut(ParamIndex(0))
            .unwrap();
        gain.set_value_at_time(0.0, 0.0).unwrap();
        gain.linear_ramp_to_value_at_time(1.0, 128.0 / sample_rate as f64, 0.0)
            .unwrap();
        graph
            .connect(GraphEdge {
                src_node: source,
                src_output: 0,
                target: EdgeTarget::NodeInput { node, input: 1 },
            })
            .unwrap();
        graph
            .connect(GraphEdge {
                src_node: source,
                src_output: 0,
                target: EdgeTarget::Param {
                    node,
                    param: ParamIndex(0),
                },
            })
            .unwrap();
        graph
            .connect(GraphEdge {
                src_node: node,
                src_output: 1,
                target: EdgeTarget::NodeInput {
                    node: NodeId::DESTINATION,
                    input: 0,
                },
            })
            .unwrap();

        let mut left = [0.0; RENDER_QUANTUM_FRAMES];
        let mut right = [0.0; RENDER_QUANTUM_FRAMES];
        for block in 0..3 {
            graph.render_quantum_stereo(&mut left, &mut right);
            for i in 0..RENDER_QUANTUM_FRAMES {
                let expected_gain = match block {
                    0 => 1.0 + i as f32 / 128.0,
                    1 => 2.0,
                    _ => 0.0,
                };
                assert_eq!(left[i], expected_gain, "gain at block {block} frame {i}");
                if block < 2 && i == 0 {
                    // W3C: NaN flows between nodes; only the device output sanitizes it.
                    assert!(right[i].is_nan(), "NaN reaches the destination at block {block}");
                    continue;
                }
                let expected_bias = if block < 2 { 0.25 } else { 0.0 };
                assert_eq!(right[i], expected_bias, "bias at block {block} frame {i}");
            }
        }
    }
}
