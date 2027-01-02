#![forbid(unsafe_code)]

//! `GPURenderPipeline`, `GPUComputePipeline`, `create*PipelineAsync`, and `getBindGroupLayout`.

use std::sync::Arc;

use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsException, JsValue, ObjId};
use makepad_web_types::{
    GpuBindGroupLayoutEntry, GpuBlendFactor, GpuBlendOperation, GpuColorTargetState, GpuColorWrite, GpuCompareFunction,
    GpuComputePipelineDesc, GpuComputePipelineId, GpuCullMode, GpuDepthStencilState, GpuError,
    GpuFrontFace, GpuIndexFormat, GpuPrimitiveTopology, GpuRenderPipelineDesc, GpuRenderPipelineId, GpuShaderId, GpuShaderStage,
    GpuStencilFaceState, GpuStencilOperation, GpuVertexAttribute, GpuVertexBufferLayout, GpuVertexFormat, GpuVertexStepMode,
    GpuTextureAspect, GpuTextureFormat, GpuTextureSampleType, HandleSlab,
};

use crate::adapter_device::{record_device_error, record_gpu_error, DeviceState};
use crate::bind_groups::BindGroupLayoutState;
use crate::draw_inputs::PipelineInputs;
use crate::layout_compat::{
    check_layout_compat, check_storage_texture_formats, explicit_layout_groups, pick_entry_point, synthesize_auto_layouts,
    GroupAccess, StageUse,
};
use crate::passes::AttachmentState;
use crate::resources::{check_format_feature, ShaderModuleState};
use crate::limit_checks::{check_color_targets, check_layout_groups, check_vertex_state};
use crate::constants::COLOR_WRITE_ALL;
use crate::format_caps::{self, FormatFeatures};
use crate::helpers::{
    label_accessor, arg, collect_sequence, method, opt_bool, opt_f32, opt_i32, opt_label, opt_str,
    opt_u32, pipeline_error_object, prop, read_number_record, rejected_promise, req_u32, resolved_promise,
    to_u64_enforced, with_state,
};
use crate::parse::{parse_blend_state, parse_stencil_face, DescriptorEnum};
use crate::{creation_result, GpuErrorKind, HostClass, WebGpuHostState};

/// The pipeline whose automatic layout a bind group layout came from. Render and compute
/// pipelines number their handles apart.
pub(crate) type ExclusivePipeline = (HostClass, u64);

/// Immutable group layouts shared with encoders that have this pipeline set.
pub(crate) struct PipelineGroups {
    pub exclusive_pipeline: Option<ExclusivePipeline>,
    pub entries: Vec<Vec<GpuBindGroupLayoutEntry>>,
    pub access: Vec<GroupAccess>,
}

type Layout = (Vec<Vec<GpuBindGroupLayoutEntry>>, Vec<GroupAccess>);

impl PipelineGroups {
    fn new((entries, access): Layout, explicit: Option<u64>, pipeline: ExclusivePipeline) -> Arc<Self> {
        Arc::new(Self { entries, access, exclusive_pipeline: explicit.is_none().then_some(pipeline) })
    }
}

pub(crate) struct RenderPipelineState {
    pub device_id: u64,
    pub device_obj: ObjId,
    pub backend_id: Option<GpuRenderPipelineId>,
    pub groups: Arc<PipelineGroups>,
    pub inputs: Arc<PipelineInputs>,
    pub attachments: AttachmentState,
    pub writes_depth: bool,
    pub writes_stencil: bool,
    pub valid: bool,
    pub label: String,
}

pub(crate) struct ComputePipelineState {
    pub device_id: u64,
    pub device_obj: ObjId,
    pub backend_id: Option<GpuComputePipelineId>,
    pub groups: Arc<PipelineGroups>,
    pub valid: bool,
    pub label: String,
}

/// The three programmable stages have the same WebIDL conversion order.
#[derive(Default)]
struct StageDescriptor {
    module: Option<u64>,
    entry: Option<String>,
    constants: Vec<(String, f64)>,
}

