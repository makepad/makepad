#![forbid(unsafe_code)]

//! `GPURenderPipeline`, `GPUComputePipeline`, `create*PipelineAsync`, and `getBindGroupLayout`.

use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue, ObjId};
use makepad_web_types::{
    GpuBindGroupLayoutEntry, GpuColorTargetState, GpuColorWrite, GpuCompareFunction,
    GpuComputePipelineDesc, GpuComputePipelineId, GpuCullMode, GpuDepthStencilState, GpuError,
    GpuFrontFace, GpuPrimitiveTopology, GpuRenderPipelineDesc, GpuRenderPipelineId, GpuShaderStage,
    GpuVertexAttribute, GpuVertexBufferLayout, GpuVertexStepMode, WgslEntryPointInfo,
};

use crate::adapter_device::{record_device_error, record_gpu_error};
use crate::bind_groups::{
    explicit_layout_groups, pick_entry_point, synthesize_auto_layouts, BindGroupLayoutState,
    FlattenedBindingMap,
};
use crate::constants::COLOR_WRITE_ALL;
use crate::helpers::{
    accessor, arg, collect_sequence, method, opt_bool, opt_f32, opt_i32, opt_label, opt_str,
    opt_u32, pipeline_error_object, prop, read_number_record, rejected_promise, resolved_promise,
    to_u64_enforced, with_state,
};
use crate::parse::{
    parse_blend_state, parse_compare_function, parse_cull_mode, parse_front_face,
    parse_index_format, parse_primitive_topology, parse_stencil_face, parse_texture_format,
    parse_vertex_format, parse_vertex_step_mode,
};
use crate::{GpuErrorKind, HostClass, WebGpuHostState};

pub(crate) struct RenderPipelineState {
    pub device_id: u64,
    pub device_obj: ObjId,
    pub backend_id: Option<GpuRenderPipelineId>,
    pub group_entries: Vec<Vec<GpuBindGroupLayoutEntry>>,
    pub valid: bool,
    pub label: String,
}

pub(crate) struct ComputePipelineState {
    pub device_id: u64,
    pub device_obj: ObjId,
    pub backend_id: Option<GpuComputePipelineId>,
    pub group_entries: Vec<Vec<GpuBindGroupLayoutEntry>>,
    pub valid: bool,
    pub label: String,
}

fn validate_flattened_limits(
    s: &WebGpuHostState,
    dev_id: u64,
    flat: &FlattenedBindingMap,
) -> Option<String> {
    let lim = s.devices.get(&dev_id)?.limits;
    if flat.uniform_slots.len() as u32 > lim.max_uniform_buffers_per_shader_stage * 2 {
        return Some("Pipeline exceeds maxUniformBuffersPerShaderStage".into());
    }
    if flat.storage_slots.len() as u32 > lim.max_storage_buffers_per_shader_stage * 2 {
        return Some("Pipeline exceeds maxStorageBuffersPerShaderStage".into());
    }
    if flat.texture_slots.len() as u32 > lim.max_sampled_textures_per_shader_stage * 2 {
        return Some("Pipeline exceeds maxSampledTexturesPerShaderStage".into());
    }
    if flat.sampler_slots.len() as u32 > lim.max_samplers_per_shader_stage * 2 {
        return Some("Pipeline exceeds maxSamplersPerShaderStage".into());
    }
    None
}

pub(crate) fn install(vm: &mut Vm, state: &mut WebGpuHostState) {
    let rp = state.proto(HostClass::GpuRenderPipeline);
    accessor(vm, rp, "label", Some(rp_get_label), Some(rp_set_label));
    method(vm, rp, "getBindGroupLayout", 1, render_pipeline_get_bgl);

    let cp = state.proto(HostClass::GpuComputePipeline);
    accessor(vm, cp, "label", Some(cp_get_label), Some(cp_set_label));
    method(vm, cp, "getBindGroupLayout", 1, compute_pipeline_get_bgl);
}

