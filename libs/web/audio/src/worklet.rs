//! Render-thread boundary for user-defined Web Audio processors.

use crate::{
    AudioBus, AudioError, AudioParamState, AutomationRate, MAX_CHANNELS, RENDER_QUANTUM_FRAMES,
};
use std::sync::Arc;

/// One call per render quantum, with planar channel slices grouped by port.
/// An input with no actively processing connection has no channels. Output channels start at zero.
/// A parameter that is constant over the quantum has one value. The return value is the node's
/// active source flag: false stops the calls once no input is actively processing either.
pub trait WorkletProcessorBridge: Send {
    fn set_current_frame(&mut self, _frame: u64) {}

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
    values: [f32; RENDER_QUANTUM_FRAMES],
    len: usize,
}

pub struct WorkletNodeState {
    pub(crate) number_of_inputs: usize,
    pub(crate) output_channels: Vec<usize>,
    /// The active source flag: what the processor's last call returned.
    pub(crate) active: bool,
    parameters: Vec<Parameter>,
    processor: Option<Box<dyn WorkletProcessorBridge>>,
}

impl WorkletNodeState {
    pub(crate) fn new(
        number_of_inputs: usize,
        output_channels: Vec<usize>,
        parameters: Vec<WorkletParameter>,
        processor: Box<dyn WorkletProcessorBridge>,
        max_events: usize,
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
            states.push(Parameter {
                name,
                state: AudioParamState::new(
                    default_value,
                    min_value,
                    max_value,
                    automation_rate,
                    false,
                    max_events,
                ),
                values: [0.0; RENDER_QUANTUM_FRAMES],
                len: RENDER_QUANTUM_FRAMES,
            });
        }
        Ok(Self {
            number_of_inputs,
            output_channels,
            active: true,
            parameters: states,
            processor: Some(processor),
        })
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

    /// Render one quantum; answers whether the node is actively processing in it: its processor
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
        retire_curve: &mut impl FnMut(Arc<[f32]>),
    ) -> bool {
        let Some(processor) = self.processor.as_mut() else {
            for (bus, &width) in outputs.iter_mut().zip(&self.output_channels) {
                bus.silence(if width == 0 { inputs[0].channels() } else { width });
            }
            return false;
        };
        let any_input = input_active.iter().any(|&a| a);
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
            let constant = param.state.compute_quantum(
                frame,
                sample_rate,
                has_modulation[index].then_some(&modulation[index]),
                &mut param.values,
                retire_curve,
            );
            param.len = if constant { 1 } else { RENDER_QUANTUM_FRAMES };
        }
        processor.set_current_frame(frame);
        self.active = with_slots(self.parameters.len(), |params: &mut [(&str, &[f32])]| {
            for (slot, param) in params.iter_mut().zip(&self.parameters) {
                *slot = (&param.name, &param.values[..param.len]);
            }
            with_inputs(inputs, input_active, |input_views| {
                with_outputs(outputs, |output_views| {
                    processor.process(input_views, output_views, params)
                })
            })
        });
        true
    }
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

fn with_inputs(
    inputs: &[AudioBus],
    input_active: &[bool],
    visit: impl FnOnce(&[&[&[f32]]]) -> bool,
) -> bool {
    let widths = inputs
        .iter()
        .zip(input_active)
        .map(|(bus, &active)| if active { bus.channels() } else { 0 });
    let count = widths.clone().sum();
    with_slots(count, |channels: &mut [&[f32]]| {
        with_slots(inputs.len(), |ports: &mut [&[&[f32]]]| {
            let mut remaining = channels;
            for ((port, bus), width) in ports.iter_mut().zip(inputs).zip(widths) {
                let (planes, rest) = remaining.split_at_mut(width);
                remaining = rest;
                for (index, slot) in planes.iter_mut().enumerate() {
                    *slot = bus.channel(index);
                }
                *port = planes;
            }
            visit(ports)
        })
    })
}

fn with_outputs(
    outputs: &mut [AudioBus],
    visit: impl FnOnce(&mut [&mut [&mut [f32]]]) -> bool,
) -> bool {
    let count = outputs.iter().map(AudioBus::channels).sum();
    with_slots(count, |channels: &mut [&mut [f32]]| {
        with_slots(outputs.len(), |ports: &mut [&mut [&mut [f32]]]| {
            let mut remaining = channels;
            for (port, bus) in ports.iter_mut().zip(outputs) {
                let (planes, rest) = remaining.split_at_mut(bus.channels());
                remaining = rest;
                for (slot, plane) in planes.iter_mut().zip(bus.active_planes_mut()) {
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