impl StageDescriptor {
    fn parse(cx: &mut JsContext<'_>, value: JsValue) -> JsResult<Self> {
        let module = prop(cx, value, "module")?;
        let module = Some(HostClass::GpuShaderModule.receiver(cx, module)?);
        let entry = opt_str(cx, value, "entryPoint")?;
        let constants = prop(cx, value, "constants")?;
        Ok(Self { module, entry, constants: read_number_record(cx, constants)? })
    }

    fn resolve<'a>(&self, modules: &'a HandleSlab<ShaderModuleState>, device: u64, stage: GpuShaderStage) -> StageUse<'a> {
        let m = self.module.and_then(|id| modules.get(&id));
        StageUse {
            shader: m.filter(|m| m.device_id == device).and_then(|m| m.backend_id),
            access: m.map(|m| &m.texture_access),
            entry: m.and_then(|m| pick_entry_point(&m.reflection.entry_points, stage, self.entry.as_deref())),
        }
    }
}

fn pipeline_descriptor(cx: &mut JsContext<'_>, this: JsValue, desc: JsValue, kind: &str) -> JsResult<(u64, String, Option<u64>)> {
    let device = HostClass::GpuDevice.receiver(cx, this)?;
    if desc.is_nullish() {
        return Err(cx.vm.type_error(&format!("create{kind}Pipeline requires a GPU{kind}PipelineDescriptor")));
    }
    let label = opt_label(cx, desc)?;
    let layout = prop(cx, desc, "layout")?;
    let explicit = if layout.is_string() && cx.to_string(layout)?.as_ref() == "auto" {
        None
    } else if !layout.is_nullish() {
        Some(HostClass::GpuPipelineLayout.receiver(cx, layout)?)
    } else {
        return Err(cx.vm.type_error(&format!("GPU{kind}PipelineDescriptor.layout is required")));
    };
    Ok((device, label, explicit))
}