fn create_render_pipeline_impl(
    cx: &mut JsContext<'_>,
    this: JsValue,
    desc: JsValue,
) -> JsResult<(JsValue, Option<String>)> {
    let dev_id = with_state(cx, |vm, s| s.receiver_id(vm, this, HostClass::GpuDevice))?;
    if desc.is_nullish() {
        return Err(cx.vm.type_error("createRenderPipeline requires a GPURenderPipelineDescriptor"));
    }
    let label = opt_label(cx, desc)?;
    let layout_v = prop(cx, desc, "layout")?;
    let explicit_pl = if layout_v.is_string() && cx.to_string(layout_v)?.as_ref() == "auto" {
        None
    } else if !layout_v.is_nullish() {
        Some(with_state(cx, |vm, s| s.receiver_id(vm, layout_v, HostClass::GpuPipelineLayout))?)
    } else {
        return Err(cx.vm.type_error("GPURenderPipelineDescriptor.layout is required"));
    };

    // Vertex stage
    let vert_v = prop(cx, desc, "vertex")?;
    if vert_v.is_nullish() {
        return Err(cx.vm.type_error("GPURenderPipelineDescriptor.vertex is required"));
    }
    let vert_mod_v = prop(cx, vert_v, "module")?;
    let vert_mod_id = with_state(cx, |vm, s| s.receiver_id(vm, vert_mod_v, HostClass::GpuShaderModule))?;
    let vert_entry_opt = opt_str(cx, vert_v, "entryPoint")?;
    let v_consts_v = prop(cx, vert_v, "constants")?;
    let vertex_constants = read_number_record(cx, v_consts_v)?;
    let mut vertex_buffers = Vec::new();
    let buffers_v = prop(cx, vert_v, "buffers")?;
    if !buffers_v.is_nullish() {
        for vb_v in collect_sequence(cx, buffers_v)? {
            if vb_v.is_nullish() {
                vertex_buffers.push(GpuVertexBufferLayout {
                    array_stride: 0,
                    step_mode: GpuVertexStepMode::Vertex,
                    attributes: Vec::new(),
                });
                continue;
            }
            let stride_v = prop(cx, vb_v, "arrayStride")?;
            let array_stride = to_u64_enforced(cx, stride_v, "arrayStride")?;
            let step_mode = match opt_str(cx, vb_v, "stepMode")? {
                Some(s) => parse_vertex_step_mode(&s)
                    .ok_or_else(|| cx.vm.type_error(&format!("Invalid stepMode: {s}")))?,
                None => GpuVertexStepMode::Vertex,
            };
            let mut attributes = Vec::new();
            let attrs_v = prop(cx, vb_v, "attributes")?;
            for attr_v in collect_sequence(cx, attrs_v)? {
                let fmt_s = opt_str(cx, attr_v, "format")?
                    .ok_or_else(|| cx.vm.type_error("vertex attribute format is required"))?;
                let format = parse_vertex_format(&fmt_s)
                    .ok_or_else(|| cx.vm.type_error(&format!("Invalid vertex format: {fmt_s}")))?;
                let off_v = prop(cx, attr_v, "offset")?;
                let offset = to_u64_enforced(cx, off_v, "offset")?;
                let shader_location = opt_u32(cx, attr_v, "shaderLocation", 0)?;
                attributes.push(GpuVertexAttribute { format, offset, shader_location });
            }
            vertex_buffers.push(GpuVertexBufferLayout { array_stride, step_mode, attributes });
        }
    }

    // Primitive state
    let prim_v = prop(cx, desc, "primitive")?;
    let topology = match opt_str(cx, prim_v, "topology")? {
        Some(s) => parse_primitive_topology(&s)
            .ok_or_else(|| cx.vm.type_error(&format!("Invalid topology: {s}")))?,
        None => GpuPrimitiveTopology::TriangleList,
    };
    let strip_index_format = match opt_str(cx, prim_v, "stripIndexFormat")? {
        Some(s) => Some(
            parse_index_format(&s)
                .ok_or_else(|| cx.vm.type_error(&format!("Invalid stripIndexFormat: {s}")))?,
        ),
        None => None,
    };
    let front_face = match opt_str(cx, prim_v, "frontFace")? {
        Some(s) => parse_front_face(&s).ok_or_else(|| cx.vm.type_error(&format!("Invalid frontFace: {s}")))?,
        None => GpuFrontFace::Ccw,
    };
    let cull_mode = match opt_str(cx, prim_v, "cullMode")? {
        Some(s) => parse_cull_mode(&s).ok_or_else(|| cx.vm.type_error(&format!("Invalid cullMode: {s}")))?,
        None => GpuCullMode::None,
    };
    let unclipped_depth = opt_bool(cx, prim_v, "unclippedDepth", false)?;

    // DepthStencil state
    let ds_v = prop(cx, desc, "depthStencil")?;
    let depth_stencil = if ds_v.is_nullish() {
        None
    } else {
        let fmt_s = opt_str(cx, ds_v, "format")?
            .ok_or_else(|| cx.vm.type_error("depthStencil.format is required"))?;
        let format = parse_texture_format(&fmt_s)
            .ok_or_else(|| cx.vm.type_error(&format!("Invalid depthStencil format: {fmt_s}")))?;
        let depth_write_enabled = opt_bool(cx, ds_v, "depthWriteEnabled", false)?;
        let depth_compare = match opt_str(cx, ds_v, "depthCompare")? {
            Some(s) => parse_compare_function(&s)
                .ok_or_else(|| cx.vm.type_error(&format!("Invalid depthCompare: {s}")))?,
            None => GpuCompareFunction::Always,
        };
        let sf_v = prop(cx, ds_v, "stencilFront")?;
        let sb_v = prop(cx, ds_v, "stencilBack")?;
        let stencil_front = parse_stencil_face(cx, sf_v)?;
        let stencil_back = parse_stencil_face(cx, sb_v)?;
        let stencil_read_mask = opt_u32(cx, ds_v, "stencilReadMask", 0xFFFF_FFFF)?;
        let stencil_write_mask = opt_u32(cx, ds_v, "stencilWriteMask", 0xFFFF_FFFF)?;
        let depth_bias = opt_i32(cx, ds_v, "depthBias", 0)?;
        let depth_bias_slope_scale = opt_f32(cx, ds_v, "depthBiasSlopeScale", 0.0)?;
        let depth_bias_clamp = opt_f32(cx, ds_v, "depthBiasClamp", 0.0)?;
        Some(GpuDepthStencilState {
            format,
            depth_write_enabled,
            depth_compare,
            stencil_front,
            stencil_back,
            stencil_read_mask,
            stencil_write_mask,
            depth_bias,
            depth_bias_slope_scale,
            depth_bias_clamp,
        })
    };

    // Multisample state
    let ms_v = prop(cx, desc, "multisample")?;
    let sample_count = opt_u32(cx, ms_v, "count", 1)?;
    let sample_mask = opt_u32(cx, ms_v, "mask", 0xFFFF_FFFF)?;
    let alpha_to_coverage = opt_bool(cx, ms_v, "alphaToCoverageEnabled", false)?;

    // Optional Fragment stage
    let frag_v = prop(cx, desc, "fragment")?;
    let (frag_mod_id, frag_entry_opt, fragment_constants, color_targets) = if frag_v.is_nullish() {
        (None, None, Vec::new(), Vec::new())
    } else {
        let fm_v = prop(cx, frag_v, "module")?;
        let fm_id = with_state(cx, |vm, s| s.receiver_id(vm, fm_v, HostClass::GpuShaderModule))?;
        let f_entry = opt_str(cx, frag_v, "entryPoint")?;
        let f_consts_v = prop(cx, frag_v, "constants")?;
        let f_consts = read_number_record(cx, f_consts_v)?;
        let mut targets = Vec::new();
        let targets_v = prop(cx, frag_v, "targets")?;
        for t_v in collect_sequence(cx, targets_v)? {
            if t_v.is_nullish() {
                continue;
            }
            let fmt_s = opt_str(cx, t_v, "format")?
                .ok_or_else(|| cx.vm.type_error("fragment target format is required"))?;
            let format = parse_texture_format(&fmt_s)
                .ok_or_else(|| cx.vm.type_error(&format!("Invalid target format: {fmt_s}")))?;
            let blend_v = prop(cx, t_v, "blend")?;
            let blend = parse_blend_state(cx, blend_v)?;
            let write_mask = GpuColorWrite(opt_u32(cx, t_v, "writeMask", COLOR_WRITE_ALL)? as u8 & 0xF);
            targets.push(GpuColorTargetState { format, blend, write_mask });
        }
        (Some(fm_id), f_entry, f_consts, targets)
    };

    let dev_obj = this.as_obj().unwrap();
    let (pipe_val, err_msg, gpu_err) = with_state(cx, |vm, s| {
        let v_entries = s
            .shader_modules
            .get(&vert_mod_id)
            .map(|m| m.reflection.entry_points.clone())
            .unwrap_or_default();
        let f_entries = frag_mod_id
            .and_then(|fid| s.shader_modules.get(&fid))
            .map(|m| m.reflection.entry_points.clone())
            .unwrap_or_default();
        let vert_entry = vert_entry_opt
            .clone()
            .or_else(|| pick_entry_point(&v_entries, GpuShaderStage::VERTEX, None).map(|e| e.name.clone()))
            .unwrap_or_else(|| "main".to_string());
        let frag_entry = frag_mod_id.map(|_| {
            frag_entry_opt
                .clone()
                .or_else(|| pick_entry_point(&f_entries, GpuShaderStage::FRAGMENT, None).map(|e| e.name.clone()))
                .unwrap_or_else(|| "main".to_string())
        });

        let (group_entries, flattened) = match explicit_pl {
            Some(pl_id) => explicit_layout_groups(s, pl_id),
            None => {
                let mut stages: Vec<(&[WgslEntryPointInfo], GpuShaderStage, Option<&str>)> =
                    vec![(&v_entries, GpuShaderStage::VERTEX, Some(vert_entry.as_str()))];
                if let Some(fe) = frag_entry.as_deref() {
                    stages.push((&f_entries, GpuShaderStage::FRAGMENT, Some(fe)));
                }
                synthesize_auto_layouts(&stages)
            }
        };

        // A stage's module must be a valid module of this device.
        let module_backend = |id: u64| s.shader_modules.get(&id).filter(|m| m.device_id == dev_id).and_then(|m| m.backend_id);
        let shader_backend = module_backend(vert_mod_id);
        let frag_backend = frag_mod_id.and_then(module_backend);
        let frag_invalid = frag_mod_id.is_some() && frag_backend.is_none();
        let mut backend_id = None;
        let mut gpu_err = None;
        let mut err_msg = validate_flattened_limits(s, dev_id, &flattened);
        if err_msg.is_none() && frag_invalid {
            err_msg = Some("Invalid fragment GPUShaderModule".to_string());
        } else if err_msg.is_none() {
            match shader_backend {
                Some(shader) => {
                    let rdesc = GpuRenderPipelineDesc {
                        shader,
                        fragment_shader: frag_backend,
                        vertex_entry: vert_entry,
                        fragment_entry: frag_entry,
                        vertex_constants,
                        fragment_constants,
                        vertex_buffers,
                        topology,
                        strip_index_format,
                        front_face,
                        cull_mode,
                        unclipped_depth,
                        depth_stencil,
                        color_targets,
                        sample_count,
                        sample_mask,
                        alpha_to_coverage,
                        is_webgl: false,
                        label: if label.is_empty() { None } else { Some(label.clone()) },
                    };
                    if let Some(dev) = s.devices.get_mut(&dev_id) {
                        match dev.backend.create_render_pipeline(rdesc) {
                            Ok(pid) => backend_id = Some(pid),
                            Err(e) => {
                                err_msg = Some(e.to_string());
                                gpu_err = Some(e);
                            }
                        }
                    }
                }
                None => err_msg = Some("Invalid vertex GPUShaderModule".to_string()),
            }
        }
        let id = s.fresh_id();
        let obj = s.alloc_host(vm, HostClass::GpuRenderPipeline, id, vec![this]);
        s.render_pipelines.insert(
            id,
            RenderPipelineState {
                device_id: dev_id,
                device_obj: dev_obj,
                backend_id,
                group_entries,
                valid: err_msg.is_none(),
                label,
            },
        );
        Ok((JsValue::from_obj(obj), err_msg, gpu_err))
    })?;

    if let Some(e) = gpu_err {
        record_gpu_error(cx, dev_id, e)?;
    } else if let Some(msg) = &err_msg {
        record_device_error(cx, dev_id, GpuErrorKind::Validation, msg)?;
    }
    Ok((pipe_val, err_msg))
}

