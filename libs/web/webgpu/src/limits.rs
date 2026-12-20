#![forbid(unsafe_code)]

//! `GPUSupportedLimits`, `GPUAdapterInfo`, and `GPUSupportedFeatures` (readonly setlike).

use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{Atom, JsContext, JsValue, ObjId, PropFlags};
use makepad_web_types::GpuLimits;

use crate::helpers::{accessor, arg, getters, method, own, to_u64_enforced, with_state};
use crate::{HostClass, WebGpuHostState, WebGpuIntrinsics};

// Preserve WebIDL property order and use the same fields for the accessors and device negotiation.
macro_rules! define_limits {
    ($($name:literal => $field:ident: $ty:ty = $default:expr,)*) => {
        /// The WebGPU `GPUSupportedLimits` values derived (bucketed) from `GpuLimits`.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub(crate) struct ResolvedLimits {
            $(pub $field: $ty,)*
        }

        impl ResolvedLimits {
            /// The WebGPU spec's (core) default limits: what a device gets for each limit its
            /// `requiredLimits` leaves out or asks worse than.
            pub(crate) const SPEC_DEFAULT: Self = Self {
                $($field: $default,)*
            };

            pub(crate) fn supports(&self, requested: &Self) -> bool {
                $(!better($name, requested.$field, self.$field))&&*
            }

            /// Start at the spec defaults, clamped to the adapter's capabilities.
            pub(crate) fn device_base(adapter: &Self) -> Self {
                let mut out = Self::SPEC_DEFAULT;
                $(if better($name, out.$field, adapter.$field) {
                    out.$field = adapter.$field;
                })*
                out
            }

            /// Reject unknown names before the observable WebIDL numeric conversion.
            pub(crate) fn apply_required(
                &mut self, cx: &mut JsContext<'_>, adapter: &Self, name: &str, val: JsValue,
            ) -> JsResult<Option<String>> {
                match name {
                    $($name => {
                        let value = to_u64_enforced(cx, val, name)?;
                        match required(name, u64::from(self.$field), u64::from(adapter.$field), value) {
                            Ok(n) => self.$field = n as $ty,
                            Err(reason) => return Ok(Some(reason)),
                        }
                    },)*
                    _ => return Ok(Some(format!("Unknown required limit: {name}"))),
                }
                Ok(None)
            }
        }

        fn install_limits(vm: &mut Vm, proto: ObjId) {
            getters!(vm, proto, GpuSupportedLimits, optional limits_objects, |vm, limits| {
                $($name => JsValue::number(limits.map_or_else(
                    || ResolvedLimits::from_gpu_limits(GpuLimits::DEFAULT).$field, |l| l.$field,
                ) as f64),)*
            });
        }
    };
}

