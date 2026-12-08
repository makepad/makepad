#![forbid(unsafe_code)]

//! `GPUSupportedLimits`, `GPUAdapterInfo`, and `GPUSupportedFeatures` (readonly setlike).

use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{Atom, JsContext, JsValue, ObjId, ObjectKind, PropFlags};
use makepad_web_types::GpuLimits;

use crate::helpers::{accessor, arg, method, own, with_state};
use crate::{HostClass, WebGpuHostState};

pub(crate) const LIMIT_NAMES: &[&str] = &[
    "maxTextureDimension1D",
    "maxTextureDimension2D",
    "maxTextureDimension3D",
    "maxTextureArrayLayers",
    "maxBindGroups",
    "maxBindGroupsPlusVertexBuffers",
    "maxBindingsPerBindGroup",
    "maxDynamicUniformBuffersPerPipelineLayout",
    "maxDynamicStorageBuffersPerPipelineLayout",
    "maxSampledTexturesPerShaderStage",
    "maxSamplersPerShaderStage",
    "maxStorageBuffersPerShaderStage",
    "maxStorageTexturesPerShaderStage",
    "maxUniformBuffersPerShaderStage",
    "maxUniformBufferBindingSize",
    "maxStorageBufferBindingSize",
    "minUniformBufferOffsetAlignment",
    "minStorageBufferOffsetAlignment",
    "maxVertexBuffers",
    "maxBufferSize",
    "maxVertexAttributes",
    "maxVertexBufferArrayStride",
    "maxInterStageShaderVariables",
    "maxInterStageShaderComponents",
    "maxColorAttachments",
    "maxColorAttachmentBytesPerSample",
    "maxComputeWorkgroupStorageSize",
    "maxComputeInvocationsPerWorkgroup",
    "maxComputeWorkgroupSizeX",
    "maxComputeWorkgroupSizeY",
    "maxComputeWorkgroupSizeZ",
    "maxComputeWorkgroupsPerDimension",
];

/// All 32 WebGPU `GPUSupportedLimits` values derived (bucketed) from `GpuLimits`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ResolvedLimits {
    pub max_texture_dimension_1d: u32,
    pub max_texture_dimension_2d: u32,
    pub max_texture_dimension_3d: u32,
    pub max_texture_array_layers: u32,
    pub max_bind_groups: u32,
    pub max_bind_groups_plus_vertex_buffers: u32,
    pub max_bindings_per_bind_group: u32,
    pub max_dynamic_uniform_buffers_per_pipeline_layout: u32,
    pub max_dynamic_storage_buffers_per_pipeline_layout: u32,
    pub max_sampled_textures_per_shader_stage: u32,
    pub max_samplers_per_shader_stage: u32,
    pub max_storage_buffers_per_shader_stage: u32,
    pub max_storage_textures_per_shader_stage: u32,
    pub max_uniform_buffers_per_shader_stage: u32,
    pub max_uniform_buffer_binding_size: u64,
    pub max_storage_buffer_binding_size: u64,
    pub min_uniform_buffer_offset_alignment: u32,
    pub min_storage_buffer_offset_alignment: u32,
    pub max_vertex_buffers: u32,
    pub max_buffer_size: u64,
    pub max_vertex_attributes: u32,
    pub max_vertex_buffer_array_stride: u32,
    pub max_inter_stage_shader_variables: u32,
    pub max_inter_stage_shader_components: u32,
    pub max_color_attachments: u32,
    pub max_color_attachment_bytes_per_sample: u32,
    pub max_compute_workgroup_storage_size: u32,
    pub max_compute_invocations_per_workgroup: u32,
    pub max_compute_workgroup_size_x: u32,
    pub max_compute_workgroup_size_y: u32,
    pub max_compute_workgroup_size_z: u32,
    pub max_compute_workgroups_per_dimension: u32,
}