pub(crate) fn device_create_render_pipeline(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (val, _) = create_render_pipeline_impl(cx, this, arg(args, 0))?;
    Ok(val)
}

pub(crate) fn device_create_render_pipeline_async(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (val, err) = create_render_pipeline_impl(cx, this, arg(args, 0))?;
    match err {
        None => resolved_promise(cx, val),
        Some(msg) => {
            let e = with_state(cx, |vm, s| Ok(pipeline_error_object(vm, s, "validation", &msg)))?;
            rejected_promise(cx, e)
        }
    }
}

fn create_compute_pipeline_impl(
    cx: &mut JsContext<'_>,
    this: JsValue,
    desc: JsValue,
) -> JsResult<(JsValue, Option<String>)> {
    let dev_id = with_state(cx, |vm, s| s.receiver_id(vm, this, HostClass::GpuDevice))?;
    if desc.is_nullish() {
        return Err(cx.vm.type_error("createComputePipeline requires a GPUComputePipelineDescriptor"));
    }
    let label = opt_label(cx, desc)?;
    let layout_v = prop(cx, desc, "layout")?;
    let explicit_pl = if layout_v.is_string() && cx.to_string(layout_v)?.as_ref() == "auto" {
        None
    } else if !layout_v.is_nullish() {
        Some(with_state(cx, |vm, s| s.receiver_id(vm, layout_v, HostClass::GpuPipelineLayout))?)
    } else {
        return Err(cx.vm.type_error("GPUComputePipelineDescriptor.layout is required"));
    };

    let comp_v = prop(cx, desc, "compute")?;
    if comp_v.is_nullish() {
        return Err(cx.vm.type_error("GPUComputePipelineDescriptor.compute is required"));
    }
    let mod_v = prop(cx, comp_v, "module")?;
    let mod_id = with_state(cx, |vm, s| s.receiver_id(vm, mod_v, HostClass::GpuShaderModule))?;
    let entry_opt = opt_str(cx, comp_v, "entryPoint")?;
    let consts_v = prop(cx, comp_v, "constants")?;
    let constants = read_number_record(cx, consts_v)?;

    let dev_obj = this.as_obj().unwrap();
    let (pipe_val, err_msg, gpu_err) = with_state(cx, |vm, s| {
        let c_entries = s
            .shader_modules
            .get(&mod_id)
            .map(|m| m.reflection.entry_points.clone())
            .unwrap_or_default();
        let entry_point = entry_opt
            .clone()
            .or_else(|| pick_entry_point(&c_entries, GpuShaderStage::COMPUTE, None).map(|e| e.name.clone()))
            .unwrap_or_else(|| "main".to_string());

        let (group_entries, flattened) = match explicit_pl {
            Some(pl_id) => explicit_layout_groups(s, pl_id),
            None => synthesize_auto_layouts(&[(&c_entries, GpuShaderStage::COMPUTE, Some(entry_point.as_str()))]),
        };

        let shader_backend = s.shader_modules.get(&mod_id).filter(|m| m.device_id == dev_id).and_then(|m| m.backend_id);
        let mut backend_id = None;
        let mut gpu_err: Option<GpuError> = None;
        let mut err_msg = validate_flattened_limits(s, dev_id, &flattened);
        if err_msg.is_none() {
            match shader_backend {
                Some(shader) => {
                    let cdesc = GpuComputePipelineDesc {
                        shader,
                        entry_point,
                        constants,
                        label: if label.is_empty() { None } else { Some(label.clone()) },
                    };
                    if let Some(dev) = s.devices.get_mut(&dev_id) {
                        match dev.backend.create_compute_pipeline(cdesc) {
                            Ok(pid) => backend_id = Some(pid),
                            Err(e) => {
                                err_msg = Some(e.to_string());
                                gpu_err = Some(e);
                            }
                        }
                    }
                }
                None => err_msg = Some("Invalid compute GPUShaderModule".to_string()),
            }
        }
        let id = s.fresh_id();
        let obj = s.alloc_host(vm, HostClass::GpuComputePipeline, id, vec![this]);
        s.compute_pipelines.insert(
            id,
            ComputePipelineState {
                device_id: dev_id,
                device_obj: dev_obj,
                backend_id,
                group_entries,
                valid: err_msg.is_none(),
                label,
            },
        );
        Ok((JsValue::from_obj(obj), err_msg, gpu_err))
    })?;

    if let Some(e) = gpu_err {
        record_gpu_error(cx, dev_id, e)?;
    } else if let Some(msg) = &err_msg {
        record_device_error(cx, dev_id, GpuErrorKind::Validation, msg)?;
    }
    Ok((pipe_val, err_msg))
}