/// Keep a successfully built layout even when later checks invalidate the pipeline.
/// Synthesis and storage format errors precede descriptor errors, then device limits.
fn pipeline_layout(
    s: &WebGpuHostState, device: u64, explicit: Option<u64>, stages: &[StageUse<'_>], descriptor_error: Option<&str>,
) -> (Layout, Option<String>) {
    let dev = s.devices.get(&device);
    let layout = if let Some(id) = explicit {
        explicit_layout_groups(s, id)
    } else {
        let (groups, access) = match synthesize_auto_layouts(stages, dev.map_or(0, |d| d.limits.max_bind_groups)) {
            Ok(layout) => layout,
            Err(msg) => return (Layout::default(), Some(msg)),
        };
        let feat = dev.map(|d| FormatFeatures::of(&d.features)).unwrap_or_default();
        for (group, access) in groups.iter().zip(&access) {
            if let Err(msg) = check_storage_texture_formats(group, access, feat) {
                return (Layout::default(), Some(msg));
            }
        }
        (groups, access)
    };
    let (groups, access) = &layout;
    let error = descriptor_error.map(str::to_string).or_else(|| match explicit {
        Some(id) if !s.pipeline_layouts.get(&id).is_some_and(|l| l.valid && l.device_id == device) => {
            Some("Invalid GPUPipelineLayout or one of another device".into())
        }
        Some(_) => stages.iter().try_for_each(|stage| check_layout_compat(groups, access, stage)).err(),
        None => check_layout_groups(groups, access, &dev?.limits).err(),
    });
    (layout, error)
}

/// Whether a depth-stencil state writes stencil: a non-zero write mask and a non-`keep` operation
/// on a face the cull mode keeps.
fn writes_stencil(ds: &GpuDepthStencilState, cull: GpuCullMode) -> bool {
    let writes = |f: &GpuStencilFaceState| [f.fail_op, f.depth_fail_op, f.pass_op].iter().any(|&op| op != GpuStencilOperation::Keep);
    ds.format.has_stencil() && ds.stencil_write_mask != 0
        && (cull != GpuCullMode::Front && writes(&ds.stencil_front) || cull != GpuCullMode::Back && writes(&ds.stencil_back))
}

fn check_render_state(desc: &GpuRenderPipelineDesc, features: &[&str]) -> Result<(), String> {
    use GpuPrimitiveTopology::*;
    use GpuTextureFormat::*;
    let enabled = |name: &str| features.contains(&name);
    if desc.strip_index_format.is_some() && !matches!(desc.topology, LineStrip | TriangleStrip) {
        return Err("stripIndexFormat requires a strip topology".into());
    }
    if desc.unclipped_depth && !enabled("depth-clip-control") {
        return Err("unclippedDepth requires depth-clip-control".into());
    }
    if let Some(ds) = &desc.depth_stencil {
        if !ds.format.is_depth_stencil() {
            return Err("depthStencil.format must be a depth or stencil format".into());
        }
        if !ds.format.has_depth() && (ds.depth_write_enabled || ds.depth_compare != GpuCompareFunction::Always) {
            return Err("Depth testing and writing require a depth aspect".into());
        }
        if !ds.format.has_stencil() && [ds.stencil_front, ds.stencil_back].iter().any(|f| *f != GpuStencilFaceState::default()) {
            return Err("Stencil testing and writing require a stencil aspect".into());
        }
        if !matches!(desc.topology, TriangleList | TriangleStrip)
            && (ds.depth_bias != 0 || ds.depth_bias_slope_scale != 0.0 || ds.depth_bias_clamp != 0.0)
        {
            return Err("Depth bias requires a triangle topology".into());
        }
    } else if desc.color_targets.iter().all(Option::is_none) {
        return Err("A render pipeline needs at least one attachment".into());
    }
    if !matches!(desc.sample_count, 1 | 4) {
        return Err("multisample.count must be 1 or 4".into());
    }
    let feat = FormatFeatures::of(features);
    let blendable = |format| match format {
        R32Float | Rg32Float | Rgba32Float => enabled("float32-blendable"),
        _ => format_caps::binds_as(format, GpuTextureAspect::All, GpuTextureSampleType::Float, feat),
    };
    if desc.alpha_to_coverage {
        let first = desc.color_targets.first().copied().flatten();
        if desc.sample_count == 1 || !first.is_some_and(|t| blendable(t.format) && matches!(t.format,
            Rgba8Unorm | Rgba8UnormSrgb | Bgra8Unorm | Bgra8UnormSrgb | Rgba16Float | Rgb10a2Unorm | Rgba32Float))
        {
            return Err("Alpha-to-coverage requires multisampling and a blendable first target with alpha".into());
        }
    }
    for target in desc.color_targets.iter().flatten() {
        if !format_caps::color_renderable(target.format, feat) {
            return Err(format!("Color target format {:?} is not renderable", target.format));
        }
        let Some(blend) = target.blend else { continue };
        if !blendable(target.format) {
            return Err(format!("Color target format {:?} does not support blending", target.format));
        }
        for component in [blend.color, blend.alpha] {
            if matches!(component.operation, GpuBlendOperation::Min | GpuBlendOperation::Max)
                && (component.src_factor != GpuBlendFactor::One || component.dst_factor != GpuBlendFactor::One)
            {
                return Err("Min and max blending require both factors to be one".into());
            }
        }
    }
    Ok(())
}

enum PipelineFailure {
    Validation(String),
    Backend(GpuError),
}

struct CreatedPipeline {
    value: JsValue,
    device: u64,
    lost: bool,
    error: Option<PipelineFailure>,
}

fn build_pipeline<Id>(
    device: Option<&mut DeviceState>,
    stage: &StageUse<'_>,
    missing: &str,
    validation: Option<String>,
    create: impl FnOnce(&mut DeviceState, GpuShaderId, String) -> Result<Id, GpuError>,
) -> (Option<Id>, Option<PipelineFailure>) {
    if let Some(msg) = validation {
        return (None, Some(PipelineFailure::Validation(msg)));
    }
    let Some((shader, entry)) = stage.shader.zip(stage.entry) else {
        return (None, Some(PipelineFailure::Validation(missing.into())));
    };
    let Some(device) = device else { return (None, None) };
    match create(device, shader, entry.name.clone()) {
        Ok(id) => (Some(id), None),
        Err(e) => (None, Some(PipelineFailure::Backend(e))),
    }
}

/// Sync creation reports failures on its device. Async creation rejects with
/// a GPUPipelineError or WebIDL exception, but resolves on a lost device.
fn settle_pipeline(cx: &mut JsContext<'_>, made: JsResult<CreatedPipeline>, is_async: bool) -> JsResult<JsValue> {
    let CreatedPipeline { value, device, lost, error } = match made {
        Err(JsException::Thrown(e)) if is_async => return rejected_promise(cx, e),
        other => other?,
    };
    if !is_async {
        match error {
            Some(PipelineFailure::Backend(e)) => record_gpu_error(cx, device, e)?,
            Some(PipelineFailure::Validation(msg)) => record_device_error(cx, device, GpuErrorKind::Validation, &msg)?,
            None => {}
        }
        return Ok(value);
    }
    let (reason, msg) = match error {
        Some(PipelineFailure::Backend(e @ GpuError::ContextLost(_))) => {
            record_gpu_error(cx, device, e)?;
            return resolved_promise(cx, value);
        }
        _ if lost => return resolved_promise(cx, value),
        None => return resolved_promise(cx, value),
        Some(PipelineFailure::Backend(GpuError::OutOfMemory(m) | GpuError::QuotaExceeded(m))) => ("internal", m),
        Some(PipelineFailure::Backend(e)) => ("validation", e.to_string()),
        Some(PipelineFailure::Validation(msg)) => ("validation", msg),
    };
    let e = with_state(cx, |vm, s| Ok(pipeline_error_object(vm, s, reason, &msg)))?;
    rejected_promise(cx, e)
}

pub(crate) fn install(vm: &mut Vm, state: &mut WebGpuHostState) {
    let rp = state.proto(HostClass::GpuRenderPipeline);
    label_accessor!(vm, state, GpuRenderPipeline, render_pipelines.label);
    method(vm, rp, "getBindGroupLayout", 1, pipeline_get_bgl::<false>);

    let cp = state.proto(HostClass::GpuComputePipeline);
    label_accessor!(vm, state, GpuComputePipeline, compute_pipelines.label);
    method(vm, cp, "getBindGroupLayout", 1, pipeline_get_bgl::<true>);
}

fn create_render_pipeline(cx: &mut JsContext<'_>, this: JsValue, desc: JsValue) -> JsResult<CreatedPipeline> {
    let (dev_id, label, explicit_pl) = pipeline_descriptor(cx, this, desc, "Render")?;

    // Vertex stage
    let vert_v = prop(cx, desc, "vertex")?;
    if vert_v.is_nullish() {
        return Err(cx.vm.type_error("GPURenderPipelineDescriptor.vertex is required"));
    }
    let vertex = StageDescriptor::parse(cx, vert_v)?;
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
            let step_mode = GpuVertexStepMode::member(cx, vb_v, "stepMode")?
                .unwrap_or(GpuVertexStepMode::Vertex);
            let mut attributes = Vec::new();
            let attrs_v = prop(cx, vb_v, "attributes")?;
            if attrs_v.is_nullish() {
                return Err(cx.vm.type_error("GPUVertexBufferLayout.attributes is required"));
            }
            for attr_v in collect_sequence(cx, attrs_v)? {
                let format = GpuVertexFormat::named_member(cx, attr_v, "format", "vertex format")?
                    .ok_or_else(|| cx.vm.type_error("vertex attribute format is required"))?;
                let off_v = prop(cx, attr_v, "offset")?;
                let offset = to_u64_enforced(cx, off_v, "offset")?;
                let shader_location = req_u32(cx, attr_v, "shaderLocation")?;
                attributes.push(GpuVertexAttribute { format, offset, shader_location });
            }
            vertex_buffers.push(GpuVertexBufferLayout { array_stride, step_mode, attributes });
        }
    }

    // Primitive state
    let prim_v = prop(cx, desc, "primitive")?;
    let topology = GpuPrimitiveTopology::member(cx, prim_v, "topology")?
        .unwrap_or(GpuPrimitiveTopology::TriangleList);
    let strip_index_format = GpuIndexFormat::member(cx, prim_v, "stripIndexFormat")?;
    let front_face = GpuFrontFace::member(cx, prim_v, "frontFace")?.unwrap_or(GpuFrontFace::Ccw);
    let cull_mode = GpuCullMode::member(cx, prim_v, "cullMode")?.unwrap_or(GpuCullMode::None);
    let unclipped_depth = opt_bool(cx, prim_v, "unclippedDepth", false)?;

    // Keep validation errors that would be lost to descriptor defaults or narrowing.
    // Finish WebIDL conversion first so that a later TypeError still takes precedence.
    let mut descriptor_error = None;
    let ds_v = prop(cx, desc, "depthStencil")?;
    let depth_stencil = if ds_v.is_nullish() {
        None
    } else {
        let format = GpuTextureFormat::named_member(cx, ds_v, "format", "depthStencil format")?
            .ok_or_else(|| cx.vm.type_error("depthStencil.format is required"))?;
        check_format_feature(cx, dev_id, format)?;
        let write_v = prop(cx, ds_v, "depthWriteEnabled")?;
        let depth_write_enabled = cx.vm.truthy(write_v);
        let compare = GpuCompareFunction::member(cx, ds_v, "depthCompare")?;
        let depth_compare = compare.unwrap_or(GpuCompareFunction::Always);
        let sf_v = prop(cx, ds_v, "stencilFront")?;
        let sb_v = prop(cx, ds_v, "stencilBack")?;
        let stencil_front = parse_stencil_face(cx, sf_v)?;
        let stencil_back = parse_stencil_face(cx, sb_v)?;
        if format.has_depth() {
            let depth_fail = stencil_front.depth_fail_op != GpuStencilOperation::Keep
                || stencil_back.depth_fail_op != GpuStencilOperation::Keep;
            if write_v.is_undefined() {
                descriptor_error = Some("depthWriteEnabled is required for a depth format");
            } else if compare.is_none() && (depth_write_enabled || depth_fail) {
                descriptor_error = Some("depthCompare is required for depth writes or a stencil depth-fail operation");
            }
        }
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
    let mut target_formats = Vec::new();
    let (fragment, color_targets) = if frag_v.is_nullish() {
        (StageDescriptor::default(), Vec::new())
    } else {
        let fragment = StageDescriptor::parse(cx, frag_v)?;
        let mut targets = Vec::new();
        let targets_v = prop(cx, frag_v, "targets")?;
        if targets_v.is_nullish() {
            return Err(cx.vm.type_error("GPUFragmentState.targets is required"));
        }
        for t_v in collect_sequence(cx, targets_v)? {
            if t_v.is_nullish() {
                target_formats.push(None);
                targets.push(None);
                continue;
            }
            let format = GpuTextureFormat::named_member(cx, t_v, "format", "target format")?
                .ok_or_else(|| cx.vm.type_error("fragment target format is required"))?;
            check_format_feature(cx, dev_id, format)?;
            let blend_v = prop(cx, t_v, "blend")?;
            let blend = parse_blend_state(cx, blend_v)?;
            let mask = opt_u32(cx, t_v, "writeMask", COLOR_WRITE_ALL)?;
            if mask & !COLOR_WRITE_ALL != 0 {
                descriptor_error = Some("writeMask contains unknown color bits");
            }
            let write_mask = GpuColorWrite(mask as u8);
            target_formats.push(Some(format));
            targets.push(Some(GpuColorTargetState { format, blend, write_mask }));
        }
        (fragment, targets)
    };

    let dev_obj = this.as_obj().unwrap();
    let writes_depth = depth_stencil.as_ref().is_some_and(|d| d.depth_write_enabled && d.format.has_depth());
    let stencil_writes = depth_stencil.as_ref().is_some_and(|d| writes_stencil(d, cull_mode));
    with_state(cx, |vm, s| {
        let lost = s.devices.get(&dev_id).is_none_or(|d| d.destroyed || d.lost_settled);
        let stages = [
            vertex.resolve(&s.shader_modules, dev_id, GpuShaderStage::VERTEX),
            fragment.resolve(&s.shader_modules, dev_id, GpuShaderStage::FRAGMENT),
        ];
        let used = if fragment.module.is_some() { &stages[..] } else { &stages[..1] };
        let (layout, mut error) = pipeline_layout(s, dev_id, explicit_pl, used, descriptor_error);
        if let (None, Some(dev)) = (&error, s.devices.get(&dev_id)) {
            error = check_vertex_state(&vertex_buffers, layout.0.len(), &dev.limits)
                .and_then(|()| check_color_targets(&target_formats, &dev.limits))
                .err();
        }
        if error.is_none() && fragment.module.is_some() && stages[1].shader.is_none() {
            error = Some("Invalid fragment GPUShaderModule".to_string());
        }
        let inputs = Arc::new(PipelineInputs::new(topology, strip_index_format, &vertex_buffers));
        let attachments = AttachmentState::new(target_formats, depth_stencil.as_ref().map(|d| d.format), sample_count);
        let (backend_id, error) = build_pipeline(
            s.devices.get_mut(&dev_id), &stages[0], "Invalid vertex GPUShaderModule", error,
            |dev, shader, vertex_entry| {
                let rdesc = GpuRenderPipelineDesc {
                    shader,
                    fragment_shader: stages[1].shader,
                    vertex_entry,
                    fragment_entry: stages[1].entry.map(|e| e.name.clone()),
                    vertex_constants: vertex.constants,
                    fragment_constants: fragment.constants,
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
                    depth_slots: 0,
                    label: (!label.is_empty()).then(|| label.clone()),
                };
                check_render_state(&rdesc, &dev.features).map_err(GpuError::Validation)?;
                dev.backend.create_render_pipeline(rdesc)
            },
        );
        let (id, obj) = s.fresh_host(vm, HostClass::GpuRenderPipeline, vec![this]);
        s.render_pipelines.insert(
            id,
            RenderPipelineState {
                device_id: dev_id,
                device_obj: dev_obj,
                backend_id,
                groups: PipelineGroups::new(layout, explicit_pl, (HostClass::GpuRenderPipeline, id)),
                inputs,
                attachments,
                writes_depth,
                writes_stencil: stencil_writes,
                valid: error.is_none(),
                label,
            },
        );
        Ok(CreatedPipeline { value: JsValue::from_obj(obj), device: dev_id, lost, error })
    })
}