define_limits! {
    "maxTextureDimension1D" => max_texture_dimension_1d: u32 = 8192,
    "maxTextureDimension2D" => max_texture_dimension_2d: u32 = 8192,
    "maxTextureDimension3D" => max_texture_dimension_3d: u32 = 2048,
    "maxTextureArrayLayers" => max_texture_array_layers: u32 = 256,
    "maxBindGroups" => max_bind_groups: u32 = 4,
    "maxBindGroupsPlusVertexBuffers" => max_bind_groups_plus_vertex_buffers: u32 = 24,
    "maxBindingsPerBindGroup" => max_bindings_per_bind_group: u32 = 1000,
    "maxDynamicUniformBuffersPerPipelineLayout" => max_dynamic_uniform_buffers_per_pipeline_layout: u32 = 8,
    "maxDynamicStorageBuffersPerPipelineLayout" => max_dynamic_storage_buffers_per_pipeline_layout: u32 = 4,
    "maxSampledTexturesPerShaderStage" => max_sampled_textures_per_shader_stage: u32 = 16,
    "maxSamplersPerShaderStage" => max_samplers_per_shader_stage: u32 = 16,
    "maxStorageBuffersPerShaderStage" => max_storage_buffers_per_shader_stage: u32 = 8,
    "maxStorageTexturesPerShaderStage" => max_storage_textures_per_shader_stage: u32 = 4,
    "maxStorageBuffersInVertexStage" => max_storage_buffers_in_vertex_stage: u32 = 8,
    "maxStorageBuffersInFragmentStage" => max_storage_buffers_in_fragment_stage: u32 = 8,
    "maxStorageTexturesInVertexStage" => max_storage_textures_in_vertex_stage: u32 = 4,
    "maxStorageTexturesInFragmentStage" => max_storage_textures_in_fragment_stage: u32 = 4,
    "maxUniformBuffersPerShaderStage" => max_uniform_buffers_per_shader_stage: u32 = 12,
    "maxUniformBufferBindingSize" => max_uniform_buffer_binding_size: u64 = 65_536,
    "maxStorageBufferBindingSize" => max_storage_buffer_binding_size: u64 = 128 * 1024 * 1024,
    "minUniformBufferOffsetAlignment" => min_uniform_buffer_offset_alignment: u32 = 256,
    "minStorageBufferOffsetAlignment" => min_storage_buffer_offset_alignment: u32 = 256,
    "maxVertexBuffers" => max_vertex_buffers: u32 = 8,
    "maxBufferSize" => max_buffer_size: u64 = 256 * 1024 * 1024,
    "maxVertexAttributes" => max_vertex_attributes: u32 = 16,
    "maxVertexBufferArrayStride" => max_vertex_buffer_array_stride: u32 = 2048,
    "maxInterStageShaderVariables" => max_inter_stage_shader_variables: u32 = 16,
    "maxColorAttachments" => max_color_attachments: u32 = 8,
    "maxColorAttachmentBytesPerSample" => max_color_attachment_bytes_per_sample: u32 = 32,
    "maxComputeWorkgroupStorageSize" => max_compute_workgroup_storage_size: u32 = 16_384,
    "maxComputeInvocationsPerWorkgroup" => max_compute_invocations_per_workgroup: u32 = 256,
    "maxComputeWorkgroupSizeX" => max_compute_workgroup_size_x: u32 = 256,
    "maxComputeWorkgroupSizeY" => max_compute_workgroup_size_y: u32 = 256,
    "maxComputeWorkgroupSizeZ" => max_compute_workgroup_size_z: u32 = 64,
    "maxComputeWorkgroupsPerDimension" => max_compute_workgroups_per_dimension: u32 = 65_535,
}

/// Whether `name` is an alignment-class limit (lower is better) rather than a maximum.
fn is_alignment_limit(name: &str) -> bool {
    matches!(name, "minUniformBufferOffsetAlignment" | "minStorageBufferOffsetAlignment")
}

fn better<T: Ord>(name: &str, candidate: T, current: T) -> bool {
    if is_alignment_limit(name) { candidate < current } else { candidate > current }
}

/// A worse request keeps the current value. The adapter bounds maxima and both
/// alignment limits must be powers of two representable by their u32 fields.
fn required(name: &str, current: u64, adapter: u64, value: u64) -> Result<u64, String> {
    if is_alignment_limit(name) {
        if !value.is_power_of_two() || value > u64::from(u32::MAX) {
            return Err(format!("Limit {name} ({value}) is not a power of two of at most 2^31"));
        }
        if value < adapter {
            return Err(format!("Limit {name} ({value}) is below adapter alignment ({adapter})"));
        }
        Ok(current.min(value))
    } else if value > adapter {
        Err(format!("Limit {name} ({value}) exceeds adapter limit ({adapter})"))
    } else {
        Ok(current.max(value))
    }
}

