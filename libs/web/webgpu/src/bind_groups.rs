#![forbid(unsafe_code)]

//! `GPUBindGroupLayout`, `GPUPipelineLayout`, `GPUBindGroup`, auto-layout synthesis,
//! and deterministic `(group, binding)` flattening matching `wgsl_lower`.

use std::collections::{BTreeMap, BTreeSet};

use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue};
use makepad_web_types::{
    GpuBindGroupLayoutEntry, GpuBindingType, GpuBufferId, GpuBufferUsage, GpuResourceBinding,
    GpuSamplerDesc, GpuShaderStage, GpuTextureId, GpuTextureSampleType, GpuTextureUsage,
    GpuTextureViewDimension, WgslEntryPointInfo,
};

use crate::adapter_device::record_device_error;
use crate::constants::SHADER_STAGE_ALL_KNOWN;
use crate::helpers::{
    accessor, arg, collect_sequence, opt_bool, opt_label, opt_str, opt_u32, opt_u64, opt_u64_opt,
    prop, with_state,
};
use crate::parse::{parse_texture_format, parse_texture_view_dimension};
use crate::resources::TextureBacking;
use crate::{GpuErrorKind, HostClass, WebGpuHostState};

/// Deterministic flat slot assignment matching `wgsl_lower`'s `(group, binding)` ascending order.
#[derive(Clone, Debug, Default)]
pub(crate) struct FlattenedBindingMap {
    pub uniform_slots: BTreeMap<(u32, u32), u32>,
    pub storage_slots: BTreeMap<(u32, u32), u32>,
    pub texture_slots: BTreeMap<(u32, u32), u32>,
    pub sampler_slots: BTreeMap<(u32, u32), u32>,
}

impl FlattenedBindingMap {
    pub(crate) fn build(groups: &[(u32, Vec<GpuBindGroupLayoutEntry>)]) -> Self {
        let mut map = Self::default();
        let (mut u_idx, mut s_idx, mut t_idx, mut samp_idx) = (0u32, 0u32, 0u32, 0u32);
        let mut sorted: Vec<(u32, GpuBindGroupLayoutEntry)> = Vec::new();
        for (group, entries) in groups {
            for &entry in entries {
                sorted.push((*group, entry));
            }
        }
        sorted.sort_by_key(|&(g, e)| (g, e.binding));
        for (group, entry) in sorted {
            match entry.ty {
                GpuBindingType::UniformBuffer { .. } => {
                    map.uniform_slots.insert((group, entry.binding), u_idx);
                    u_idx += 1;
                }
                GpuBindingType::StorageBuffer { .. } => {
                    map.storage_slots.insert((group, entry.binding), s_idx);
                    s_idx += 1;
                }
                GpuBindingType::Texture { .. } | GpuBindingType::StorageTexture { .. } => {
                    map.texture_slots.insert((group, entry.binding), t_idx);
                    t_idx += 1;
                }
                GpuBindingType::Sampler { .. } => {
                    map.sampler_slots.insert((group, entry.binding), samp_idx);
                    samp_idx += 1;
                }
            }
        }
        map
    }
}

pub(crate) struct BindGroupLayoutState {
    pub device_id: u64,
    pub entries: Vec<GpuBindGroupLayoutEntry>,
    pub valid: bool,
    pub label: String,
}

pub(crate) struct PipelineLayoutState {
    pub group_entries: Vec<Vec<GpuBindGroupLayoutEntry>>,
    pub label: String,
}

#[derive(Clone, Debug)]
pub(crate) enum ResolvedBindResource {
    UniformBuffer { buffer: GpuBufferId, offset: u64, size: Option<u64> },
    StorageBuffer { buffer: GpuBufferId, offset: u64, size: Option<u64>, read_only: bool },
    Texture {
        texture: GpuTextureId,
        base_mip: u32,
        mip_count: u32,
        base_layer: u32,
        layer_count: u32,
        dimension: GpuTextureViewDimension,
    },
    Sampler(GpuSamplerDesc),
}