impl ResolvedLimits {
    pub(crate) fn from_gpu_limits(l: GpuLimits) -> Self {
        Self {
            max_texture_dimension_1d: l.max_texture_dim_2d,
            max_texture_dimension_2d: l.max_texture_dim_2d,
            max_texture_dimension_3d: l.max_texture_dim_3d,
            max_texture_array_layers: l.max_texture_array_layers,
            max_bind_groups: 4,
            max_bind_groups_plus_vertex_buffers: 24,
            max_bindings_per_bind_group: 1000,
            max_dynamic_uniform_buffers_per_pipeline_layout: l.max_uniform_buffers_per_stage,
            max_dynamic_storage_buffers_per_pipeline_layout: 4,
            max_sampled_textures_per_shader_stage: l.max_sampled_textures_per_stage,
            max_samplers_per_shader_stage: l.max_sampled_textures_per_stage,
            max_storage_buffers_per_shader_stage: l.max_storage_buffers_per_stage,
            max_storage_textures_per_shader_stage: 4,
            max_uniform_buffers_per_shader_stage: l.max_uniform_buffers_per_stage,
            max_uniform_buffer_binding_size: 65_536,
            max_storage_buffer_binding_size: l.max_buffer_size.min(128 * 1024 * 1024),
            min_uniform_buffer_offset_alignment: 256,
            min_storage_buffer_offset_alignment: 256,
            max_vertex_buffers: 8,
            max_buffer_size: l.max_buffer_size,
            max_vertex_attributes: l.max_vertex_attribs,
            max_vertex_buffer_array_stride: 2048,
            max_inter_stage_shader_variables: 16,
            max_inter_stage_shader_components: 60,
            max_color_attachments: l.max_color_attachments,
            max_color_attachment_bytes_per_sample: 32,
            max_compute_workgroup_storage_size: 16_384,
            max_compute_invocations_per_workgroup: l.max_compute_invocations,
            max_compute_workgroup_size_x: l.max_compute_workgroup_size[0],
            max_compute_workgroup_size_y: l.max_compute_workgroup_size[1],
            max_compute_workgroup_size_z: l.max_compute_workgroup_size[2],
            max_compute_workgroups_per_dimension: l.max_compute_workgroups_per_dim,
        }
    }

    pub(crate) fn get_by_name(&self, name: &str) -> Option<u64> {
        Some(match name {
            "maxTextureDimension1D" => u64::from(self.max_texture_dimension_1d),
            "maxTextureDimension2D" => u64::from(self.max_texture_dimension_2d),
            "maxTextureDimension3D" => u64::from(self.max_texture_dimension_3d),
            "maxTextureArrayLayers" => u64::from(self.max_texture_array_layers),
            "maxBindGroups" => u64::from(self.max_bind_groups),
            "maxBindGroupsPlusVertexBuffers" => u64::from(self.max_bind_groups_plus_vertex_buffers),
            "maxBindingsPerBindGroup" => u64::from(self.max_bindings_per_bind_group),
            "maxDynamicUniformBuffersPerPipelineLayout" => u64::from(self.max_dynamic_uniform_buffers_per_pipeline_layout),
            "maxDynamicStorageBuffersPerPipelineLayout" => u64::from(self.max_dynamic_storage_buffers_per_pipeline_layout),
            "maxSampledTexturesPerShaderStage" => u64::from(self.max_sampled_textures_per_shader_stage),
            "maxSamplersPerShaderStage" => u64::from(self.max_samplers_per_shader_stage),
            "maxStorageBuffersPerShaderStage" => u64::from(self.max_storage_buffers_per_shader_stage),
            "maxStorageTexturesPerShaderStage" => u64::from(self.max_storage_textures_per_shader_stage),
            "maxUniformBuffersPerShaderStage" => u64::from(self.max_uniform_buffers_per_shader_stage),
            "maxUniformBufferBindingSize" => self.max_uniform_buffer_binding_size,
            "maxStorageBufferBindingSize" => self.max_storage_buffer_binding_size,
            "minUniformBufferOffsetAlignment" => u64::from(self.min_uniform_buffer_offset_alignment),
            "minStorageBufferOffsetAlignment" => u64::from(self.min_storage_buffer_offset_alignment),
            "maxVertexBuffers" => u64::from(self.max_vertex_buffers),
            "maxBufferSize" => self.max_buffer_size,
            "maxVertexAttributes" => u64::from(self.max_vertex_attributes),
            "maxVertexBufferArrayStride" => u64::from(self.max_vertex_buffer_array_stride),
            "maxInterStageShaderVariables" => u64::from(self.max_inter_stage_shader_variables),
            "maxInterStageShaderComponents" => u64::from(self.max_inter_stage_shader_components),
            "maxColorAttachments" => u64::from(self.max_color_attachments),
            "maxColorAttachmentBytesPerSample" => u64::from(self.max_color_attachment_bytes_per_sample),
            "maxComputeWorkgroupStorageSize" => u64::from(self.max_compute_workgroup_storage_size),
            "maxComputeInvocationsPerWorkgroup" => u64::from(self.max_compute_invocations_per_workgroup),
            "maxComputeWorkgroupSizeX" => u64::from(self.max_compute_workgroup_size_x),
            "maxComputeWorkgroupSizeY" => u64::from(self.max_compute_workgroup_size_y),
            "maxComputeWorkgroupSizeZ" => u64::from(self.max_compute_workgroup_size_z),
            "maxComputeWorkgroupsPerDimension" => u64::from(self.max_compute_workgroups_per_dimension),
            _ => return None,
        })
    }

