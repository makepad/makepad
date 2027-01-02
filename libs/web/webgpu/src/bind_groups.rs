#![forbid(unsafe_code)]

//! `GPUBindGroupLayout`, `GPUPipelineLayout` and `GPUBindGroup`.

use std::collections::{BTreeMap, BTreeSet};

use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue};
use makepad_web_types::{
    GpuBindGroupLayoutEntry, GpuBindingType, GpuBufferId, GpuBufferUsage, GpuFilterMode, GpuResourceBinding,
    GpuShaderStage, GpuTextureFormat, GpuTextureSampleType, GpuTextureUsage,
    GpuTextureViewDimension,
};

use crate::constants::SHADER_STAGE_ALL_KNOWN;
use crate::format_caps::{self, FormatFeatures};
use crate::layout_compat::{check_storage_texture_formats, is_external, GroupAccess, TextureAccess};
use crate::limit_checks::{check_binding_numbers, check_binding_slots, check_layout_groups};
use crate::helpers::{
    label_accessor, collect_sequence, opt_bool, opt_label, opt_str, opt_u64, opt_u64_opt, prop, req_u32,
    with_state,
};
use crate::limits::ResolvedLimits;
use crate::parse::DescriptorEnum;
use crate::resources::{resource_view, TextureBacking, TextureViewState};
use crate::{HostClass, WebGpuHostState};

pub(crate) struct BindGroupLayoutState {
    /// An automatic layout is exclusive to its originating pipeline.
    pub exclusive_pipeline: Option<crate::pipelines_bind::ExclusivePipeline>,
    pub device_id: u64,
    pub entries: Vec<GpuBindGroupLayoutEntry>,
    pub access: GroupAccess,
    pub valid: bool,
    pub label: String,
}

pub(crate) struct PipelineLayoutState {
    pub device_id: u64,
    pub group_entries: Vec<Vec<GpuBindGroupLayoutEntry>>,
    pub group_access: Vec<GroupAccess>,
    /// Every bind group layout was valid and of this device, and the layout is within its limits.
    pub valid: bool,
    pub label: String,
}

struct ResolvedBindEntry {
    /// Resolve once at group zero. The same group may be bound at several indices.
    resource: GpuResourceBinding,
    /// Only buffers with dynamic offsets need validation at setBindGroup.
    dyn_bounds: Option<DynBounds>,
}

struct DynBounds {
    align: u64,
    buffer_size: u64,
}

impl ResolvedBindEntry {
    fn binding(&self) -> u32 {
        match self.resource {
            GpuResourceBinding::UniformBuffer { binding, .. }
            | GpuResourceBinding::StorageBuffer { binding, .. }
            | GpuResourceBinding::Texture { binding, .. }
            | GpuResourceBinding::Sampler { binding, .. }
            | GpuResourceBinding::InlineUniforms { slot: binding, .. } => binding,
        }
    }
}

pub(crate) struct BindGroupState {
    pub layout_id: u64,
    pub device_id: u64,
    entries: Vec<ResolvedBindEntry>,
    dynamic_offset_count: usize,
    pub valid: bool,
    pub label: String,
}