#[derive(Clone, Debug)]
pub(crate) struct ResolvedBindEntry {
    pub binding: u32,
    pub has_dynamic_offset: bool,
    pub resource: ResolvedBindResource,
    /// A dynamic-offset buffer entry: the offset alignment its binding type requires and its
    /// buffer's size, checked against each `setBindGroup` offset.
    pub dyn_bounds: Option<DynBounds>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct DynBounds {
    pub align: u64,
    pub buffer_size: u64,
}

impl ResolvedBindEntry {
    pub(crate) fn to_gpu_binding(&self, group: u32, dynamic_offset: u64) -> GpuResourceBinding {
        match &self.resource {
            ResolvedBindResource::UniformBuffer { buffer, offset, size } => {
                GpuResourceBinding::UniformBuffer {
                    group,
                    binding: self.binding,
                    buffer: *buffer,
                    offset: offset.saturating_add(dynamic_offset),
                    size: *size,
                }
            }
            ResolvedBindResource::StorageBuffer { buffer, offset, size, read_only } => {
                GpuResourceBinding::StorageBuffer {
                    group,
                    binding: self.binding,
                    buffer: *buffer,
                    offset: offset.saturating_add(dynamic_offset),
                    size: *size,
                    read_only: *read_only,
                }
            }
            ResolvedBindResource::Texture {
                texture,
                base_mip,
                mip_count,
                base_layer,
                layer_count,
                dimension,
            } => GpuResourceBinding::Texture {
                group,
                binding: self.binding,
                texture: *texture,
                base_mip: *base_mip,
                mip_count: *mip_count,
                base_layer: *base_layer,
                layer_count: *layer_count,
                dimension: *dimension,
            },
            ResolvedBindResource::Sampler(sampler) => GpuResourceBinding::Sampler {
                group,
                binding: self.binding,
                sampler: *sampler,
            },
        }
    }
}

pub(crate) struct BindGroupState {
    pub entries: Vec<ResolvedBindEntry>,
    pub dynamic_offset_count: usize,
    pub valid: bool,
    pub label: String,
}

impl BindGroupState {
    /// `setBindGroup` validation of `offsets`: one per dynamic-offset entry (in binding
    /// order), each aligned to its binding type's offset alignment, and each entry's range
    /// moved by it still inside its buffer.
    pub(crate) fn check_dynamic_offsets(&self, offsets: &[u32]) -> Result<(), String> {
        if !self.valid {
            return Err("Invalid GPUBindGroup".into());
        }
        if offsets.len() != self.dynamic_offset_count {
            return Err(format!("Expected {} dynamic offsets, got {}", self.dynamic_offset_count, offsets.len()));
        }
        let dynamic = self.entries.iter().filter(|e| e.has_dynamic_offset);
        for (e, &off) in dynamic.zip(offsets) {
            let (Some(b), ResolvedBindResource::UniformBuffer { offset, size: Some(size), .. }
                | ResolvedBindResource::StorageBuffer { offset, size: Some(size), .. }) = (e.dyn_bounds, &e.resource)
            else {
                continue;
            };
            let off = u64::from(off);
            if off % b.align != 0 {
                return Err(format!("Dynamic offset {off} of binding {} is not a multiple of {}", e.binding, b.align));
            }
            if offset.checked_add(off).and_then(|o| o.checked_add(*size)).is_none_or(|end| end > b.buffer_size) {
                return Err(format!(
                    "Dynamic offset {off} of binding {} moves its {size}-byte range at {offset} past the buffer's {} bytes",
                    e.binding, b.buffer_size
                ));
            }
        }
        Ok(())
    }
}

pub(crate) fn install(vm: &mut Vm, state: &mut WebGpuHostState) {
    accessor(vm, state.proto(HostClass::GpuBindGroupLayout), "label", Some(bgl_get_label), Some(bgl_set_label));
    accessor(vm, state.proto(HostClass::GpuPipelineLayout), "label", Some(pl_get_label), Some(pl_set_label));
    accessor(vm, state.proto(HostClass::GpuBindGroup), "label", Some(bg_get_label), Some(bg_set_label));
}

pub(crate) fn device_create_bind_group_layout(
    cx: &mut JsContext<'_>,
    this: JsValue,
    args: &[JsValue],
) -> JsResult<JsValue> {
    let dev_id = with_state(cx, |vm, s| s.receiver_id(vm, this, HostClass::GpuDevice))?;
    let desc = arg(args, 0);
    if desc.is_nullish() {
        return Err(cx.vm.type_error("createBindGroupLayout requires a descriptor"));
    }
    let label = opt_label(cx, desc)?;
    let entries_val = prop(cx, desc, "entries")?;
    let items = collect_sequence(cx, entries_val)?;

    let mut entries = Vec::with_capacity(items.len());
    let mut seen = BTreeSet::new();
    let mut validation_err: Option<String> = None;

    for item in items {
        let binding = opt_u32(cx, item, "binding", 0)?;
        let vis_bits = opt_u32(cx, item, "visibility", 0)?;
        if !seen.insert(binding) {
            validation_err.get_or_insert_with(|| format!("Duplicate binding {binding} in GPUBindGroupLayout"));
        }
        if vis_bits == 0 || (vis_bits & !SHADER_STAGE_ALL_KNOWN) != 0 {
            validation_err.get_or_insert_with(|| format!("Invalid visibility flags {vis_bits:#x}"));
        }
        let buf_v = prop(cx, item, "buffer")?;
        let samp_v = prop(cx, item, "sampler")?;
        let tex_v = prop(cx, item, "texture")?;
        let stex_v = prop(cx, item, "storageTexture")?;
        let ext_v = prop(cx, item, "externalTexture")?;

        let count = [buf_v, samp_v, tex_v, stex_v, ext_v].iter().filter(|v| !v.is_nullish()).count();
        if count != 1 {
            validation_err.get_or_insert_with(|| {
                format!("Bind group layout entry {binding} must specify exactly one resource type")
            });
            continue;
        }

        let ty = if !buf_v.is_nullish() {
            let btype = opt_str(cx, buf_v, "type")?.unwrap_or_else(|| "uniform".to_string());
            let has_dynamic_offset = opt_bool(cx, buf_v, "hasDynamicOffset", false)?;
            let min_binding_size = opt_u64(cx, buf_v, "minBindingSize", 0)?;
            match btype.as_str() {
                "uniform" => GpuBindingType::UniformBuffer { has_dynamic_offset, min_binding_size },
                "storage" => GpuBindingType::StorageBuffer { read_only: false, has_dynamic_offset, min_binding_size },
                "read-only-storage" => GpuBindingType::StorageBuffer { read_only: true, has_dynamic_offset, min_binding_size },
                _ => return Err(cx.vm.type_error(&format!("Invalid GPUBufferBindingType: {btype}"))),
            }
        } else if !samp_v.is_nullish() {
            let stype = opt_str(cx, samp_v, "type")?.unwrap_or_else(|| "filtering".to_string());
            match stype.as_str() {
                "filtering" => GpuBindingType::Sampler { comparison: false, non_filtering: false },
                "non-filtering" => GpuBindingType::Sampler { comparison: false, non_filtering: true },
                "comparison" => GpuBindingType::Sampler { comparison: true, non_filtering: false },
                _ => return Err(cx.vm.type_error(&format!("Invalid GPUSamplerBindingType: {stype}"))),
            }
        } else if !tex_v.is_nullish() {
            let stype = opt_str(cx, tex_v, "sampleType")?.unwrap_or_else(|| "float".to_string());
            let sample_type = match stype.as_str() {
                "float" => GpuTextureSampleType::Float,
                "unfilterable-float" => GpuTextureSampleType::UnfilterableFloat,
                "depth" => GpuTextureSampleType::Depth,
                "sint" => GpuTextureSampleType::Sint,
                "uint" => GpuTextureSampleType::Uint,
                _ => return Err(cx.vm.type_error(&format!("Invalid GPUTextureSampleType: {stype}"))),
            };
            let dim_s = opt_str(cx, tex_v, "viewDimension")?.unwrap_or_else(|| "2d".to_string());
            let dimension = parse_texture_view_dimension(&dim_s)
                .ok_or_else(|| cx.vm.type_error(&format!("Invalid viewDimension: {dim_s}")))?;
            let multisampled = opt_bool(cx, tex_v, "multisampled", false)?;
            GpuBindingType::Texture { dimension, sample_type, multisampled }
        } else if !stex_v.is_nullish() {
            let access = opt_str(cx, stex_v, "access")?.unwrap_or_else(|| "write-only".to_string());
            let read_write = match access.as_str() {
                "write-only" | "read-only" => false,
                "read-write" => true,
                _ => return Err(cx.vm.type_error(&format!("Invalid storageTexture access: {access}"))),
            };
            let fmt_s = opt_str(cx, stex_v, "format")?
                .ok_or_else(|| cx.vm.type_error("storageTexture.format is required"))?;
            let format = parse_texture_format(&fmt_s)
                .ok_or_else(|| cx.vm.type_error(&format!("Invalid storageTexture format: {fmt_s}")))?;
            let dim_s = opt_str(cx, stex_v, "viewDimension")?.unwrap_or_else(|| "2d".to_string());
            let dimension = parse_texture_view_dimension(&dim_s)
                .ok_or_else(|| cx.vm.type_error(&format!("Invalid viewDimension: {dim_s}")))?;
            GpuBindingType::StorageTexture { format, dimension, read_write }
        } else {
            GpuBindingType::Texture {
                dimension: GpuTextureViewDimension::D2,
                sample_type: GpuTextureSampleType::Float,
                multisampled: false,
            }
        };

        entries.push(GpuBindGroupLayoutEntry { binding, visibility: GpuShaderStage(vis_bits), ty });
    }
    entries.sort_by_key(|e| e.binding);

    let bgl_val = with_state(cx, |vm, s| {
        let id = s.fresh_id();
        let obj = s.alloc_host(vm, HostClass::GpuBindGroupLayout, id, vec![this]);
        s.bind_group_layouts.insert(
            id,
            BindGroupLayoutState { device_id: dev_id, entries, valid: validation_err.is_none(), label },
        );
        Ok(JsValue::from_obj(obj))
    })?;

    if let Some(msg) = validation_err {
        record_device_error(cx, dev_id, GpuErrorKind::Validation, &msg)?;
    }
    Ok(bgl_val)
}

pub(crate) fn device_create_pipeline_layout(
    cx: &mut JsContext<'_>,
    this: JsValue,
    args: &[JsValue],
) -> JsResult<JsValue> {
    let dev_id = with_state(cx, |vm, s| s.receiver_id(vm, this, HostClass::GpuDevice))?;
    let desc = arg(args, 0);
    if desc.is_nullish() {
        return Err(cx.vm.type_error("createPipelineLayout requires a descriptor"));
    }
    let label = opt_label(cx, desc)?;
    let bgls_v = prop(cx, desc, "bindGroupLayouts")?;
    let items = collect_sequence(cx, bgls_v)?;

    let mut group_entries = Vec::with_capacity(items.len());
    let mut validation_err: Option<String> = None;
    let max_groups = with_state(cx, |_, s| Ok(s.devices.get(&dev_id).map_or(4, |d| d.limits.max_bind_groups)))?;
    if items.len() as u32 > max_groups {
        validation_err = Some(format!("bindGroupLayouts length {} exceeds maxBindGroups {}", items.len(), max_groups));
    }
    for item in items {
        if item.is_nullish() {
            group_entries.push(Vec::new());
        } else {
            let entries = with_state(cx, |vm, s| {
                let bgl_id = s.receiver_id(vm, item, HostClass::GpuBindGroupLayout)?;
                Ok(s.bind_group_layouts.get(&bgl_id).map(|b| b.entries.clone()).unwrap_or_default())
            })?;
            group_entries.push(entries);
        }
    }

    let pl_val = with_state(cx, |vm, s| {
        let id = s.fresh_id();
        let obj = s.alloc_host(vm, HostClass::GpuPipelineLayout, id, vec![this]);
        s.pipeline_layouts.insert(id, PipelineLayoutState { group_entries, label });
        Ok(JsValue::from_obj(obj))
    })?;

    if let Some(msg) = validation_err {
        record_device_error(cx, dev_id, GpuErrorKind::Validation, &msg)?;
    }
    Ok(pl_val)
}

pub(crate) fn device_create_bind_group(
    cx: &mut JsContext<'_>,
    this: JsValue,
    args: &[JsValue],
) -> JsResult<JsValue> {
    let dev_id = with_state(cx, |vm, s| s.receiver_id(vm, this, HostClass::GpuDevice))?;
    let desc = arg(args, 0);
    if desc.is_nullish() {
        return Err(cx.vm.type_error("createBindGroup requires a GPUBindGroupDescriptor"));
    }
    let label = opt_label(cx, desc)?;
    let layout_v = prop(cx, desc, "layout")?;
    let layout_id = with_state(cx, |vm, s| s.receiver_id(vm, layout_v, HostClass::GpuBindGroupLayout))?;
    let entries_v = prop(cx, desc, "entries")?;
    let items = collect_sequence(cx, entries_v)?;

    let (layout_entries, layout_valid, ubo_align, ssbo_align) = with_state(cx, |vm, s| {
        let bgl = s
            .bind_group_layouts
            .get(&layout_id)
            .ok_or_else(|| vm.type_error("Invalid GPUBindGroupLayout"))?;
        let lim = s.devices.get(&dev_id).map(|d| d.limits);
        Ok((
            bgl.entries.clone(),
            bgl.valid && bgl.device_id == dev_id,
            u64::from(lim.map_or(256, |l| l.min_uniform_buffer_offset_alignment)),
            u64::from(lim.map_or(256, |l| l.min_storage_buffer_offset_alignment)),
        ))
    })?;

    let mut validation_err: Option<String> = if !layout_valid {
        Some("GPUBindGroupLayout is invalid or belongs to another device".into())
    } else {
        None
    };

    let layout_map: BTreeMap<u32, GpuBindGroupLayoutEntry> =
        layout_entries.iter().map(|&e| (e.binding, e)).collect();
    let mut seen_bindings = BTreeSet::new();
    let mut resolved = Vec::with_capacity(items.len());

    for item in items {
        let binding = opt_u32(cx, item, "binding", 0)?;
        if !seen_bindings.insert(binding) {
            validation_err.get_or_insert_with(|| format!("Duplicate binding {binding} in GPUBindGroup"));
            continue;
        }
        let Some(&layout_entry) = layout_map.get(&binding) else {
            validation_err.get_or_insert_with(|| format!("Binding {binding} not present in GPUBindGroupLayout"));
            continue;
        };
        let resource = prop(cx, item, "resource")?;
        if resource.is_nullish() {
            validation_err.get_or_insert_with(|| format!("Binding {binding} resource is null/undefined"));
            continue;
        }

        let res = resolve_bind_entry(cx, dev_id, binding, layout_entry.ty, resource, ubo_align, ssbo_align)?;
        match res {
            Ok(entry) => resolved.push(entry),
            Err(msg) => { validation_err.get_or_insert(msg); }
        }
    }

    if seen_bindings.len() != layout_map.len() {
        validation_err.get_or_insert_with(|| {
            format!("GPUBindGroup has {} entries, but layout requires {}", seen_bindings.len(), layout_map.len())
        });
    }

    resolved.sort_by_key(|e| e.binding);
    let dynamic_offset_count = resolved.iter().filter(|e| e.has_dynamic_offset).count();
    let bg_val = with_state(cx, |vm, s| {
        let id = s.fresh_id();
        let obj = s.alloc_host(vm, HostClass::GpuBindGroup, id, vec![this, layout_v]);
        s.bind_groups.insert(
            id,
            BindGroupState { entries: resolved, dynamic_offset_count, valid: validation_err.is_none(), label },
        );
        Ok(JsValue::from_obj(obj))
    })?;

    if let Some(msg) = validation_err {
        record_device_error(cx, dev_id, GpuErrorKind::Validation, &msg)?;
    }
    Ok(bg_val)
}

fn resolve_bind_entry(
    cx: &mut JsContext<'_>,
    dev_id: u64,
    binding: u32,
    expected_ty: GpuBindingType,
    resource: JsValue,
    ubo_align: u64,
    ssbo_align: u64,
) -> JsResult<Result<ResolvedBindEntry, String>> {
    match expected_ty {
        GpuBindingType::UniformBuffer { has_dynamic_offset, min_binding_size }
        | GpuBindingType::StorageBuffer { has_dynamic_offset, min_binding_size, .. } => {
            let is_storage = matches!(expected_ty, GpuBindingType::StorageBuffer { .. });
            let read_only = matches!(expected_ty, GpuBindingType::StorageBuffer { read_only: true, .. });
            let req_usage = if is_storage { GpuBufferUsage::STORAGE } else { GpuBufferUsage::UNIFORM };
            let align = if is_storage { ssbo_align } else { ubo_align };
            let buf_v = prop(cx, resource, "buffer")?;
            let offset = opt_u64(cx, resource, "offset", 0)?;
            let size_opt = opt_u64_opt(cx, resource, "size")?;
            with_state(cx, |vm, s| {
                let Some(bid) = s.try_id(vm, buf_v, HostClass::GpuBuffer) else {
                    return Ok(Err(format!("Binding {binding} expects a GPUBuffer binding resource")));
                };
                let Some(b) = s.buffers.get(&bid) else {
                    return Ok(Err(format!("Binding {binding}: unknown GPUBuffer")));
                };
                if b.device_id != dev_id || b.destroyed {
                    return Ok(Err(format!("Binding {binding}: buffer destroyed or wrong device")));
                }
                if !b.usage.contains(req_usage) {
                    return Ok(Err(format!("Binding {binding}: buffer lacks required usage")));
                }
                if offset % align != 0 {
                    return Ok(Err(format!("Binding {binding}: offset {offset} not aligned to {align}")));
                }
                let eff_size = size_opt.unwrap_or_else(|| b.size.saturating_sub(offset));
                if offset.checked_add(eff_size).is_none_or(|e| e > b.size) || eff_size < min_binding_size {
                    return Ok(Err(format!("Binding {binding}: buffer binding range invalid")));
                }
                let buffer = b.backend_id.unwrap_or(GpuBufferId(0));
                // The resolved extent: a dynamic offset moves the range, never shrinks it.
                let size = Some(eff_size);
                let res = if is_storage {
                    ResolvedBindResource::StorageBuffer { buffer, offset, size, read_only }
                } else {
                    ResolvedBindResource::UniformBuffer { buffer, offset, size }
                };
                let dyn_bounds = has_dynamic_offset.then_some(DynBounds { align, buffer_size: b.size });
                Ok(Ok(ResolvedBindEntry { binding, has_dynamic_offset, resource: res, dyn_bounds }))
            })
        }
        GpuBindingType::Sampler { comparison, .. } => with_state(cx, |vm, s| {
            let Some(sid) = s.try_id(vm, resource, HostClass::GpuSampler) else {
                return Ok(Err(format!("Binding {binding} expects a GPUSampler resource")));
            };
            let Some(samp) = s.samplers.get(&sid) else {
                return Ok(Err(format!("Binding {binding}: unknown GPUSampler")));
            };
            if samp.device_id != dev_id || comparison != samp.desc.compare.is_some() {
                return Ok(Err(format!("Binding {binding}: sampler device or comparison mode mismatch")));
            }
            Ok(Ok(ResolvedBindEntry {
                binding,
                has_dynamic_offset: false,
                dyn_bounds: None,
                resource: ResolvedBindResource::Sampler(samp.desc),
            }))
        }),
        GpuBindingType::Texture { dimension, sample_type, multisampled } => with_state(cx, |vm, s| {
            let Some(vid) = s.try_id(vm, resource, HostClass::GpuTextureView) else {
                return Ok(Err(format!("Binding {binding} expects a GPUTextureView resource")));
            };
            let Some(v) = s.texture_views.get(&vid) else {
                return Ok(Err(format!("Binding {binding}: unknown GPUTextureView")));
            };
            if v.device_id != dev_id || !v.texture_usage.contains(GpuTextureUsage::TEXTURE_BINDING) {
                return Ok(Err(format!("Binding {binding}: texture lacks TEXTURE_BINDING usage")));
            }
            if v.dimension != dimension || (v.sample_count > 1) != multisampled {
                return Ok(Err(format!("Binding {binding}: texture dimension/multisample mismatch")));
            }
            if sample_type == GpuTextureSampleType::Depth && !v.format.has_depth() {
                return Ok(Err(format!("Binding {binding}: depth texture expected")));
            }
            let texture = match v.backing { TextureBacking::DeviceTexture(tid) => tid, _ => GpuTextureId(0) };
            Ok(Ok(ResolvedBindEntry {
                binding,
                has_dynamic_offset: false,
                dyn_bounds: None,
                resource: ResolvedBindResource::Texture {
                    texture,
                    base_mip: v.base_mip_level,
                    mip_count: v.mip_level_count,
                    base_layer: v.base_array_layer,
                    layer_count: v.array_layer_count,
                    dimension: v.dimension,
                },
            }))
        }),
        GpuBindingType::StorageTexture { format, dimension, .. } => with_state(cx, |vm, s| {
            let Some(vid) = s.try_id(vm, resource, HostClass::GpuTextureView) else {
                return Ok(Err(format!("Binding {binding} expects a storage GPUTextureView resource")));
            };
            let Some(v) = s.texture_views.get(&vid) else {
                return Ok(Err(format!("Binding {binding}: unknown GPUTextureView")));
            };
            if v.device_id != dev_id || !v.texture_usage.contains(GpuTextureUsage::STORAGE_BINDING) {
                return Ok(Err(format!("Binding {binding}: texture lacks STORAGE_BINDING usage")));
            }
            if v.format != format || v.dimension != dimension {
                return Ok(Err(format!("Binding {binding}: storage texture format/dimension mismatch")));
            }
            let texture = match v.backing { TextureBacking::DeviceTexture(tid) => tid, _ => GpuTextureId(0) };
            Ok(Ok(ResolvedBindEntry {
                binding,
                has_dynamic_offset: false,
                dyn_bounds: None,
                resource: ResolvedBindResource::Texture {
                    texture,
                    base_mip: v.base_mip_level,
                    mip_count: v.mip_level_count,
                    base_layer: v.base_array_layer,
                    layer_count: v.array_layer_count,
                    dimension: v.dimension,
                },
            }))
        }),
    }
}

pub(crate) fn pick_entry_point<'a>(
    entries: &'a [WgslEntryPointInfo],
    stage: GpuShaderStage,
    requested: Option<&str>,
) -> Option<&'a WgslEntryPointInfo> {
    if let Some(name) = requested {
        entries.iter().find(|e| e.stage == stage && e.name == name)
    } else {
        entries.iter().find(|e| e.stage == stage)
    }
}