impl ResolvedLimits {
    /// Bind groups are flattened into per-stage binding slots before
    /// submission. Their grouping limit is a WebGPU rule, independent
    /// of the native descriptor-set layout.
    pub(crate) fn from_gpu_limits(l: GpuLimits) -> Self {
        Self {
            max_texture_dimension_1d: l.max_texture_dim_2d,
            max_texture_dimension_2d: l.max_texture_dim_2d,
            max_texture_dimension_3d: l.max_texture_dim_3d,
            max_texture_array_layers: l.max_texture_array_layers,
            max_dynamic_uniform_buffers_per_pipeline_layout: l.max_uniform_buffers_per_stage,
            max_dynamic_storage_buffers_per_pipeline_layout: l.max_storage_buffers_per_stage
                .min(Self::SPEC_DEFAULT.max_dynamic_storage_buffers_per_pipeline_layout),
            max_sampled_textures_per_shader_stage: l.max_sampled_textures_per_stage,
            max_samplers_per_shader_stage: l.max_sampled_textures_per_stage,
            max_storage_buffers_per_shader_stage: l.max_storage_buffers_per_stage,
            max_storage_buffers_in_vertex_stage: l.max_storage_buffers_per_stage,
            max_storage_buffers_in_fragment_stage: l.max_storage_buffers_per_stage,
            max_uniform_buffers_per_shader_stage: l.max_uniform_buffers_per_stage,
            max_uniform_buffer_binding_size: l.max_buffer_size.min(Self::SPEC_DEFAULT.max_uniform_buffer_binding_size),
            max_storage_buffer_binding_size: l.max_buffer_size.min(Self::SPEC_DEFAULT.max_storage_buffer_binding_size),
            max_buffer_size: l.max_buffer_size,
            max_vertex_attributes: l.max_vertex_attribs,
            max_color_attachments: l.max_color_attachments,
            max_compute_workgroup_storage_size: l.max_compute_workgroup_storage_size,
            max_compute_invocations_per_workgroup: l.max_compute_invocations,
            max_compute_workgroup_size_x: l.max_compute_workgroup_size[0],
            max_compute_workgroup_size_y: l.max_compute_workgroup_size[1],
            max_compute_workgroup_size_z: l.max_compute_workgroup_size[2],
            max_compute_workgroups_per_dimension: l.max_compute_workgroups_per_dim,
            ..Self::SPEC_DEFAULT
        }
    }

    /// Core devices keep each per-stage storage limit and its vertex- and fragment-stage forms
    /// equal: asking for more of any raises all three.
    pub(crate) fn unify_stage_storage_limits(&mut self) {
        let b = self.max_storage_buffers_per_shader_stage
            .max(self.max_storage_buffers_in_vertex_stage)
            .max(self.max_storage_buffers_in_fragment_stage);
        let t = self.max_storage_textures_per_shader_stage
            .max(self.max_storage_textures_in_vertex_stage)
            .max(self.max_storage_textures_in_fragment_stage);
        self.max_storage_buffers_per_shader_stage = b;
        self.max_storage_buffers_in_vertex_stage = b;
        self.max_storage_buffers_in_fragment_stage = b;
        self.max_storage_textures_per_shader_stage = t;
        self.max_storage_textures_in_vertex_stage = t;
        self.max_storage_textures_in_fragment_stage = t;
    }
}

fn install_features<const WGSL: bool>(vm: &mut Vm, state: &WebGpuHostState) {
    let proto = state.proto(if WGSL { HostClass::WgslLanguageFeatures } else { HostClass::GpuSupportedFeatures });
    accessor(vm, proto, "size", Some(|cx, this, _| call_set::<WGSL>(cx, this, &[], |i| i.set_size_get)), None);
    method(vm, proto, "has", 1, |cx, this, args| call_set::<WGSL>(cx, this, &[arg(args, 0)], |i| i.set_has));
    method(vm, proto, "keys", 0, |cx, this, _| call_set::<WGSL>(cx, this, &[], |i| i.set_keys));
    method(vm, proto, "values", 0, |cx, this, _| call_set::<WGSL>(cx, this, &[], |i| i.set_values));
    method(vm, proto, "entries", 0, |cx, this, _| call_set::<WGSL>(cx, this, &[], |i| i.set_entries));
    method(vm, proto, "forEach", 1, features_for_each::<WGSL>);
    let values_fn = own(vm, proto, "values");
    vm.define_value(proto, Atom::SYM_ITERATOR, values_fn, PropFlags::HIDDEN);
}

