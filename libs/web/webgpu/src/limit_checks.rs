#![forbid(unsafe_code)]

//! Device-limit validation shared by bind group layouts, pipeline layouts, pipelines, render
//! passes and render bundle encoders: WebGPU's "exceeds the binding slot limits", the vertex state
//! limits and the color attachment limits, all against a device's `GPUSupportedLimits`.

use makepad_web_types::{
    GpuBindGroupLayoutEntry, GpuBindingType, GpuShaderStage, GpuTextureDimension, GpuTextureFormat,
    GpuVertexBufferLayout,
};

use crate::layout_compat::{is_external, GroupAccess};
use crate::limits::ResolvedLimits;

/// Every binding number of a bind group layout is below `maxBindingsPerBindGroup`.
pub(crate) fn check_binding_numbers(entries: &[GpuBindGroupLayoutEntry], lim: &ResolvedLimits) -> Result<(), String> {
    match entries.iter().find(|e| e.binding >= lim.max_bindings_per_bind_group) {
        Some(e) => Err(format!("Binding {} is not below maxBindingsPerBindGroup ({})", e.binding, lim.max_bindings_per_bind_group)),
        None => Ok(()),
    }
}

/// The per-stage resource counts and the per-layout dynamic buffer counts of `entries` (one bind
/// group layout, or every group of a pipeline layout together; each with whether it is an
/// `externalTexture`, which takes four sampled textures, a sampler and a uniform buffer) against
/// `lim`.
pub(crate) fn check_binding_slots<'a>(
    entries: impl IntoIterator<Item = (&'a GpuBindGroupLayoutEntry, bool)>,
    lim: &ResolvedLimits,
) -> Result<(), String> {
    const STAGES: [(GpuShaderStage, &str); 3] =
        [(GpuShaderStage::VERTEX, "vertex"), (GpuShaderStage::FRAGMENT, "fragment"), (GpuShaderStage::COMPUTE, "compute")];
    // Per stage: sampled textures, samplers, storage buffers, storage textures, uniform buffers.
    let mut counts = [[0u32; 5]; 3];
    let (mut dynamic_uniform, mut dynamic_storage) = (0u32, 0u32);
    for (e, external) in entries {
        if external {
            for (stage, (bit, _)) in STAGES.iter().enumerate() {
                if e.visibility.contains(*bit) {
                    counts[stage][0] += 4;
                    counts[stage][1] += 1;
                    counts[stage][4] += 1;
                }
            }
            continue;
        }
        let kind = match e.ty {
            GpuBindingType::Texture { .. } => 0,
            GpuBindingType::Sampler { .. } => 1,
            GpuBindingType::StorageBuffer { has_dynamic_offset, .. } => {
                dynamic_storage += u32::from(has_dynamic_offset);
                2
            }
            GpuBindingType::StorageTexture { .. } => 3,
            GpuBindingType::UniformBuffer { has_dynamic_offset, .. } => {
                dynamic_uniform += u32::from(has_dynamic_offset);
                4
            }
        };
        for (stage, (bit, _)) in STAGES.iter().enumerate() {
            if e.visibility.contains(*bit) {
                counts[stage][kind] += 1;
            }
        }
    }
    let over = |what: &str, have: u32, max: u32| {
        if have > max { Err(format!("{have} {what} exceed {max}")) } else { Ok(()) }
    };
    over("dynamic uniform buffers (maxDynamicUniformBuffersPerPipelineLayout)", dynamic_uniform,
        lim.max_dynamic_uniform_buffers_per_pipeline_layout)?;
    over("dynamic storage buffers (maxDynamicStorageBuffersPerPipelineLayout)", dynamic_storage,
        lim.max_dynamic_storage_buffers_per_pipeline_layout)?;
    let per_stage = [
        ("sampled textures (maxSampledTexturesPerShaderStage)", lim.max_sampled_textures_per_shader_stage),
        ("samplers (maxSamplersPerShaderStage)", lim.max_samplers_per_shader_stage),
        ("storage buffers (maxStorageBuffersPerShaderStage)", lim.max_storage_buffers_per_shader_stage),
        ("storage textures (maxStorageTexturesPerShaderStage)", lim.max_storage_textures_per_shader_stage),
        ("uniform buffers (maxUniformBuffersPerShaderStage)", lim.max_uniform_buffers_per_shader_stage),
    ];
    for (stage, (_, stage_name)) in STAGES.iter().enumerate() {
        for (kind, (what, max)) in per_stage.iter().enumerate() {
            over(&format!("{stage_name}-stage {what}"), counts[stage][kind], *max)?;
        }
    }
    over("vertex-stage storage buffers (maxStorageBuffersInVertexStage)", counts[0][2], lim.max_storage_buffers_in_vertex_stage)?;
    over("fragment-stage storage buffers (maxStorageBuffersInFragmentStage)", counts[1][2], lim.max_storage_buffers_in_fragment_stage)?;
    over("vertex-stage storage textures (maxStorageTexturesInVertexStage)", counts[0][3], lim.max_storage_textures_in_vertex_stage)?;
    over("fragment-stage storage textures (maxStorageTexturesInFragmentStage)", counts[1][3], lim.max_storage_textures_in_fragment_stage)
}