pub(crate) fn device_create_render_pipeline<const ASYNC: bool>(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let made = create_render_pipeline(cx, this, arg(args, 0));
    settle_pipeline(cx, made, ASYNC)
}

fn create_compute_pipeline(cx: &mut JsContext<'_>, this: JsValue, desc: JsValue) -> JsResult<CreatedPipeline> {
    let (dev_id, label, explicit_pl) = pipeline_descriptor(cx, this, desc, "Compute")?;

    let comp_v = prop(cx, desc, "compute")?;
    if comp_v.is_nullish() {
        return Err(cx.vm.type_error("GPUComputePipelineDescriptor.compute is required"));
    }
    let compute = StageDescriptor::parse(cx, comp_v)?;

    let dev_obj = this.as_obj().unwrap();
    with_state(cx, |vm, s| {
        let lost = s.devices.get(&dev_id).is_none_or(|d| d.destroyed || d.lost_settled);
        let stage = compute.resolve(&s.shader_modules, dev_id, GpuShaderStage::COMPUTE);
        let (layout, mut error) = pipeline_layout(s, dev_id, explicit_pl, std::slice::from_ref(&stage), None);
        // Without constants the module's sizes are the pipeline's: checked against the device's
        // limit here; constants can resize its arrays, so then the backend checks what they set.
        let max = s.devices.get(&dev_id).map_or(u32::MAX, |d| d.limits.max_compute_workgroup_storage_size);
        if let Some(e) = stage.entry.filter(|e| error.is_none() && compute.constants.is_empty() && e.workgroup_storage_size > max) {
            error = Some(format!("Entry point '{}' uses {} bytes of workgroup storage, over maxComputeWorkgroupStorageSize ({max})",
                e.name, e.workgroup_storage_size));
        }
        let (backend_id, error) = build_pipeline(
            s.devices.get_mut(&dev_id), &stage, "Invalid compute GPUShaderModule", error,
            |dev, shader, entry_point| {
                dev.backend.create_compute_pipeline(GpuComputePipelineDesc {
                    shader,
                    entry_point,
                    constants: compute.constants,
                    label: (!label.is_empty()).then(|| label.clone()),
                })
            },
        );
        let (id, obj) = s.fresh_host(vm, HostClass::GpuComputePipeline, vec![this]);
        s.compute_pipelines.insert(
            id,
            ComputePipelineState {
                device_id: dev_id,
                device_obj: dev_obj,
                backend_id,
                groups: PipelineGroups::new(layout, explicit_pl, (HostClass::GpuComputePipeline, id)),
                valid: error.is_none(),
                label,
            },
        );
        Ok(CreatedPipeline { value: JsValue::from_obj(obj), device: dev_id, lost, error })
    })
}