pub(crate) fn device_create_compute_pipeline(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (val, _) = create_compute_pipeline_impl(cx, this, arg(args, 0))?;
    Ok(val)
}

pub(crate) fn device_create_compute_pipeline_async(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (val, err) = create_compute_pipeline_impl(cx, this, arg(args, 0))?;
    match err {
        None => resolved_promise(cx, val),
        Some(msg) => {
            let e = with_state(cx, |vm, s| Ok(pipeline_error_object(vm, s, "validation", &msg)))?;
            rejected_promise(cx, e)
        }
    }
}

fn pipeline_get_bgl_common(
    cx: &mut JsContext<'_>,
    this: JsValue,
    args: &[JsValue],
    is_compute: bool,
) -> JsResult<JsValue> {
    let index = cx.to_uint32(arg(args, 0))?;
    let (dev_id, res) = with_state(cx, |vm, s| {
        let (dev_id, dev_obj, layouts) = if is_compute {
            let id = s.receiver_id(vm, this, HostClass::GpuComputePipeline)?;
            let p = s.compute_pipelines.get(&id).ok_or_else(|| vm.type_error("Invalid GPUComputePipeline"))?;
            (p.device_id, p.device_obj, p.group_entries.clone())
        } else {
            let id = s.receiver_id(vm, this, HostClass::GpuRenderPipeline)?;
            let p = s.render_pipelines.get(&id).ok_or_else(|| vm.type_error("Invalid GPURenderPipeline"))?;
            (p.device_id, p.device_obj, p.group_entries.clone())
        };
        let max_groups = s.devices.get(&dev_id).map_or(4, |d| d.limits.max_bind_groups);
        if index >= max_groups {
            let bgl_id = s.fresh_id();
            s.bind_group_layouts.insert(
                bgl_id,
                BindGroupLayoutState { device_id: dev_id, entries: Vec::new(), valid: false, label: String::new() },
            );
            let obj = s.alloc_host(vm, HostClass::GpuBindGroupLayout, bgl_id, vec![JsValue::from_obj(dev_obj)]);
            return Ok((dev_id, Err((JsValue::from_obj(obj), format!("Bind group index {index} >= maxBindGroups {max_groups}")))));
        }
        let entries = layouts.get(index as usize).cloned().unwrap_or_default();
        let bgl_id = s.fresh_id();
        s.bind_group_layouts.insert(
            bgl_id,
            BindGroupLayoutState { device_id: dev_id, entries, valid: true, label: String::new() },
        );
        let obj = s.alloc_host(vm, HostClass::GpuBindGroupLayout, bgl_id, vec![JsValue::from_obj(dev_obj)]);
        Ok((dev_id, Ok(JsValue::from_obj(obj))))
    })?;
    match res {
        Ok(v) => Ok(v),
        Err((v, msg)) => {
            record_device_error(cx, dev_id, GpuErrorKind::Validation, &msg)?;
            Ok(v)
        }
    }
}

fn render_pipeline_get_bgl(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    pipeline_get_bgl_common(cx, this, args, false)
}

fn compute_pipeline_get_bgl(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    pipeline_get_bgl_common(cx, this, args, true)
}

fn rp_get_label(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuRenderPipeline)?;
        let l = s.render_pipelines.get(&id).map_or("", |x| x.label.as_str()).to_string();
        Ok(vm.new_string(&l))
    })
}
fn rp_set_label(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let t = cx.to_string(arg(args, 0))?.to_string();
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuRenderPipeline)?;
        if let Some(x) = s.render_pipelines.get_mut(&id) { x.label = t; }
        Ok(JsValue::UNDEFINED)
    })
}
fn cp_get_label(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuComputePipeline)?;
        let l = s.compute_pipelines.get(&id).map_or("", |x| x.label.as_str()).to_string();
        Ok(vm.new_string(&l))
    })
}
fn cp_set_label(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let t = cx.to_string(arg(args, 0))?.to_string();
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuComputePipeline)?;
        if let Some(x) = s.compute_pipelines.get_mut(&id) { x.label = t; }
        Ok(JsValue::UNDEFINED)
    })
}
