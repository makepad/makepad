#![forbid(unsafe_code)]

//! A compute pass's dispatches, run as one or more HAL compute passes (segments). A buffer
//! range bound through a view buffer is copied into the view before the segment that reads it
//! and copied back after the segment that writes it. A dispatch that touches what an earlier
//! dispatch of the segment wrote by another route ([`PassViews::conflicts`]) starts a new
//! segment, so its views see the earlier writes and copy-backs land in command order. Every
//! dispatch is validated before the first segment is submitted.

use std::collections::HashMap;

use makepad_hal::types::Id as HalId;
use makepad_web_types::{
    GpuBufferId, GpuBufferUsage, GpuComputePassCmd, GpuComputePipelineId, GpuError, GpuLimits,
    GpuResourceBinding, GpuTextureId,
};

use crate::bind_state::{
    compute_binds, kernel_buffers, validate_bindings, CopyBack, PassViews, Refresh,
};
use crate::buffer::BufferEntry;
use crate::hal_session::HalSession;
use crate::pipeline::{ComputePipelineEntry, PendingDispatch};
use crate::texture::{ensure_all_texture_mips_initialized, TextureEntry};

/// Dispatches that run as one HAL compute pass: the view refreshes before it, the copy-backs
/// of its writable views after it.
#[derive(Default)]
pub struct ComputeSegment {
    pub refreshes: Vec<Refresh>,
    pub dispatches: Vec<PendingDispatch>,
    pub copy_backs: Vec<CopyBack>,
}

fn end_segment(segments: &mut Vec<ComputeSegment>, views: &mut PassViews, dispatches: &mut Vec<PendingDispatch>) {
    let (refreshes, copy_backs) = views.end_segment();
    segments.push(ComputeSegment { refreshes, dispatches: std::mem::take(dispatches), copy_backs });
}

fn count_dispatch(limits: GpuLimits, dispatches_this_submit: &mut u32) -> Result<(), GpuError> {
    *dispatches_this_submit += 1;
    if *dispatches_this_submit > limits.max_dispatches_per_frame {
        return Err(GpuError::QuotaExceeded("max_dispatches_per_frame exceeded".into()));
    }
    Ok(())
}

/// Validates and binds every dispatch of a compute pass, split into its segments.
#[allow(clippy::too_many_arguments)]
pub fn prepare_compute_pass(
    session: &mut HalSession,
    limits: GpuLimits,
    views: &mut PassViews,
    dispatches_this_submit: &mut u32,
    compute_pipelines: &HashMap<GpuComputePipelineId, ComputePipelineEntry>,
    buffers: &mut HashMap<GpuBufferId, BufferEntry>,
    textures: &mut HashMap<GpuTextureId, TextureEntry>,
    commands: &[GpuComputePassCmd],
) -> Result<Vec<ComputeSegment>, GpuError> {
    let mut active_pipe: Option<GpuComputePipelineId> = None;
    let mut bound: &[GpuResourceBinding] = &[];
    let mut segments = Vec::new();
    let mut dispatches: Vec<PendingDispatch> = Vec::new();

    for cmd in commands {
        let (groups, indirect, indirect_offset) = match cmd {
            GpuComputePassCmd::SetPipeline(pid) => {
                if !compute_pipelines.contains_key(pid) {
                    return Err(GpuError::Validation("unknown compute pipeline".into()));
                }
                active_pipe = Some(*pid);
                continue;
            }
            GpuComputePassCmd::SetBindings(bindings) => {
                for tid in validate_bindings(bindings, buffers, textures)? {
                    ensure_all_texture_mips_initialized(textures, session, tid)?;
                }
                bound = bindings;
                continue;
            }
            GpuComputePassCmd::DispatchWorkgroups { x, y, z } => {
                count_dispatch(limits, dispatches_this_submit)?;
                let max_d = limits.max_compute_workgroups_per_dim;
                if *x > max_d || *y > max_d || *z > max_d {
                    return Err(GpuError::Validation("workgroup count exceeds limit".into()));
                }
                if *x == 0 || *y == 0 || *z == 0 {
                    continue;
                }
                ([*x, *y, *z], HalId::NONE, 0)
            }
            GpuComputePassCmd::DispatchWorkgroupsIndirect { indirect_buffer, indirect_offset } => {
                count_dispatch(limits, dispatches_this_submit)?;
                let ind = buffers
                    .get(indirect_buffer)
                    .ok_or_else(|| GpuError::Validation("unknown indirect compute buffer".into()))?;
                if !ind.usage.contains(GpuBufferUsage::INDIRECT)
                    || indirect_offset % 4 != 0
                    || indirect_offset.checked_add(12).is_none_or(|e| e > ind.size)
                {
                    return Err(GpuError::Validation("invalid indirect compute buffer/offset".into()));
                }
                ([0, 0, 0], ind.hal_id, *indirect_offset)
            }
        };
        let pid = active_pipe.ok_or_else(|| GpuError::Validation("dispatch without compute pipeline".into()))?;
        let pipe = &compute_pipelines[&pid];
        let push = pipe.compute_desc.push_size as usize;
        let kbufs = kernel_buffers(pipe.layout.as_ref(), bound)?;
        // Refresh a sampled view only after earlier storage writes have run.
        let reads_written = !views.written_images.is_empty() && bound.iter().any(|b| {
            matches!(b, GpuResourceBinding::Texture { texture, sampled_format: Some(_), .. }
                if textures.get(texture).is_some_and(|t| views.written_images.contains(&t.hal_id)))
        });
        if !dispatches.is_empty() && (reads_written || views.conflicts(&kbufs, buffers)) {
            end_segment(&mut segments, views, &mut dispatches);
        }
        let b = compute_binds(session, pipe.layout.as_ref(), push, bound, &kbufs, buffers, textures, views)?;
        if b.buffers.len() != pipe.buffer_count
            || b.textures.len() != pipe.texture_count
            || b.sampled.len() != pipe.sampled_count
        {
            return Err(GpuError::Validation("compute binding count mismatch".into()));
        }
        views.note_writes(&kbufs, buffers);
        views.written_images.extend(b.textures.iter().copied());
        dispatches.push(PendingDispatch {
            pipeline: pipe.hal_id, groups, indirect, indirect_offset, params: b.params,
            buffers: b.buffers, textures: b.textures, sampled: b.sampled,
        });
    }
    if !dispatches.is_empty() {
        end_segment(&mut segments, views, &mut dispatches);
    }
    Ok(segments)
}

/// Runs prepared segments in order: each one's view refreshes, its HAL compute pass, then its
/// copy-backs.
pub fn run_compute_segments(session: &mut HalSession, segments: Vec<ComputeSegment>) -> Result<(), GpuError> {
    for seg in segments {
        for r in seg.refreshes {
            match r {
                Refresh::Texture { src, dst, params } => session.copy_texture(src, dst, params),
                Refresh::Upload(view, bytes) => session.update_buffer(view, 0, &bytes),
                Refresh::Copy { src, dst, offset, len } => session.copy_buffer(src, dst, offset, 0, len),
            }
        }
        session.submit_compute_pass_frame(seg.dispatches)?;
        for c in seg.copy_backs {
            session.copy_buffer(c.view, c.dst, 0, c.offset, c.len);
        }
    }
    Ok(())
}