pub(crate) fn install(vm: &mut Vm, state: &mut WebGpuHostState) {
    install_features::<false>(vm, state);
    install_features::<true>(vm, state);

    let info_p = state.proto(HostClass::GpuAdapterInfo);
    getters!(vm, info_p, GpuAdapterInfo, optional adapter_infos, |vm, info| {
        "vendor" => vm.new_string(info.copied().unwrap_or_default().vendor),
        "architecture" => vm.new_string(info.copied().unwrap_or_default().architecture),
        "device" => vm.new_string(info.copied().unwrap_or_default().device),
        "description" => vm.new_string(info.copied().unwrap_or_default().description),
    });
    accessor(vm, info_p, "subgroupMinSize", Some(|_, _, _| Ok(JsValue::from_i32(4))), None);
    accessor(vm, info_p, "subgroupMaxSize", Some(|_, _, _| Ok(JsValue::from_i32(128))), None);
    accessor(vm, info_p, "isFallbackAdapter", Some(|_, _, _| Ok(JsValue::FALSE)), None);

    install_limits(vm, state.proto(HostClass::GpuSupportedLimits));
}

pub(crate) fn build_features_set<'a>(cx: &mut JsContext<'_>, class: HostClass, features: impl Iterator<Item = &'a str>) -> JsResult<ObjId> {
    let set_add = with_state(cx, |_, s| Ok(s.intrinsics.set_add))?;
    let set_obj = cx.vm.alloc_set(Some(cx.vm.realm.collection_protos[1]));
    cx.root(JsValue::from_obj(set_obj));
    for f in features {
        let s = cx.vm.new_string(f);
        cx.call(JsValue::from_obj(set_add), JsValue::from_obj(set_obj), &[s])?;
    }
    let wrapper = with_state(cx, |vm, s| {
        let (_, wrapper) = s.fresh_host(vm, class, vec![JsValue::from_obj(set_obj)]);
        Ok(wrapper)
    })?;
    cx.root(JsValue::from_obj(wrapper));
    Ok(wrapper)
}

fn features_backing_set<const WGSL: bool>(cx: &mut JsContext<'_>, this: JsValue) -> JsResult<(JsValue, WebGpuIntrinsics)> {
    with_state(cx, |vm, s| {
        s.receiver_id(vm, this, if WGSL { HostClass::WgslLanguageFeatures } else { HostClass::GpuSupportedFeatures })?;
        let oid = this.as_obj().unwrap();
        match vm.host_internal(oid) {
            Some(internal) => Ok((internal.first().copied().unwrap_or(JsValue::UNDEFINED), s.intrinsics)),
            None => Err(vm.type_error("Invalid GPUSupportedFeatures")),
        }
    })
}

fn call_set<const WGSL: bool>(
    cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue], select: impl FnOnce(WebGpuIntrinsics) -> ObjId,
) -> JsResult<JsValue> {
    let (set, intrinsics) = features_backing_set::<WGSL>(cx, this)?;
    cx.call(JsValue::from_obj(select(intrinsics)), set, args)
}

fn features_for_each<const WGSL: bool>(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (set, _) = features_backing_set::<WGSL>(cx, this)?;
    let callback = arg(args, 0);
    if !cx.vm.is_callable(callback) { return Err(cx.vm.type_error("forEach expects a callback")); }
    // The third argument must be the read-only wrapper. Forwarding to Set.forEach
    // would hand the caller the mutable backing set.
    let set = set.as_obj().unwrap();
    let mut i = 0;
    while let Some(&entry) = cx.vm.collection_entries(set).and_then(|entries| entries.get(i)) {
        if let Some((value, _)) = entry {
            cx.call(callback, arg(args, 1), &[value, value, this])?;
        }
        i += 1;
    }
    Ok(JsValue::UNDEFINED)
}