pub(crate) fn synthesize_auto_layouts(
    stages: &[(&[WgslEntryPointInfo], GpuShaderStage, Option<&str>)],
) -> (Vec<Vec<GpuBindGroupLayoutEntry>>, FlattenedBindingMap) {
    let mut merged: BTreeMap<u32, BTreeMap<u32, GpuBindGroupLayoutEntry>> = BTreeMap::new();
    let mut max_group: Option<u32> = None;

    for &(entries, stage, req_name) in stages {
        if let Some(ep) = pick_entry_point(entries, stage, req_name) {
            for (group, group_entries) in &ep.bind_groups {
                max_group = Some(max_group.map_or(*group, |m| m.max(*group)));
                let gmap = merged.entry(*group).or_default();
                for &entry in group_entries {
                    gmap.entry(entry.binding)
                        .and_modify(|existing| {
                            existing.visibility = existing.visibility.union(entry.visibility).union(stage);
                        })
                        .or_insert(GpuBindGroupLayoutEntry {
                            binding: entry.binding,
                            visibility: entry.visibility.union(stage),
                            ty: entry.ty,
                        });
                }
            }
        }
    }

    let group_count = max_group.map_or(0, |m| m + 1);
    let mut groups = Vec::with_capacity(group_count as usize);
    let mut flat_input = Vec::with_capacity(group_count as usize);
    for g in 0..group_count {
        let entries: Vec<GpuBindGroupLayoutEntry> = merged.remove(&g).map(|m| m.into_values().collect()).unwrap_or_default();
        flat_input.push((g, entries.clone()));
        groups.push(entries);
    }
    (groups, FlattenedBindingMap::build(&flat_input))
}