    pub(crate) fn apply_required(&mut self, adapter: &Self, name: &str, value: u64) -> Result<(), String> {
        let is_alignment = matches!(
            name,
            "minUniformBufferOffsetAlignment" | "minStorageBufferOffsetAlignment"
        );
        let Some(adapter_val) = adapter.get_by_name(name) else {
            return Err(format!("Unknown required limit: {name}"));
        };
        if is_alignment {
            if value == 0 || !value.is_power_of_two() || value < adapter_val {
                return Err(format!("Limit {name} ({value}) is below adapter alignment ({adapter_val})"));
            }
        } else if value > adapter_val {
            return Err(format!("Limit {name} ({value}) exceeds adapter limit ({adapter_val})"));
        }
        let v32 = value.min(u64::from(u32::MAX)) as u32;
        match name {
            "maxTextureDimension1D" => self.max_texture_dimension_1d = v32,
            "maxTextureDimension2D" => self.max_texture_dimension_2d = v32,
            "maxTextureDimension3D" => self.max_texture_dimension_3d = v32,
            "maxTextureArrayLayers" => self.max_texture_array_layers = v32,
            "maxBindGroups" => self.max_bind_groups = v32,
            "maxBindGroupsPlusVertexBuffers" => self.max_bind_groups_plus_vertex_buffers = v32,
            "maxBindingsPerBindGroup" => self.max_bindings_per_bind_group = v32,
            "maxDynamicUniformBuffersPerPipelineLayout" => self.max_dynamic_uniform_buffers_per_pipeline_layout = v32,
            "maxDynamicStorageBuffersPerPipelineLayout" => self.max_dynamic_storage_buffers_per_pipeline_layout = v32,
            "maxSampledTexturesPerShaderStage" => self.max_sampled_textures_per_shader_stage = v32,
            "maxSamplersPerShaderStage" => self.max_samplers_per_shader_stage = v32,
            "maxStorageBuffersPerShaderStage" => self.max_storage_buffers_per_shader_stage = v32,
            "maxStorageTexturesPerShaderStage" => self.max_storage_textures_per_shader_stage = v32,
            "maxUniformBuffersPerShaderStage" => self.max_uniform_buffers_per_shader_stage = v32,
            "maxUniformBufferBindingSize" => self.max_uniform_buffer_binding_size = value,
            "maxStorageBufferBindingSize" => self.max_storage_buffer_binding_size = value,
            "minUniformBufferOffsetAlignment" => self.min_uniform_buffer_offset_alignment = v32,
            "minStorageBufferOffsetAlignment" => self.min_storage_buffer_offset_alignment = v32,
            "maxVertexBuffers" => self.max_vertex_buffers = v32,
            "maxBufferSize" => self.max_buffer_size = value,
            "maxVertexAttributes" => self.max_vertex_attributes = v32,
            "maxVertexBufferArrayStride" => self.max_vertex_buffer_array_stride = v32,
            "maxInterStageShaderVariables" => self.max_inter_stage_shader_variables = v32,
            "maxInterStageShaderComponents" => self.max_inter_stage_shader_components = v32,
            "maxColorAttachments" => self.max_color_attachments = v32,
            "maxColorAttachmentBytesPerSample" => self.max_color_attachment_bytes_per_sample = v32,
            "maxComputeWorkgroupStorageSize" => self.max_compute_workgroup_storage_size = v32,
            "maxComputeInvocationsPerWorkgroup" => self.max_compute_invocations_per_workgroup = v32,
            "maxComputeWorkgroupSizeX" => self.max_compute_workgroup_size_x = v32,
            "maxComputeWorkgroupSizeY" => self.max_compute_workgroup_size_y = v32,
            "maxComputeWorkgroupSizeZ" => self.max_compute_workgroup_size_z = v32,
            "maxComputeWorkgroupsPerDimension" => self.max_compute_workgroups_per_dimension = v32,
            _ => {}
        }
        Ok(())
    }
}