impl BindGroupState {
    pub(crate) fn append_bindings(&self, index: u32, offsets: &[u32], out: &mut Vec<GpuResourceBinding>) {
        let mut offsets = offsets.iter().copied();
        out.reserve(self.entries.len());
        for entry in &self.entries {
            let mut resource = entry.resource.clone();
            match &mut resource {
                GpuResourceBinding::UniformBuffer { group, offset, .. }
                | GpuResourceBinding::StorageBuffer { group, offset, .. } => {
                    *group = index;
                    if entry.dyn_bounds.is_some() {
                        *offset = offset.saturating_add(u64::from(offsets.next().unwrap_or(0)));
                    }
                }
                GpuResourceBinding::Texture { group, .. } | GpuResourceBinding::Sampler { group, .. } => *group = index,
                GpuResourceBinding::InlineUniforms { .. } => {}
            }
            out.push(resource);
        }
    }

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
        let dynamic = self.entries.iter().filter_map(|e| Some((e.dyn_bounds.as_ref()?, &e.resource)));
        for ((b, resource), &off) in dynamic.zip(offsets) {
            let (GpuResourceBinding::UniformBuffer { binding, offset, size: Some(size), .. }
                | GpuResourceBinding::StorageBuffer { binding, offset, size: Some(size), .. }) = resource
            else {
                continue;
            };
            let off = u64::from(off);
            if off % b.align != 0 {
                return Err(format!("Dynamic offset {off} of binding {} is not a multiple of {}", binding, b.align));
            }
            if offset.checked_add(off).and_then(|o| o.checked_add(*size)).is_none_or(|end| end > b.buffer_size) {
                return Err(format!(
                    "Dynamic offset {off} of binding {} moves its {size}-byte range at {offset} past the buffer's {} bytes",
                    binding, b.buffer_size
                ));
            }
        }
        Ok(())
    }
}

pub(crate) fn install(vm: &mut Vm, state: &mut WebGpuHostState) {
    label_accessor!(vm, state, GpuBindGroupLayout, bind_group_layouts.label);
    label_accessor!(vm, state, GpuPipelineLayout, pipeline_layouts.label);
    label_accessor!(vm, state, GpuBindGroup, bind_groups.label);
}

pub(crate) fn device_create_bind_group_layout(
    cx: &mut JsContext<'_>,
    this: JsValue,
    args: &[JsValue],
) -> JsResult<JsValue> {
    let (dev_id, desc) = HostClass::GpuDevice
        .required_descriptor(cx, this, args, "createBindGroupLayout requires a descriptor")?;
    let label = opt_label(cx, desc)?;
    let entries_val = prop(cx, desc, "entries")?;
    let items = collect_sequence(cx, entries_val)?;

    let mut entries = Vec::with_capacity(items.len());
    let mut accesses = GroupAccess::new();
    let mut seen = BTreeSet::new();
    let mut validation_err: Option<String> = None;

    for item in items {
        let binding = req_u32(cx, item, "binding")?;
        let vis_bits = req_u32(cx, item, "visibility")?;
        if !seen.insert(binding) {
            validation_err.get_or_insert_with(|| format!("Duplicate binding {binding} in GPUBindGroupLayout"));
        }
        if (vis_bits & !SHADER_STAGE_ALL_KNOWN) != 0 {
            validation_err.get_or_insert_with(|| format!("Invalid visibility flags {vis_bits:#x}"));
        }
        let vertex = GpuShaderStage(vis_bits).contains(GpuShaderStage::VERTEX);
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
                "storage" if vertex => {
                    validation_err.get_or_insert_with(|| format!("Storage buffer binding {binding} visible to VERTEX must be read-only"));
                    GpuBindingType::StorageBuffer { read_only: false, has_dynamic_offset, min_binding_size }
                }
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
            let sample_type = GpuTextureSampleType::named_member(cx, tex_v, "sampleType", "GPUTextureSampleType")?
                .unwrap_or(GpuTextureSampleType::Float);
            let dimension = GpuTextureViewDimension::member(cx, tex_v, "viewDimension")?
                .unwrap_or(GpuTextureViewDimension::D2);
            let multisampled = opt_bool(cx, tex_v, "multisampled", false)?;
            if multisampled && (dimension != GpuTextureViewDimension::D2 || sample_type == GpuTextureSampleType::Float) {
                validation_err.get_or_insert_with(|| format!("Multisampled binding {binding} needs viewDimension \"2d\" and a non-\"float\" sampleType"));
            }
            GpuBindingType::Texture { dimension, sample_type, multisampled }
        } else if !stex_v.is_nullish() {
            let access = TextureAccess::named_member(cx, stex_v, "access", "storageTexture access")?
                .unwrap_or(TextureAccess::WriteOnly);
            let format = GpuTextureFormat::named_member(cx, stex_v, "format", "storageTexture format")?
                .ok_or_else(|| cx.vm.type_error("storageTexture.format is required"))?;
            let dimension = GpuTextureViewDimension::member(cx, stex_v, "viewDimension")?
                .unwrap_or(GpuTextureViewDimension::D2);
            if matches!(dimension, GpuTextureViewDimension::Cube | GpuTextureViewDimension::CubeArray) {
                validation_err.get_or_insert_with(|| format!("Storage texture binding {binding} cannot be a cube view"));
            }
            if vertex && access != TextureAccess::ReadOnly {
                validation_err.get_or_insert_with(|| format!("Storage texture binding {binding} visible to VERTEX must be read-only"));
            }
            accesses.insert(binding, access);
            GpuBindingType::StorageTexture { format, dimension, read_write: access == TextureAccess::ReadWrite }
        } else {
            accesses.insert(binding, TextureAccess::External);
            GpuBindingType::Texture {
                dimension: GpuTextureViewDimension::D2,
                sample_type: GpuTextureSampleType::Float,
                multisampled: false,
            }
        };

        entries.push(GpuBindGroupLayoutEntry { binding, visibility: GpuShaderStage(vis_bits), ty });
    }
    entries.sort_by_key(|e| e.binding);
    if validation_err.is_none() {
        if let Some((lim, feat)) = with_state(cx, |_, s| Ok(s.devices.get(&dev_id).map(|d| (d.limits, FormatFeatures::of(&d.features)))))? {
            if let Err(msg) = check_binding_numbers(&entries, &lim)
                .and_then(|()| check_binding_slots(entries.iter().map(|e| (e, is_external(&accesses, e.binding))), &lim))
                .and_then(|()| check_storage_texture_formats(&entries, &accesses, feat))
            {
                validation_err = Some(msg);
            }
        }
    }

    HostClass::GpuBindGroupLayout.create_validated(cx, dev_id, vec![this], validation_err, |s, id, valid| {
        s.bind_group_layouts.insert(
            id,
            BindGroupLayoutState { device_id: dev_id, exclusive_pipeline: None, entries, access: accesses, valid, label },
        );
    })
}