pub(crate) fn explicit_layout_groups(
    state: &WebGpuHostState,
    pl_id: u64,
) -> (Vec<Vec<GpuBindGroupLayoutEntry>>, FlattenedBindingMap) {
    let groups = state.pipeline_layouts.get(&pl_id).map(|p| p.group_entries.clone()).unwrap_or_default();
    let flat_input: Vec<(u32, Vec<GpuBindGroupLayoutEntry>)> =
        groups.iter().enumerate().map(|(g, e)| (g as u32, e.clone())).collect();
    (groups, FlattenedBindingMap::build(&flat_input))
}

fn bgl_get_label(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuBindGroupLayout)?;
        let l = s.bind_group_layouts.get(&id).map_or("", |x| x.label.as_str()).to_string();
        Ok(vm.new_string(&l))
    })
}
fn bgl_set_label(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let t = cx.to_string(arg(args, 0))?.to_string();
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuBindGroupLayout)?;
        if let Some(x) = s.bind_group_layouts.get_mut(&id) { x.label = t; }
        Ok(JsValue::UNDEFINED)
    })
}
fn pl_get_label(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuPipelineLayout)?;
        let l = s.pipeline_layouts.get(&id).map_or("", |x| x.label.as_str()).to_string();
        Ok(vm.new_string(&l))
    })
}
fn pl_set_label(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let t = cx.to_string(arg(args, 0))?.to_string();
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuPipelineLayout)?;
        if let Some(x) = s.pipeline_layouts.get_mut(&id) { x.label = t; }
        Ok(JsValue::UNDEFINED)
    })
}
fn bg_get_label(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuBindGroup)?;
        let l = s.bind_groups.get(&id).map_or("", |x| x.label.as_str()).to_string();
        Ok(vm.new_string(&l))
    })
}
fn bg_set_label(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let t = cx.to_string(arg(args, 0))?.to_string();
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuBindGroup)?;
        if let Some(x) = s.bind_groups.get_mut(&id) { x.label = t; }
        Ok(JsValue::UNDEFINED)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deterministic_group_binding_flattening() {
        let groups = vec![
            (
                1,
                vec![
                    GpuBindGroupLayoutEntry {
                        binding: 2,
                        visibility: GpuShaderStage::FRAGMENT,
                        ty: GpuBindingType::UniformBuffer { has_dynamic_offset: false, min_binding_size: 0 },
                    },
                    GpuBindGroupLayoutEntry {
                        binding: 0,
                        visibility: GpuShaderStage::FRAGMENT,
                        ty: GpuBindingType::Sampler { comparison: false, non_filtering: false },
                    },
                ],
            ),
            (
                0,
                vec![
                    GpuBindGroupLayoutEntry {
                        binding: 5,
                        visibility: GpuShaderStage::VERTEX,
                        ty: GpuBindingType::UniformBuffer { has_dynamic_offset: false, min_binding_size: 0 },
                    },
                    GpuBindGroupLayoutEntry {
                        binding: 1,
                        visibility: GpuShaderStage::FRAGMENT,
                        ty: GpuBindingType::Texture {
                            dimension: GpuTextureViewDimension::D2,
                            sample_type: GpuTextureSampleType::Float,
                            multisampled: false,
                        },
                    },
                ],
            ),
        ];
        let flat = FlattenedBindingMap::build(&groups);
        assert_eq!(flat.uniform_slots.get(&(0, 5)), Some(&0));
        assert_eq!(flat.uniform_slots.get(&(1, 2)), Some(&1));
        assert_eq!(flat.texture_slots.get(&(0, 1)), Some(&0));
        assert_eq!(flat.sampler_slots.get(&(1, 0)), Some(&0));
    }
}