pub(crate) fn device_create_compute_pipeline<const ASYNC: bool>(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let made = create_compute_pipeline(cx, this, arg(args, 0));
    settle_pipeline(cx, made, ASYNC)
}

fn pipeline_get_bgl<const COMPUTE: bool>(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let index = cx.to_uint32(arg(args, 0))?;
    let (dev_id, value, error) = with_state(cx, |vm, s| {
        let (dev_id, dev_obj, groups) = if COMPUTE {
            let id = s.receiver_id(vm, this, HostClass::GpuComputePipeline)?;
            let p = s.compute_pipelines.get(&id).ok_or_else(|| vm.type_error("Invalid GPUComputePipeline"))?;
            (p.device_id, p.device_obj, &p.groups)
        } else {
            let id = s.receiver_id(vm, this, HostClass::GpuRenderPipeline)?;
            let p = s.render_pipelines.get(&id).ok_or_else(|| vm.type_error("Invalid GPURenderPipeline"))?;
            (p.device_id, p.device_obj, &p.groups)
        };
        let max_groups = s.devices.get(&dev_id).map_or(4, |d| d.limits.max_bind_groups);
        let valid = index < max_groups;
        let (entries, access, exclusive_pipeline) = if valid {
            let entries = groups.entries.get(index as usize).cloned().unwrap_or_default();
            let access = groups.access.get(index as usize).cloned().unwrap_or_default();
            (entries, access, groups.exclusive_pipeline)
        } else {
            (Vec::new(), GroupAccess::new(), None)
        };
        let id = s.bind_group_layouts.reserve();
        s.bind_group_layouts.insert(
            id,
            BindGroupLayoutState { device_id: dev_id, exclusive_pipeline, entries, access, valid, label: String::new() },
        );
        let obj = s.alloc_host(vm, HostClass::GpuBindGroupLayout, id, vec![JsValue::from_obj(dev_obj)]);
        let error = (!valid).then(|| format!("Bind group index {index} >= maxBindGroups {max_groups}"));
        Ok((dev_id, JsValue::from_obj(obj), error))
    })?;
    creation_result(cx, dev_id, value, error.map(GpuError::Validation))
}