pub(crate) fn install(vm: &mut Vm, state: &mut WebGpuHostState) {
    let feat_p = state.proto(HostClass::GpuSupportedFeatures);
    accessor(vm, feat_p, "size", Some(features_size), None);
    method(vm, feat_p, "has", 1, features_has);
    method(vm, feat_p, "keys", 0, features_keys);
    method(vm, feat_p, "values", 0, features_values);
    method(vm, feat_p, "entries", 0, features_entries);
    method(vm, feat_p, "forEach", 1, features_for_each);
    let values_fn = own(vm, feat_p, "values");
    vm.define_value(feat_p, Atom::SYM_ITERATOR, values_fn, PropFlags::HIDDEN);

    let info_p = state.proto(HostClass::GpuAdapterInfo);
    accessor(vm, info_p, "vendor", Some(|cx, t, _| adapter_info_str(cx, t, "vendor")), None);
    accessor(vm, info_p, "architecture", Some(|cx, t, _| adapter_info_str(cx, t, "architecture")), None);
    accessor(vm, info_p, "device", Some(|cx, t, _| adapter_info_str(cx, t, "device")), None);
    accessor(vm, info_p, "description", Some(|cx, t, _| adapter_info_str(cx, t, "description")), None);
    accessor(vm, info_p, "subgroupMinSize", Some(|_, _, _| Ok(JsValue::from_i32(4))), None);
    accessor(vm, info_p, "subgroupMaxSize", Some(|_, _, _| Ok(JsValue::from_i32(128))), None);
    accessor(vm, info_p, "isFallbackAdapter", Some(|_, _, _| Ok(JsValue::FALSE)), None);

    let lim_p = state.proto(HostClass::GpuSupportedLimits);
    macro_rules! limit_get {
        ($($name:literal),* $(,)?) => {
            $(accessor(vm, lim_p, $name, Some(|cx, t, _| limits_get(cx, t, $name)), None);)*
        };
    }
    limit_get!(
        "maxTextureDimension1D", "maxTextureDimension2D", "maxTextureDimension3D",
        "maxTextureArrayLayers", "maxBindGroups", "maxBindGroupsPlusVertexBuffers",
        "maxBindingsPerBindGroup", "maxDynamicUniformBuffersPerPipelineLayout",
        "maxDynamicStorageBuffersPerPipelineLayout", "maxSampledTexturesPerShaderStage",
        "maxSamplersPerShaderStage", "maxStorageBuffersPerShaderStage",
        "maxStorageTexturesPerShaderStage", "maxUniformBuffersPerShaderStage",
        "maxUniformBufferBindingSize", "maxStorageBufferBindingSize",
        "minUniformBufferOffsetAlignment", "minStorageBufferOffsetAlignment",
        "maxVertexBuffers", "maxBufferSize", "maxVertexAttributes",
        "maxVertexBufferArrayStride", "maxInterStageShaderVariables",
        "maxInterStageShaderComponents", "maxColorAttachments",
        "maxColorAttachmentBytesPerSample", "maxComputeWorkgroupStorageSize",
        "maxComputeInvocationsPerWorkgroup", "maxComputeWorkgroupSizeX",
        "maxComputeWorkgroupSizeY", "maxComputeWorkgroupSizeZ",
        "maxComputeWorkgroupsPerDimension",
    );
}

