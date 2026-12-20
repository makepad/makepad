#![forbid(unsafe_code)]

//! What the most recent render and compute pass of a backend's devices bound, kept for
//! diagnostics and tests (`HalGpuBackend::last_render_pass`, `last_compute_pass`). One record
//! per pass, written once when the pass is prepared.

use std::sync::{Arc, Mutex};

use makepad_hal::types::Id as HalId;

use crate::compute_pass::ComputeSegment;
use crate::pipeline::PreparedPass;

/// The last render pass: its sampling, attachments and the HAL resources of its last draw.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RenderPassProbe {
    /// Samples per pixel the pass asked the HAL for.
    pub samples: u32,
    /// HAL colour attachments used for the pass.
    pub color: Vec<HalId>,
    /// Per colour attachment: rendered multisampled and resolved into its resolve target.
    pub resolved: Vec<bool>,
    /// Resolve copies for attachments that also keep their samples with Store.
    pub msaa_store_copies: u32,
    pub draws: u32,
    /// The last draw's uniform buffers (`Draw.ubufs` then `DrawExt.ubufs_extra`).
    pub ubufs: Vec<HalId>,
    pub storage: Vec<HalId>,
    pub textures: Vec<HalId>,
    pub inline_uniforms: Vec<(u32, Vec<u8>)>,
}

impl RenderPassProbe {
    pub fn record_last_draw(&mut self, prepared: &mut PreparedPass<'_>) {
        self.draws = prepared.draws.len() as u32;
        if let Some(d) = prepared.draws.last() {
            let data = &mut prepared.bindings;
            self.ubufs = d.binds.ubufs.to_vec();
            self.storage = data.storage[d.binds.storage.clone()].to_vec();
            self.textures = data.textures[d.binds.textures.clone()].to_vec();
            self.inline_uniforms = d.inline_uniforms(data).iter().map(|(slot, b)| (*slot, b.to_vec())).collect();
        }
    }
}

/// The last compute pass: its dispatch count, the HAL compute passes it ran as, and the HAL
/// resources of its last dispatch.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ComputePassProbe {
    pub dispatches: u32,
    pub segments: u32,
    pub buffers: Vec<HalId>,
    pub textures: Vec<HalId>,
    pub sampled: Vec<HalId>,
    pub params: Vec<u8>,
}

impl ComputePassProbe {
    pub fn of(segments: &[ComputeSegment]) -> Self {
        let dispatches = segments.iter().map(|s| s.dispatches.len() as u32).sum();
        let mut p = Self { dispatches, segments: segments.len() as u32, ..Default::default() };
        if let Some(d) = segments.last().and_then(|s| s.dispatches.last()) {
            p.buffers = d.buffers.clone();
            p.textures = d.textures.clone();
            p.sampled = d.sampled.clone();
            p.params = d.params.clone();
        }
        p
    }
}

#[derive(Default)]
pub struct PassProbes {
    pub render: Option<RenderPassProbe>,
    pub compute: Option<ComputePassProbe>,
}

pub type SharedProbes = Arc<Mutex<PassProbes>>;

pub fn with_probes<T>(probes: &SharedProbes, f: impl FnOnce(&mut PassProbes) -> T) -> T {
    f(&mut probes.lock().unwrap_or_else(|e| e.into_inner()))
}