/// A pipeline's (or pipeline layout's) bind groups: at most `maxBindGroups`, each binding number
/// in range, and the binding slots of all of them together.
pub(crate) fn check_layout_groups(groups: &[Vec<GpuBindGroupLayoutEntry>], access: &[GroupAccess], lim: &ResolvedLimits) -> Result<(), String> {
    if groups.len() as u64 > u64::from(lim.max_bind_groups) {
        return Err(format!("{} bind groups exceed maxBindGroups ({})", groups.len(), lim.max_bind_groups));
    }
    for group in groups {
        check_binding_numbers(group, lim)?;
    }
    check_binding_slots(groups.iter().zip(access).flat_map(|(entries, access)| entries.iter().map(move |e| (e, is_external(access, e.binding)))), lim)
}

/// A render pipeline's vertex state: buffer count, strides (multiples of 4), attribute count and
/// distinct locations, each attribute aligned and inside its stride (or, with stride 0,
/// `maxVertexBufferArrayStride`), and its bind groups plus vertex buffers together.
pub(crate) fn check_vertex_state(buffers: &[GpuVertexBufferLayout], bind_groups: usize, lim: &ResolvedLimits) -> Result<(), String> {
    if buffers.len() as u64 > u64::from(lim.max_vertex_buffers) {
        return Err(format!("{} vertex buffers exceed maxVertexBuffers ({})", buffers.len(), lim.max_vertex_buffers));
    }
    if (buffers.len() + bind_groups) as u64 > u64::from(lim.max_bind_groups_plus_vertex_buffers) {
        return Err(format!("{} bind groups plus {} vertex buffers exceed maxBindGroupsPlusVertexBuffers ({})",
            bind_groups, buffers.len(), lim.max_bind_groups_plus_vertex_buffers));
    }
    let mut attributes = 0usize;
    let mut locations = std::collections::BTreeSet::new();
    for b in buffers {
        if b.array_stride > u64::from(lim.max_vertex_buffer_array_stride) {
            return Err(format!("arrayStride {} exceeds maxVertexBufferArrayStride ({})", b.array_stride, lim.max_vertex_buffer_array_stride));
        }
        if b.array_stride % 4 != 0 {
            return Err(format!("arrayStride {} is not a multiple of 4", b.array_stride));
        }
        attributes += b.attributes.len();
        if let Some(a) = b.attributes.iter().find(|a| a.shader_location >= lim.max_vertex_attributes) {
            return Err(format!("shaderLocation {} is not below maxVertexAttributes ({})", a.shader_location, lim.max_vertex_attributes));
        }
        let room = if b.array_stride == 0 { u64::from(lim.max_vertex_buffer_array_stride) } else { b.array_stride };
        for a in &b.attributes {
            let size = u64::from(a.format.byte_size());
            if a.offset % size.min(4) != 0 || a.offset.checked_add(size).is_none_or(|end| end > room) {
                return Err(format!("Vertex attribute at offset {} ({size} bytes) is misaligned or past {room} bytes", a.offset));
            }
            if !locations.insert(a.shader_location) {
                return Err(format!("shaderLocation {} is used twice", a.shader_location));
            }
        }
    }
    if attributes as u64 > u64::from(lim.max_vertex_attributes) {
        return Err(format!("{attributes} vertex attributes exceed maxVertexAttributes ({})", lim.max_vertex_attributes));
    }
    Ok(())
}