pub(crate) fn device_create_pipeline_layout(
    cx: &mut JsContext<'_>,
    this: JsValue,
    args: &[JsValue],
) -> JsResult<JsValue> {
    let (dev_id, desc) = HostClass::GpuDevice
        .required_descriptor(cx, this, args, "createPipelineLayout requires a descriptor")?;
    let label = opt_label(cx, desc)?;
    let bgls_v = prop(cx, desc, "bindGroupLayouts")?;
    let items = collect_sequence(cx, bgls_v)?;

    let mut group_entries = Vec::with_capacity(items.len());
    let mut group_access = Vec::with_capacity(items.len());
    let mut validation_err: Option<String> = None;
    for item in items {
        if item.is_nullish() {
            group_entries.push(Vec::new());
            group_access.push(GroupAccess::new());
        } else {
            let (entries, access, ok) = with_state(cx, |vm, s| {
                let bgl_id = s.receiver_id(vm, item, HostClass::GpuBindGroupLayout)?;
                Ok(s.bind_group_layouts.get(&bgl_id).map_or((Vec::new(), GroupAccess::new(), false), |b| {
                    let usable = b.valid && b.device_id == dev_id && b.exclusive_pipeline.is_none();
                    (b.entries.clone(), b.access.clone(), usable)
                }))
            })?;
            if !ok {
                validation_err.get_or_insert_with(|| "A pipeline layout needs valid, non-exclusive bind group layouts of this device".into());
            }
            group_entries.push(entries);
            group_access.push(access);
        }
    }
    if validation_err.is_none() {
        if let Some(lim) = with_state(cx, |_, s| Ok(s.devices.get(&dev_id).map(|d| d.limits)))? {
            validation_err = check_layout_groups(&group_entries, &group_access, &lim).err();
        }
    }

    HostClass::GpuPipelineLayout.create_validated(cx, dev_id, vec![this], validation_err, |s, id, valid| {
        s.pipeline_layouts.insert(id, PipelineLayoutState { device_id: dev_id, group_entries, group_access, valid, label });
    })
}