pub(crate) fn build_features_set(cx: &mut JsContext<'_>, features: &[String]) -> JsResult<ObjId> {
    let set_add = with_state(cx, |_, s| Ok(s.intrinsics.set_add))?;
    let set_obj = cx.vm.alloc_object(
        Some(cx.vm.realm.collection_protos[1]),
        ObjectKind::Set(Default::default()),
    );
    cx.root(JsValue::from_obj(set_obj));
    for f in features {
        let s = cx.vm.new_string(f);
        cx.call(JsValue::from_obj(set_add), JsValue::from_obj(set_obj), &[s])?;
    }
    let wrapper = with_state(cx, |vm, s| {
        let id = s.fresh_id();
        Ok(s.alloc_host(vm, HostClass::GpuSupportedFeatures, id, vec![JsValue::from_obj(set_obj)]))
    })?;
    cx.root(JsValue::from_obj(wrapper));
    Ok(wrapper)
}

fn features_backing_set(cx: &mut JsContext<'_>, this: JsValue) -> JsResult<JsValue> {
    with_state(cx, |vm, s| {
        s.receiver_id(vm, this, HostClass::GpuSupportedFeatures)?;
        let oid = this.as_obj().unwrap();
        match &vm.heap.obj(oid).kind {
            ObjectKind::Host { internal, .. } => Ok(internal.first().copied().unwrap_or(JsValue::UNDEFINED)),
            _ => Err(vm.type_error("Invalid GPUSupportedFeatures")),
        }
    })
}

fn features_size(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let set = features_backing_set(cx, this)?;
    let getter = with_state(cx, |_, s| Ok(s.intrinsics.set_size_get))?;
    cx.call(JsValue::from_obj(getter), set, &[])
}

fn features_has(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let set = features_backing_set(cx, this)?;
    let f = with_state(cx, |_, s| Ok(s.intrinsics.set_has))?;
    cx.call(JsValue::from_obj(f), set, &[arg(args, 0)])
}

fn features_keys(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let set = features_backing_set(cx, this)?;
    let f = with_state(cx, |_, s| Ok(s.intrinsics.set_keys))?;
    cx.call(JsValue::from_obj(f), set, &[])
}

fn features_values(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let set = features_backing_set(cx, this)?;
    let f = with_state(cx, |_, s| Ok(s.intrinsics.set_values))?;
    cx.call(JsValue::from_obj(f), set, &[])
}

fn features_entries(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let set = features_backing_set(cx, this)?;
    let f = with_state(cx, |_, s| Ok(s.intrinsics.set_entries))?;
    cx.call(JsValue::from_obj(f), set, &[])
}

fn features_for_each(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let set = features_backing_set(cx, this)?;
    let f = with_state(cx, |_, s| Ok(s.intrinsics.set_for_each))?;
    cx.call(JsValue::from_obj(f), set, args)
}

fn adapter_info_str(cx: &mut JsContext<'_>, this: JsValue, field: &str) -> JsResult<JsValue> {
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuAdapterInfo)?;
        let info = s.adapter_infos.get(&id).copied().unwrap_or_default();
        let val = match field {
            "vendor" => info.vendor,
            "architecture" => info.architecture,
            "device" => info.device,
            "description" => info.description,
            _ => "",
        };
        Ok(vm.new_string(val))
    })
}

fn limits_get(cx: &mut JsContext<'_>, this: JsValue, name: &str) -> JsResult<JsValue> {
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuSupportedLimits)?;
        let lim = s
            .limits_objects
            .get(&id)
            .copied()
            .unwrap_or_else(|| ResolvedLimits::from_gpu_limits(GpuLimits::DEFAULT));
        let v = lim.get_by_name(name).unwrap_or(0);
        Ok(JsValue::number(v as f64))
    })
}
