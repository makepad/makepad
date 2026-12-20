#![forbid(unsafe_code)]

//! The index and vertex buffers a render pass or bundle draws from, checked against what the
//! set pipeline reads (WebGPU "valid to draw").

use std::sync::Arc;

use makepad_web_types::{GpuIndexFormat, GpuPrimitiveTopology, GpuVertexBufferLayout, GpuVertexStepMode};

/// What a render pipeline reads its draws from.
pub(crate) struct PipelineInputs {
    /// A strip topology's `stripIndexFormat`; an indexed draw needs an index buffer of it.
    strip: Option<Option<GpuIndexFormat>>,
    buffers: Vec<VertexInput>,
}

struct VertexInput {
    slot: usize,
    instanced: bool,
    stride: u64,
    /// The end of the last attribute, from the start of an element.
    last_stride: u64,
}

impl PipelineInputs {
    pub fn new(topology: GpuPrimitiveTopology, strip_index_format: Option<GpuIndexFormat>, buffers: &[GpuVertexBufferLayout]) -> Self {
        let strip = matches!(topology, GpuPrimitiveTopology::LineStrip | GpuPrimitiveTopology::TriangleStrip);
        Self {
            strip: strip.then_some(strip_index_format),
            buffers: buffers.iter().enumerate().filter_map(|(slot, b)| {
                let last_stride = b.attributes.iter().map(|a| a.offset + u64::from(a.format.byte_size())).max()?;
                Some(VertexInput { slot, instanced: b.step_mode != GpuVertexStepMode::Vertex, stride: b.array_stride, last_stride })
            }).collect(),
        }
    }
}

/// How far a draw reads: the ends (first + count) of its vertices or indices, and its instances.
/// The GPU alone knows an indirect draw's.
#[derive(Clone, Copy)]
pub(crate) enum DrawReach {
    Vertices { vertices: u64, instances: u64 },
    Indices { indices: u64, instances: u64 },
    Indirect { indexed: bool },
}

impl DrawReach {
    pub fn vertices(first: u32, count: u32, first_instance: u32, instances: u32) -> Self {
        Self::Vertices { vertices: u64::from(first) + u64::from(count), instances: u64::from(first_instance) + u64::from(instances) }
    }

    pub fn indices(first: u32, count: u32, first_instance: u32, instances: u32) -> Self {
        Self::Indices { indices: u64::from(first) + u64::from(count), instances: u64::from(first_instance) + u64::from(instances) }
    }
}

pub(crate) fn index_bytes(format: GpuIndexFormat) -> u64 {
    match format { GpuIndexFormat::Uint16 => 2, GpuIndexFormat::Uint32 => 4 }
}

#[derive(Default)]
pub(crate) struct DrawInputs {
    pipeline: Option<Arc<PipelineInputs>>,
    /// The bound index buffer's format and byte size.
    index: Option<(GpuIndexFormat, u64)>,
    /// The bound byte size by vertex buffer slot.
    vertex: Vec<Option<u64>>,
}

impl DrawInputs {
    pub fn set_pipeline(&mut self, inputs: &Arc<PipelineInputs>) {
        self.pipeline = Some(inputs.clone());
    }

    pub fn set_index(&mut self, format: GpuIndexFormat, size: u64) {
        self.index = Some((format, size));
    }

    /// `slot` is below the device's `maxVertexBuffers`.
    pub fn set_vertex(&mut self, slot: u32, size: Option<u64>) {
        let slot = slot as usize;
        if self.vertex.len() <= slot { self.vertex.resize(slot + 1, None); }
        self.vertex[slot] = size;
    }

    pub fn check(&self, reach: DrawReach) -> Result<(), String> {
        let Some(pipeline) = &self.pipeline else { return Err("A pipeline must be set before drawing".into()) };
        if matches!(reach, DrawReach::Indices { .. } | DrawReach::Indirect { indexed: true }) {
            let Some((format, size)) = self.index else { return Err("An indexed draw needs an index buffer set".into()) };
            if pipeline.strip.is_some_and(|strip| strip != Some(format)) {
                return Err("The index buffer's format is not the strip pipeline's stripIndexFormat".into());
            }
            if let DrawReach::Indices { indices, .. } = reach {
                let held = size / index_bytes(format);
                if indices > held {
                    return Err(format!("The draw reads {indices} indices, the bound index buffer holds {held}"));
                }
            }
        }
        for b in &pipeline.buffers {
            let Some(size) = self.vertex.get(b.slot).copied().flatten() else {
                return Err(format!("The pipeline reads vertex buffer {}, which is not set", b.slot));
            };
            let elements = match reach {
                DrawReach::Vertices { instances, .. } | DrawReach::Indices { instances, .. } if b.instanced => instances,
                DrawReach::Vertices { vertices, .. } => vertices,
                DrawReach::Indices { .. } | DrawReach::Indirect { .. } => 0,
            };
            let needed = elements.checked_sub(1).map_or(0, |n| u128::from(n) * u128::from(b.stride) + u128::from(b.last_stride));
            if needed > u128::from(size) {
                return Err(format!("The draw reads {needed} bytes of vertex buffer {}, {size} are bound", b.slot));
            }
        }
        Ok(())
    }
}