pub(crate) fn device_create_bind_group(
    cx: &mut JsContext<'_>,
    this: JsValue,
    args: &[JsValue],
) -> JsResult<JsValue> {
    let (dev_id, desc) = HostClass::GpuDevice
        .required_descriptor(cx, this, args, "createBindGroup requires a GPUBindGroupDescriptor")?;
    let label = opt_label(cx, desc)?;
    let layout_v = prop(cx, desc, "layout")?;
    let layout_id = HostClass::GpuBindGroupLayout.receiver(cx, layout_v)?;
    let entries_v = prop(cx, desc, "entries")?;
    let items = collect_sequence(cx, entries_v)?;

    let (layout_map, layout_valid, lim, feat) = with_state(cx, |vm, s| {
        let bgl = s
            .bind_group_layouts
            .get(&layout_id)
            .ok_or_else(|| vm.type_error("Invalid GPUBindGroupLayout"))?;
        let dev = s.devices.get(&dev_id);
        let lim = dev.map_or(ResolvedLimits::SPEC_DEFAULT, |d| d.limits);
        let feat = dev.map(|d| FormatFeatures::of(&d.features)).unwrap_or_default();
        let entries: BTreeMap<_, _> = bgl.entries.iter()
            .map(|&e| (e.binding, (e, is_external(&bgl.access, e.binding)))).collect();
        Ok((entries, bgl.valid && bgl.device_id == dev_id, lim, feat))
    })?;

    let mut validation_err: Option<String> = if !layout_valid {
        Some("GPUBindGroupLayout is invalid or belongs to another device".into())
    } else {
        None
    };

    let mut seen_bindings = BTreeSet::new();
    let mut resolved = Vec::with_capacity(items.len());
    // The bind group keeps its resources alive (its internal slots), as the JS objects it names.
    let mut internals = vec![this, layout_v];

    for item in items {
        let binding = req_u32(cx, item, "binding")?;
        if !seen_bindings.insert(binding) {
            validation_err.get_or_insert_with(|| format!("Duplicate binding {binding} in GPUBindGroup"));
            continue;
        }
        let Some(&(layout_entry, external)) = layout_map.get(&binding) else {
            validation_err.get_or_insert_with(|| format!("Binding {binding} not present in GPUBindGroupLayout"));
            continue;
        };
        let resource = prop(cx, item, "resource")?;
        if resource.is_nullish() {
            validation_err.get_or_insert_with(|| format!("Binding {binding} resource is null/undefined"));
            continue;
        }

        internals.push(resource);
        let res = resolve_bind_entry(cx, dev_id, layout_entry, external, resource, &lim, feat)?;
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

    resolved.sort_by_key(ResolvedBindEntry::binding);
    let dynamic_offset_count = resolved.iter().filter(|e| e.dyn_bounds.is_some()).count();
    HostClass::GpuBindGroup.create_validated(cx, dev_id, internals, validation_err, |s, id, valid| {
        s.bind_groups.insert(id, BindGroupState { device_id: dev_id, layout_id, entries: resolved, dynamic_offset_count, valid, label });
    })
}

/// `resource` bound to layout entry `entry`; `external`: an `externalTexture` entry.
fn resolve_bind_entry(
    cx: &mut JsContext<'_>,
    dev_id: u64,
    entry: GpuBindGroupLayoutEntry,
    external: bool,
    resource: JsValue,
    lim: &ResolvedLimits,
    feat: FormatFeatures,
) -> JsResult<Result<ResolvedBindEntry, String>> {
    let binding = entry.binding;
    match entry.ty {
        GpuBindingType::UniformBuffer { has_dynamic_offset, min_binding_size }
        | GpuBindingType::StorageBuffer { has_dynamic_offset, min_binding_size, .. } => {
            let is_storage = matches!(entry.ty, GpuBindingType::StorageBuffer { .. });
            let read_only = matches!(entry.ty, GpuBindingType::StorageBuffer { read_only: true, .. });
            let req_usage = if is_storage { GpuBufferUsage::STORAGE } else { GpuBufferUsage::UNIFORM };
            let (align, max_size) = if is_storage {
                (u64::from(lim.min_storage_buffer_offset_alignment), lim.max_storage_buffer_binding_size)
            } else {
                (u64::from(lim.min_uniform_buffer_offset_alignment), lim.max_uniform_buffer_binding_size)
            };
            // `GPUBindingResource` is a `GPUBufferBinding` or a bare `GPUBuffer` (its whole range).
            let bare = with_state(cx, |vm, s| Ok(s.try_id(vm, resource, HostClass::GpuBuffer).is_some()))?;
            let (buf_v, offset, size_opt) = if bare {
                (resource, 0, None)
            } else {
                let buf_v = prop(cx, resource, "buffer")?;
                (buf_v, opt_u64(cx, resource, "offset", 0)?, opt_u64_opt(cx, resource, "size")?)
            };
            resolve_resource(cx, |vm, s| {
                let Some(bid) = s.try_id(vm, buf_v, HostClass::GpuBuffer) else {
                    return Err(format!("Binding {binding} expects a GPUBuffer binding resource"));
                };
                let Some(b) = s.buffers.get(&bid) else {
                    return Err(format!("Binding {binding}: unknown GPUBuffer"));
                };
                if b.device_id != dev_id || !b.valid {
                    return Err(format!("Binding {binding}: an invalid buffer or one of another device"));
                }
                // A destroyed buffer binds; a submit using the group fails.
                let buffer = b.backend_id.unwrap_or(GpuBufferId(0));
                if !b.usage.contains(req_usage) {
                    return Err(format!("Binding {binding}: buffer lacks required usage"));
                }
                if offset % align != 0 {
                    return Err(format!("Binding {binding}: offset {offset} not aligned to {align}"));
                }
                let eff_size = size_opt.unwrap_or_else(|| b.size.saturating_sub(offset));
                if eff_size == 0 || offset.checked_add(eff_size).is_none_or(|e| e > b.size) || eff_size < min_binding_size {
                    return Err(format!("Binding {binding}: buffer binding range invalid (empty, past the buffer, or under minBindingSize)"));
                }
                if eff_size > max_size {
                    return Err(format!("Binding {binding}: binding size {eff_size} exceeds the device's {max_size}"));
                }
                if is_storage && eff_size % 4 != 0 {
                    return Err(format!("Binding {binding}: storage binding size {eff_size} is not a multiple of 4"));
                }
                // The resolved extent: a dynamic offset moves the range, never shrinks it.
                let size = Some(eff_size);
                let resource = if is_storage {
                    GpuResourceBinding::StorageBuffer { group: 0, binding, buffer, offset, size, read_only }
                } else {
                    GpuResourceBinding::UniformBuffer { group: 0, binding, buffer, offset, size }
                };
                let dyn_bounds = has_dynamic_offset.then_some(DynBounds { align, buffer_size: b.size });
                Ok(ResolvedBindEntry { resource, dyn_bounds })
            })
        }
        GpuBindingType::Sampler { comparison, non_filtering } => resolve_resource(cx, |vm, s| {
            let Some(sid) = s.try_id(vm, resource, HostClass::GpuSampler) else {
                return Err(format!("Binding {binding} expects a GPUSampler resource"));
            };
            let Some(samp) = s.samplers.get(&sid) else {
                return Err(format!("Binding {binding}: unknown GPUSampler"));
            };
            if !samp.valid || samp.device_id != dev_id || comparison != samp.desc.compare.is_some() {
                return Err(format!("Binding {binding}: an invalid sampler, of another device, or a comparison mode mismatch"));
            }
            let d = &samp.desc;
            let filtering = [d.mag_filter, d.min_filter, d.mipmap_filter].contains(&GpuFilterMode::Linear);
            if non_filtering && filtering {
                return Err(format!("Binding {binding}: a \"non-filtering\" binding takes no filtering sampler"));
            }
            Ok(ResolvedBindEntry {
                dyn_bounds: None,
                resource: GpuResourceBinding::Sampler { group: 0, binding, sampler: samp.desc },
            })
        }),
        GpuBindingType::Texture { dimension, sample_type, multisampled } => {
            resolve_texture(cx, dev_id, binding, resource, GpuTextureUsage::TEXTURE_BINDING, |v| {
                if v.dimension != dimension || (v.sample_count > 1) != multisampled {
                    return Err(format!("Binding {binding}: texture dimension/multisample mismatch"));
                }
                if !format_caps::binds_as(v.format, v.aspect, sample_type, feat) {
                    return Err(format!("Binding {binding}: a {:?} view does not bind as sample type {sample_type:?}", v.format));
                }
                let external_format = matches!(v.format, GpuTextureFormat::Rgba8Unorm | GpuTextureFormat::Bgra8Unorm | GpuTextureFormat::Rgba16Float);
                if external && (v.mip_level_count != 1 || !external_format) {
                    return Err(format!("Binding {binding}: an external texture view has one mip level and format rgba8unorm, bgra8unorm or rgba16float"));
                }
                Ok(Some(v.format))
            })
        }
        GpuBindingType::StorageTexture { format, dimension, .. } => {
            resolve_texture(cx, dev_id, binding, resource, GpuTextureUsage::STORAGE_BINDING, |v| {
                if v.format != format || v.dimension != dimension || v.mip_level_count != 1 {
                    return Err(format!("Binding {binding}: storage texture format/dimension mismatch, or more than one mip level"));
                }
                Ok(None)
            })
        }
    }
}

/// WebIDL conversion may throw. Resource validation produces a deferred device error instead.
fn resolve_resource(
    cx: &mut JsContext<'_>,
    check: impl FnOnce(&Vm, &WebGpuHostState) -> Result<ResolvedBindEntry, String>,
) -> JsResult<Result<ResolvedBindEntry, String>> {
    with_state(cx, |vm, s| Ok(check(vm, s)))
}

fn resolve_texture(
    cx: &mut JsContext<'_>, dev_id: u64, binding: u32, resource: JsValue, usage: GpuTextureUsage,
    validate: impl FnOnce(&TextureViewState) -> Result<Option<GpuTextureFormat>, String>,
) -> JsResult<Result<ResolvedBindEntry, String>> {
    resolve_resource(cx, |vm, s| {
        let v = resource_view(vm, s, resource)
            .ok_or_else(|| format!("Binding {binding} expects a GPUTextureView or GPUTexture resource"))?;
        if !v.valid || v.device_id != dev_id || !v.texture_usage.contains(usage) {
            let name = if usage == GpuTextureUsage::TEXTURE_BINDING { "TEXTURE_BINDING" } else { "STORAGE_BINDING" };
            return Err(format!("Binding {binding}: an invalid view, of another device, or without {name} usage"));
        }
        let sampled_format = validate(&v)?;
        let TextureBacking::DeviceTexture(texture) = v.backing else {
            return Err(format!("Binding {binding}: a canvas texture cannot be bound"));
        };
        Ok(ResolvedBindEntry {
            dyn_bounds: None,
            resource: GpuResourceBinding::Texture {
                group: 0,
                binding,
                sampled_format,
                texture,
                base_mip: v.base_mip_level,
                mip_count: v.mip_level_count,
                base_layer: v.base_array_layer,
                layer_count: v.array_layer_count,
                dimension: v.dimension,
            },
        })
    })
}