/// A color format's render target pixel byte cost and component alignment (WebGPU's plain color
/// format table); `None` for a format that is not a color render target.
pub(crate) fn color_byte_cost(format: GpuTextureFormat) -> Option<(u32, u32)> {
    use GpuTextureFormat::*;
    Some(match format {
        R8Unorm | R8Uint | R8Sint => (1, 1),
        Rg8Unorm | Rg8Uint | Rg8Sint => (2, 1),
        Rgba8Unorm | Rgba8UnormSrgb | Bgra8Unorm | Bgra8UnormSrgb => (8, 1),
        Rgba8Uint | Rgba8Sint => (4, 1),
        R16Uint | R16Sint | R16Float => (2, 2),
        Rg16Uint | Rg16Sint | Rg16Float => (4, 2),
        Rgba16Uint | Rgba16Sint | Rgba16Float => (8, 2),
        R32Uint | R32Sint | R32Float => (4, 4),
        Rg32Uint | Rg32Sint | Rg32Float => (8, 4),
        Rgba32Uint | Rgba32Sint | Rgba32Float => (16, 4),
        Rgb10a2Unorm | Rgb10a2Uint | Rg11b10Ufloat => (8, 4),
        _ => return None,
    })
}

/// Color targets or attachments (`None` for an empty slot): at most `maxColorAttachments` slots,
/// each a color render target format, and their bytes per sample (each aligned to its format's
/// component alignment) at most `maxColorAttachmentBytesPerSample`.
pub(crate) fn check_color_targets(formats: &[Option<GpuTextureFormat>], lim: &ResolvedLimits) -> Result<(), String> {
    if formats.len() as u64 > u64::from(lim.max_color_attachments) {
        return Err(format!("{} color attachments exceed maxColorAttachments ({})", formats.len(), lim.max_color_attachments));
    }
    let mut bytes = 0u32;
    for &f in formats.iter().flatten() {
        let (cost, align) = color_byte_cost(f).ok_or_else(|| format!("{f:?} is not a color render target format"))?;
        bytes = bytes.div_ceil(align) * align + cost;
    }
    if bytes > lim.max_color_attachment_bytes_per_sample {
        return Err(format!("{bytes} color bytes per sample exceed maxColorAttachmentBytesPerSample ({})",
            lim.max_color_attachment_bytes_per_sample));
    }
    Ok(())
}

/// A texture size against `maxTextureDimension1D/2D/3D` and `maxTextureArrayLayers` (WebGPU
/// `createTexture`; a canvas's current texture is a 2D texture of the canvas size).
pub(crate) fn check_texture_size(dim: GpuTextureDimension, [w, h, d]: [u32; 3], lim: &ResolvedLimits) -> Result<(), String> {
    let (max, name, layers_ok) = match dim {
        GpuTextureDimension::D1 => (lim.max_texture_dimension_1d, "maxTextureDimension1D", h == 1 && d == 1),
        GpuTextureDimension::D2 => (lim.max_texture_dimension_2d, "maxTextureDimension2D", d <= lim.max_texture_array_layers),
        GpuTextureDimension::D3 => (lim.max_texture_dimension_3d, "maxTextureDimension3D", d <= lim.max_texture_dimension_3d),
    };
    let checked = if dim == GpuTextureDimension::D1 { w } else { w.max(h) };
    if checked > max {
        return Err(format!("Texture size {w}x{h}x{d} exceeds {name} ({max})"));
    }
    if !layers_ok {
        return Err(format!("Texture size {w}x{h}x{d} exceeds the {name} depth or maxTextureArrayLayers ({})",
            lim.max_texture_array_layers));
    }
    Ok(())
}
