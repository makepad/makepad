#![forbid(unsafe_code)]

//! `GPURenderPassEncoder` and `GPUComputePassEncoder`.

use std::collections::HashMap;

use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue, ObjId};
use makepad_web_types::{
    GpuBufferId, GpuBufferUsage, GpuColorAttachment, GpuCommand, GpuComputePassCmd, GpuDepthStencilAttachment,
    GpuIndexFormat, GpuRenderPassCmd, GpuTextureFormat,
};

use crate::adapter_device::DeviceState;
use crate::bind_groups::BindGroupState;
use crate::buffer::BufferState;
use crate::draw_inputs::{index_bytes, DrawInputs, DrawReach};
use crate::encoders_queue::{encoder_call, parse_dynamic_offsets, EncoderValidation, ProgrammableBindings};
use crate::helpers::{label_accessor, arg, collect_sequence, method, retain, to_i32_enforced, to_u32_enforced, to_u64_enforced, with_state};
use crate::parse::{parse_color, DescriptorEnum};
use crate::pipelines_bind::{ComputePipelineState, RenderPipelineState};
use crate::render_bundle::RenderBundleState;
use crate::{HostClass, WebGpuHostState};

/// What a render pass, render bundle or render pipeline draws into: its color formats (`None` an
/// empty slot, trailing ones dropped), depth-stencil format and sample count. A pipeline or
/// bundle runs in a pass only with an equal one (WebGPU "attachment state").
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct AttachmentState {
    pub colors: Vec<Option<GpuTextureFormat>>,
    pub depth_stencil: Option<GpuTextureFormat>,
    pub sample_count: u32,
}

impl AttachmentState {
    pub(crate) fn new(mut colors: Vec<Option<GpuTextureFormat>>, depth_stencil: Option<GpuTextureFormat>, sample_count: u32) -> Self {
        while colors.last() == Some(&None) {
            colors.pop();
        }
        Self { colors, depth_stencil, sample_count }
    }
}

/// A render pipeline set in a pass or bundle that draws into `att` with the read-only flags `ro`
/// (depth, stencil): the same attachment state, and no depth or stencil writes a flag forbids.
fn check_pipeline_fits(p: &RenderPipelineState, att: &AttachmentState, ro: [bool; 2]) -> Result<(), String> {
    if p.attachments != *att {
        return Err(format!("The pipeline's attachments {:?} do not match the pass or bundle's {att:?}", p.attachments));
    }
    if ro[0] && p.writes_depth || ro[1] && p.writes_stencil {
        return Err("The pipeline writes a depth or stencil aspect that is read-only here".into());
    }
    Ok(())
}

/// GPURenderCommandsMixin. Both pass and bundle encoders retain the resources their
/// commands name and keep the first validation failure for finish().
#[derive(Default)]
pub(crate) struct RenderCommands {
    pub device_id: u64,
    pub attachments: AttachmentState,
    /// Depth and stencil read-only flags.
    pub read_only: [bool; 2],
    pub commands: Vec<GpuRenderPassCmd>,
    pub bindings: ProgrammableBindings,
    pub inputs: DrawInputs,
    pub validation: EncoderValidation,
    pub ended: bool,
    pub label: String,
}

impl RenderCommands {
    pub(crate) fn flush(&mut self, groups: &HashMap<u64, BindGroupState>) {
        self.commands.extend(self.bindings.flush(groups).map(GpuRenderPassCmd::SetBindings));
    }
}

pub(crate) struct RenderPassState {
    pub render: RenderCommands,
    pub encoder_id: u64,
    pub color_attachments: Vec<GpuColorAttachment>,
    pub depth_stencil_attachment: Option<GpuDepthStencilAttachment>,
    pub extent: (u32, u32),
    /// The pass's maxDrawCount, bounded by device policy. Includes bundle replays.
    pub remaining_draws: u32,
    /// The pass's `occlusionQuerySet`: its buffer and query count.
    pub occlusion_set: Option<(GpuBufferId, u32)>,
    /// The queries the pass has begun, and the one open now.
    pub occlusion_used: Vec<u32>,
    pub occlusion_open: Option<u32>,
}

fn reserve_draws(remaining: &mut u32, count: u32) -> Result<(), String> {
    *remaining = remaining.checked_sub(count)
        .ok_or_else(|| "Render pass exceeds maxDrawCount or the device draw limit".to_string())?;
    Ok(())
}

pub(crate) struct ComputePassState {
    pub device_id: u64,
    pub encoder_id: u64,
    pub commands: Vec<GpuComputePassCmd>,
    pub bindings: ProgrammableBindings,
    pub validation: EncoderValidation,
    pub ended: bool,
    pub dispatch_count: u32,
    pub label: String,
}

pub(crate) fn install(vm: &mut Vm, state: &mut WebGpuHostState) {
    let rp = state.proto(HostClass::GpuRenderPassEncoder);
    label_accessor!(vm, state, GpuRenderPassEncoder, render_passes.render.label);
    install_render_commands::<false>(vm, rp);
    method(vm, rp, "executeBundles", 1, rp_execute_bundles);
    method(vm, rp, "beginOcclusionQuery", 1, rp_begin_occlusion_query);
    method(vm, rp, "endOcclusionQuery", 0, rp_end_occlusion_query);
    method(vm, rp, "end", 0, rp_end);

    let cp = state.proto(HostClass::GpuComputePassEncoder);
    label_accessor!(vm, state, GpuComputePassEncoder, compute_passes.label);
    method(vm, cp, "setPipeline", 1, cp_set_pipeline);
    method(vm, cp, "setBindGroup", 2, cp_set_bind_group);
    method(vm, cp, "dispatchWorkgroups", 1, cp_dispatch);
    method(vm, cp, "dispatchWorkgroupsIndirect", 2, cp_dispatch_indirect);
    method(vm, cp, "end", 0, cp_end);
}

pub(crate) fn install_render_commands<const BUNDLE: bool>(vm: &mut Vm, proto: ObjId) {
    method(vm, proto, "setPipeline", 1, set_pipeline::<BUNDLE>);
    method(vm, proto, "setBindGroup", 2, set_bind_group::<BUNDLE>);
    method(vm, proto, "setVertexBuffer", 2, set_vertex_buffer::<BUNDLE>);
    method(vm, proto, "setIndexBuffer", 2, set_index_buffer::<BUNDLE>);
    if !BUNDLE {
        method(vm, proto, "setViewport", 6, rp_set_viewport);
        method(vm, proto, "setScissorRect", 4, rp_set_scissor_rect);
        method(vm, proto, "setBlendConstant", 1, rp_set_blend_constant);
        method(vm, proto, "setStencilReference", 1, rp_set_stencil_reference);
    }
    method(vm, proto, "draw", 1, draw::<BUNDLE>);
    method(vm, proto, "drawIndexed", 1, draw_indexed::<BUNDLE>);
    method(vm, proto, "drawIndirect", 2, draw_indirect::<BUNDLE, false>);
    method(vm, proto, "drawIndexedIndirect", 2, draw_indirect::<BUNDLE, true>);
}

/// Records on open render pass `pid` what `f` returns: a command, or an error that invalidates
/// the pass. An ended pass is a validation error at the call (WebGPU "validate the encoder state").
fn rp_record(
    cx: &mut JsContext<'_>,
    pid: u64,
    build: impl FnOnce(&mut RenderPassState, &HashMap<u64, RenderBundleState>) -> Result<Option<GpuRenderPassCmd>, String>,
) -> JsResult<JsValue> {
    encoder_call(cx, |s| {
        let p = s.render_passes.get_mut(&pid)?;
        if p.render.ended { return Some((p.render.device_id, "RenderPassEncoder already ended")); }
        let result = build(p, &s.render_bundles);
        p.render.validation.record(&mut p.render.commands, result);
        None
    })
}

fn rp_begin_occlusion_query(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let pid = HostClass::GpuRenderPassEncoder.receiver(cx, this)?;
    let index = to_u32_enforced(cx, arg(args, 0), "queryIndex")?;
    rp_record(cx, pid, |p, _| {
        let Some((set, count)) = p.occlusion_set else {
            return Err("beginOcclusionQuery needs the pass's occlusionQuerySet".into());
        };
        if p.occlusion_open.is_some() {
            return Err("beginOcclusionQuery while another occlusion query is open".into());
        }
        if index >= count {
            return Err(format!("occlusion query {index} is past the query set's {count}"));
        }
        if p.occlusion_used.contains(&index) {
            return Err(format!("occlusion query {index} was already written in this pass"));
        }
        p.occlusion_used.push(index);
        p.occlusion_open = Some(index);
        Ok(Some(GpuRenderPassCmd::BeginOcclusionQuery { set, index }))
    })
}

fn rp_end_occlusion_query(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let pid = HostClass::GpuRenderPassEncoder.receiver(cx, this)?;
    rp_record(cx, pid, |p, _| match p.occlusion_open.take() {
        Some(_) => Ok(Some(GpuRenderPassCmd::EndOcclusionQuery)),
        None => Err("endOcclusionQuery without an open occlusion query".into()),
    })
}

/// A pass checks its receiver first. A bundle checks after converting the command's
/// arguments. Keep that observable order even when conversion runs user script.
struct RenderCall {
    this: JsValue,
    pass: Option<u64>,
}

struct PassResources<'a, Pipeline> {
    devices: &'a HashMap<u64, DeviceState>,
    buffers: &'a HashMap<u64, BufferState>,
    pipelines: &'a HashMap<u64, Pipeline>,
    bind_groups: &'a HashMap<u64, BindGroupState>,
}

type RenderResources<'a> = PassResources<'a, RenderPipelineState>;

impl RenderCall {
    fn new(cx: &mut JsContext<'_>, this: JsValue, bundle: bool) -> JsResult<Self> {
        let pass = if bundle { None } else { Some(HostClass::GpuRenderPassEncoder.receiver(cx, this)?) };
        Ok(Self { this, pass })
    }

    fn record(
        self, cx: &mut JsContext<'_>, keep: JsValue, reach: Option<DrawReach>,
        command: impl FnOnce(&mut RenderCommands, &RenderResources<'_>) -> Result<Option<GpuRenderPassCmd>, String>,
    ) -> JsResult<JsValue> {
        let id = match self.pass {
            Some(id) => id,
            None => HostClass::GpuRenderBundleEncoder.receiver(cx, self.this)?,
        };
        retain(cx.vm, self.this, keep);
        encoder_call(cx, |s| {
            let (encoder, count) = if self.pass.is_some() {
                let p = s.render_passes.get_mut(&id)?;
                if reach.is_some() { p.render.flush(&s.bind_groups); }
                if p.render.ended { return Some((p.render.device_id, "RenderPassEncoder already ended")); }
                (&mut p.render, &mut p.remaining_draws)
            } else {
                let b = s.render_bundle_encoders.get_mut(&id)?;
                if b.render.ended { return Some((b.render.device_id, "GPURenderBundleEncoder is already finished")); }
                (&mut b.render, &mut b.draw_count)
            };
            let resources = RenderResources {
                devices: &s.devices, buffers: &s.buffers,
                pipelines: &s.render_pipelines, bind_groups: &s.bind_groups,
            };
            let result = (|| {
                if let Some(reach) = reach {
                    encoder.bindings.check(&s.bind_groups, &s.bind_group_layouts)?;
                    encoder.inputs.check(reach)?;
                    // Bundles count recorded draws before checking indirect data. A pass
                    // charges its remaining budget only for accepted commands.
                    if self.pass.is_none() {
                        let limit = s.devices.get(&encoder.device_id).map_or(0, |d| d.raw_limits.max_draws_per_frame);
                        if *count >= limit { return Err("Render bundle exceeds the device draw limit".into()); }
                        *count += 1;
                        encoder.flush(&s.bind_groups);
                    }
                }
                let cmd = command(encoder, &resources)?;
                if self.pass.is_some() && reach.is_some() { reserve_draws(count, 1)?; }
                Ok(cmd)
            })();
            encoder.validation.record(&mut encoder.commands, result);
            None
        })
    }
}

fn set_pipeline<const BUNDLE: bool>(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let call = RenderCall::new(cx, this, BUNDLE)?;
    let pipe_id = HostClass::GpuRenderPipeline.receiver(cx, arg(args, 0))?;
    call.record(cx, arg(args, 0), None, |encoder, resources| {
        let Some(p) = resources.pipelines.get(&pipe_id).filter(|p| p.valid && p.device_id == encoder.device_id) else {
            return Err("Invalid GPURenderPipeline or one of another device".into());
        };
        check_pipeline_fits(p, &encoder.attachments, encoder.read_only)?;
        encoder.bindings.set_pipeline(&p.groups);
        encoder.inputs.set_pipeline(&p.inputs);
        Ok(p.backend_id.map(GpuRenderPassCmd::SetPipeline))
    })
}

fn bind_group_args(cx: &mut JsContext<'_>, args: &[JsValue]) -> JsResult<(u32, Option<u64>, Vec<u32>)> {
    let index = to_u32_enforced(cx, arg(args, 0), "index")?;
    let group = arg(args, 1);
    let offsets = parse_dynamic_offsets(cx, args)?;
    let id = if group.is_nullish() { None } else { Some(HostClass::GpuBindGroup.receiver(cx, group)?) };
    Ok((index, id, offsets))
}

fn set_bind_group<const BUNDLE: bool>(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let call = RenderCall::new(cx, this, BUNDLE)?;
    let (index, group, offsets) = bind_group_args(cx, args)?;
    call.record(cx, arg(args, 1), None, |encoder, resources| {
        encoder.bindings.set_group(index, group, offsets, encoder.device_id, resources.bind_groups)?;
        Ok(None)
    })
}

fn range_args(cx: &mut JsContext<'_>, args: &[JsValue]) -> JsResult<(u64, Option<u64>)> {
    let offset = if arg(args, 2).is_undefined() { 0 } else { to_u64_enforced(cx, arg(args, 2), "offset")? };
    let size = if arg(args, 3).is_undefined() { None } else { Some(to_u64_enforced(cx, arg(args, 3), "size")?) };
    Ok((offset, size))
}

fn set_vertex_buffer<const BUNDLE: bool>(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let call = RenderCall::new(cx, this, BUNDLE)?;
    let slot = to_u32_enforced(cx, arg(args, 0), "slot")?;
    let buf = arg(args, 1);
    let id = if buf.is_nullish() { None } else { Some(HostClass::GpuBuffer.receiver(cx, buf)?) };
    let (offset, size) = range_args(cx, args)?;
    call.record(cx, buf, None, |encoder, resources| {
        let bound = vertex_range(resources, encoder.device_id, slot, id, offset, size)?;
        encoder.inputs.set_vertex(slot, bound.map(|(_, bytes)| bytes));
        Ok(bound.map(|(buffer, _)| GpuRenderPassCmd::SetVertexBuffer { slot, buffer, offset, size }))
    })
}

fn set_index_buffer<const BUNDLE: bool>(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let call = RenderCall::new(cx, this, BUNDLE)?;
    let id = HostClass::GpuBuffer.receiver(cx, arg(args, 0))?;
    let name = cx.to_string(arg(args, 1))?;
    let format = GpuIndexFormat::parse(&name).ok_or_else(|| {
        if BUNDLE { cx.vm.type_error("Invalid indexFormat") }
        else { cx.vm.type_error(&format!("Invalid indexFormat: {name}")) }
    })?;
    let (offset, size) = range_args(cx, args)?;
    call.record(cx, arg(args, 0), None, |encoder, resources| {
        let (buffer, bytes) = index_range(resources, encoder.device_id, id, format, offset, size)?;
        encoder.inputs.set_index(format, bytes);
        Ok(Some(GpuRenderPassCmd::SetIndexBuffer { buffer, format, offset, size }))
    })
}

fn rp_set_viewport(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let pid = HostClass::GpuRenderPassEncoder.receiver(cx, this)?;
    let mut values = [0.0; 6];
    for (i, value) in values.iter_mut().enumerate() {
        *value = cx.to_number(arg(args, i))? as f32;
        if !value.is_finite() {
            return Err(cx.vm.type_error("setViewport requires finite floats"));
        }
    }
    let [x, y, width, height, min_depth, max_depth] = values;
    let limit = with_state(cx, |_, s| {
        Ok(s.render_passes.get(&pid).and_then(|p| s.devices.get(&p.render.device_id)).map_or(0, |d| d.limits.max_texture_dimension_2d))
    })?;
    rp_record(cx, pid, |_, _| {
        // Viewports may extend outside the attachments. Test the sums before rounding to f32.
        let max = f64::from(limit);
        let fits = |offset: f32, size: f32| {
            (0.0..=max).contains(&f64::from(size)) && f64::from(offset) >= -2.0 * max
                && f64::from(offset) + f64::from(size) <= 2.0 * max - 1.0
        };
        if !fits(x, width) || !fits(y, height) {
            return Err("Viewport exceeds the device's viewport bounds".into());
        }
        if min_depth < 0.0 || min_depth > max_depth || max_depth > 1.0 {
            return Err("Viewport requires 0 <= minDepth <= maxDepth <= 1".into());
        }
        Ok(Some(GpuRenderPassCmd::SetViewport { x, y, width, height, min_depth, max_depth }))
    })
}

fn rp_set_scissor_rect(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let pid = HostClass::GpuRenderPassEncoder.receiver(cx, this)?;
    let x = to_u32_enforced(cx, arg(args, 0), "x")?;
    let y = to_u32_enforced(cx, arg(args, 1), "y")?;
    let width = to_u32_enforced(cx, arg(args, 2), "width")?;
    let height = to_u32_enforced(cx, arg(args, 3), "height")?;
    rp_record(cx, pid, |p, _| {
        if x.checked_add(width).is_none_or(|right| right > p.extent.0)
            || y.checked_add(height).is_none_or(|bottom| bottom > p.extent.1)
        {
            return Err("Scissor rectangle exceeds the render pass attachments".into());
        }
        Ok(Some(GpuRenderPassCmd::SetScissorRect { x, y, width, height }))
    })
}

fn rp_set_blend_constant(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let pid = HostClass::GpuRenderPassEncoder.receiver(cx, this)?;
    let c = parse_color(cx, arg(args, 0))?;
    rp_record(cx, pid, |_, _| Ok(Some(GpuRenderPassCmd::SetBlendConstant(c.map(|v| v as f32)))))
}

fn rp_set_stencil_reference(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let pid = HostClass::GpuRenderPassEncoder.receiver(cx, this)?;
    let reference = to_u32_enforced(cx, arg(args, 0), "reference")?;
    rp_record(cx, pid, |_, _| Ok(Some(GpuRenderPassCmd::SetStencilReference(reference))))
}

fn draw<const BUNDLE: bool>(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let call = RenderCall::new(cx, this, BUNDLE)?;
    let vertex_count = to_u32_enforced(cx, arg(args, 0), "vertexCount")?;
    let instance_count = if arg(args, 1).is_undefined() { 1 } else { to_u32_enforced(cx, arg(args, 1), "instanceCount")? };
    let first_vertex = if arg(args, 2).is_undefined() { 0 } else { to_u32_enforced(cx, arg(args, 2), "firstVertex")? };
    let first_instance = if arg(args, 3).is_undefined() { 0 } else { to_u32_enforced(cx, arg(args, 3), "firstInstance")? };
    let reach = DrawReach::vertices(first_vertex, vertex_count, first_instance, instance_count);
    call.record(cx, JsValue::UNDEFINED, Some(reach), |_, _| {
        Ok(Some(GpuRenderPassCmd::Draw { vertex_count, instance_count, first_vertex, first_instance }))
    })
}

fn draw_indexed<const BUNDLE: bool>(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let call = RenderCall::new(cx, this, BUNDLE)?;
    let index_count = to_u32_enforced(cx, arg(args, 0), "indexCount")?;
    let instance_count = if arg(args, 1).is_undefined() { 1 } else { to_u32_enforced(cx, arg(args, 1), "instanceCount")? };
    let first_index = if arg(args, 2).is_undefined() { 0 } else { to_u32_enforced(cx, arg(args, 2), "firstIndex")? };
    let base_vertex = if arg(args, 3).is_undefined() { 0 } else { to_i32_enforced(cx, arg(args, 3), "baseVertex")? };
    let first_instance = if arg(args, 4).is_undefined() { 0 } else { to_u32_enforced(cx, arg(args, 4), "firstInstance")? };
    let reach = DrawReach::indices(first_index, index_count, first_instance, instance_count);
    call.record(cx, JsValue::UNDEFINED, Some(reach), |_, _| {
        Ok(Some(GpuRenderPassCmd::DrawIndexed { index_count, instance_count, first_index, base_vertex, first_instance }))
    })
}

/// Pass and bundle encoders record the device's permission with the command. The
/// GPU can still change the indirect arguments before submission.
fn indirect_draw(s: &RenderResources<'_>, dev_id: u64, buf_id: u64, indirect_offset: u64, indexed: bool) -> Option<GpuRenderPassCmd> {
    let bytes = if indexed { 20 } else { 16 };
    let indirect_buffer = indirect_buffer(s.buffers, dev_id, buf_id, indirect_offset, bytes)?;
    let allow_first_instance = s.devices.get(&dev_id)?.features.contains(&"indirect-first-instance");
    Some(if indexed {
        GpuRenderPassCmd::DrawIndexedIndirect { indirect_buffer, indirect_offset, allow_first_instance }
    } else {
        GpuRenderPassCmd::DrawIndirect { indirect_buffer, indirect_offset, allow_first_instance }
    })
}

fn draw_indirect<const BUNDLE: bool, const INDEXED: bool>(
    cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue],
) -> JsResult<JsValue> {
    let call = RenderCall::new(cx, this, BUNDLE)?;
    let id = HostClass::GpuBuffer.receiver(cx, arg(args, 0))?;
    let offset = to_u64_enforced(cx, arg(args, 1), "indirectOffset")?;
    call.record(cx, arg(args, 0), Some(DrawReach::Indirect { indexed: INDEXED }), |encoder, resources| {
        indirect_draw(resources, encoder.device_id, id, offset, INDEXED)
            .map(Some).ok_or_else(|| "Invalid indirect draw buffer or offset".into())
    })
}

fn rp_execute_bundles(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let pid = HostClass::GpuRenderPassEncoder.receiver(cx, this)?;
    let items = collect_sequence(cx, arg(args, 0))?;
    let mut rb_ids = Vec::with_capacity(items.len());
    for item in items {
        rb_ids.push(HostClass::GpuRenderBundle.receiver(cx, item)?);
        retain(cx.vm, this, item);
    }
    rp_record(cx, pid, |pass, bundles| {
        let p = &mut pass.render;
        let dev_id = p.device_id;
        // Charge each replay before expanding its commands into the pass.
        for id in rb_ids {
            let Some(rb) = bundles.get(&id).filter(|rb| {
                rb.valid && rb.device_id == dev_id && rb.attachments == p.attachments
                    && (!p.read_only[0] || rb.read_only[0]) && (!p.read_only[1] || rb.read_only[1])
            }) else {
                return Err("Invalid GPURenderBundle, one of another device, or one of other attachments or read-only state".into());
            };
            reserve_draws(&mut pass.remaining_draws, rb.draw_count)?;
            p.commands.extend_from_slice(&rb.commands);
        }
        p.bindings = Default::default();
        p.inputs = Default::default();
        Ok(None)
    })
}

fn rp_end(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let pid = HostClass::GpuRenderPassEncoder.receiver(cx, this)?;
    encoder_call(cx, |s| {
        let pass = s.render_passes.get_mut(&pid)?;
        let render = &mut pass.render;
        if render.ended { return Some((render.device_id, "RenderPassEncoder.end() called twice")); }
        // Bind groups set after the last draw still count as used at submit.
        render.flush(&s.bind_groups);
        render.ended = true;
        let mut error = render.validation.finish("end");
        if pass.occlusion_open.is_some() {
            error.get_or_insert_with(|| "end() with an occlusion query open".into());
        }
        // Each query the pass writes reads zero unless a draw of it counts.
        let mut queries = std::mem::take(&mut pass.occlusion_used);
        queries.sort_unstable();
        let clears = pass.occlusion_set.into_iter().flat_map(|(buffer, _)| {
            queries.chunk_by(|a, b| a + 1 == *b).map(move |run| GpuCommand::ClearBuffer {
                buffer, offset: u64::from(run[0]) * 8, size: run.len() as u64 * 8,
            })
        });
        let color_attachments = std::mem::take(&mut pass.color_attachments);
        let depth_stencil_attachment = pass.depth_stencil_attachment.take();
        let commands = std::mem::take(&mut render.commands);
        let label = (!render.label.is_empty()).then(|| render.label.clone());
        if let Some(enc) = s.command_encoders.get_mut(&pass.encoder_id) {
            let cmd = GpuCommand::RenderPass { color_attachments, depth_stencil_attachment, commands, label };
            enc.end_pass(error, clears.chain([cmd]));
        }
        None
    })
}

// --- GPUComputePassEncoder ---

impl ComputePassState {
    fn flush(&mut self, groups: &HashMap<u64, BindGroupState>) {
        self.commands.extend(self.bindings.flush(groups).map(GpuComputePassCmd::SetBindings));
    }
}

fn cp_record(
    cx: &mut JsContext<'_>,
    pid: u64,
    dispatch: bool,
    build: impl FnOnce(&mut ComputePassState, &PassResources<'_, ComputePipelineState>) -> Result<Option<GpuComputePassCmd>, String>,
) -> JsResult<JsValue> {
    encoder_call(cx, |s| {
        let pass = s.compute_passes.get_mut(&pid)?;
        if dispatch { pass.flush(&s.bind_groups); }
        if pass.ended { return Some((pass.device_id, "ComputePassEncoder already ended")); }
        let resources = PassResources {
            devices: &s.devices, buffers: &s.buffers,
            pipelines: &s.compute_pipelines, bind_groups: &s.bind_groups,
        };
        let ready = if dispatch { pass.bindings.check(&s.bind_groups, &s.bind_group_layouts) } else { Ok(()) };
        let result = ready.and_then(|_| build(pass, &resources));
        pass.validation.record(&mut pass.commands, result);
        None
    })
}

fn cp_set_pipeline(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let pid = HostClass::GpuComputePassEncoder.receiver(cx, this)?;
    let pipe_id = HostClass::GpuComputePipeline.receiver(cx, arg(args, 0))?;
    retain(cx.vm, this, arg(args, 0));
    cp_record(cx, pid, false, |pass, resources| {
        let Some(p) = resources.pipelines.get(&pipe_id).filter(|p| p.valid && p.device_id == pass.device_id) else {
            return Err("Invalid GPUComputePipeline or one of another device".into());
        };
        pass.bindings.set_pipeline(&p.groups);
        Ok(p.backend_id.map(GpuComputePassCmd::SetPipeline))
    })
}

fn cp_set_bind_group(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let pid = HostClass::GpuComputePassEncoder.receiver(cx, this)?;
    let (index, bg_opt, dyn_offsets) = bind_group_args(cx, args)?;
    retain(cx.vm, this, arg(args, 1));
    cp_record(cx, pid, false, |pass, resources| {
        pass.bindings.set_group(index, bg_opt, dyn_offsets, pass.device_id, resources.bind_groups)?;
        Ok(None)
    })
}

fn cp_dispatch(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let pid = HostClass::GpuComputePassEncoder.receiver(cx, this)?;
    let x = to_u32_enforced(cx, arg(args, 0), "x")?;
    let y = if arg(args, 1).is_undefined() { 1 } else { to_u32_enforced(cx, arg(args, 1), "y")? };
    let z = if arg(args, 2).is_undefined() { 1 } else { to_u32_enforced(cx, arg(args, 2), "z")? };

    cp_record(cx, pid, true, |pass, resources| {
        let (max_dim, max_dispatches) = resources.devices.get(&pass.device_id).map_or((65_535, 4_096), |d| {
            (d.limits.max_compute_workgroups_per_dimension, d.raw_limits.max_dispatches_per_frame)
        });
        if x > max_dim || y > max_dim || z > max_dim {
            return Err(format!("dispatchWorkgroups ({x},{y},{z}) exceeds max {max_dim}"));
        }
        if pass.dispatch_count >= max_dispatches {
            return Err("max_dispatches_per_frame limit exceeded".into());
        }
        pass.dispatch_count += 1;
        Ok(Some(GpuComputePassCmd::DispatchWorkgroups { x, y, z }))
    })
}

fn cp_dispatch_indirect(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let pid = HostClass::GpuComputePassEncoder.receiver(cx, this)?;
    let buf_id = HostClass::GpuBuffer.receiver(cx, arg(args, 0))?;
    let offset = to_u64_enforced(cx, arg(args, 1), "indirectOffset")?;
    retain(cx.vm, this, arg(args, 0));

    cp_record(cx, pid, true, |pass, resources| {
        let indirect_buffer = indirect_buffer(resources.buffers, pass.device_id, buf_id, offset, 12)
            .ok_or("Invalid indirect dispatch buffer or offset")?;
        Ok(Some(GpuComputePassCmd::DispatchWorkgroupsIndirect { indirect_buffer, indirect_offset: offset }))
    })
}

fn cp_end(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let pid = HostClass::GpuComputePassEncoder.receiver(cx, this)?;
    encoder_call(cx, |s| {
        let pass = s.compute_passes.get_mut(&pid)?;
        if pass.ended { return Some((pass.device_id, "ComputePassEncoder.end() called twice")); }
        // Bind groups set after the last dispatch still count as used at submit.
        pass.flush(&s.bind_groups);
        pass.ended = true;
        let error = pass.validation.finish("end");
        let commands = std::mem::take(&mut pass.commands);
        let label = (!pass.label.is_empty()).then(|| pass.label.clone());
        if let Some(enc) = s.command_encoders.get_mut(&pass.encoder_id) {
            enc.end_pass(error, [GpuCommand::ComputePass { commands, label }]);
        }
        None
    })
}

/// A buffer a pass command names, as `(backend id, usage, size)`: one of another device than the
/// pass's (or an invalid one) has no backend id. A destroyed one still has its own, which the
/// submit then refuses.
pub(crate) fn pass_buffer(buffers: &HashMap<u64, BufferState>, dev_id: Option<u64>, buf_id: u64) -> Option<(Option<GpuBufferId>, GpuBufferUsage, u64)> {
    buffers.get(&buf_id).map(|b| (b.backend_id.filter(|_| b.valid && Some(b.device_id) == dev_id), b.usage, b.size))
}

/// The buffer and byte length `setVertexBuffer` binds to `slot`; `None` with no buffer, which
/// unsets the slot.
fn vertex_range(s: &RenderResources<'_>, dev_id: u64, slot: u32, buf_id: Option<u64>, offset: u64, size: Option<u64>) -> Result<Option<(GpuBufferId, u64)>, String> {
    let max_slots = s.devices.get(&dev_id).map_or(8, |d| d.limits.max_vertex_buffers);
    if slot >= max_slots {
        return Err(format!("Vertex buffer slot {slot} is not below maxVertexBuffers ({max_slots})"));
    }
    if offset % 4 != 0 { return Err(format!("The vertex buffer offset {offset} is not a multiple of 4")); }
    let Some(buf_id) = buf_id else {
        return if offset == 0 && size.unwrap_or(0) == 0 { Ok(None) } else { Err("A null vertex buffer has no range".into()) };
    };
    bound_range(s.buffers, dev_id, buf_id, GpuBufferUsage::VERTEX, offset, size).map(Some).ok_or_else(|| "Invalid vertex buffer or range".into())
}

/// The buffer and byte length `setIndexBuffer` binds.
fn index_range(s: &RenderResources<'_>, dev_id: u64, buf_id: u64, format: GpuIndexFormat, offset: u64, size: Option<u64>) -> Result<(GpuBufferId, u64), String> {
    if offset % index_bytes(format) != 0 { return Err(format!("The index buffer offset {offset} is not a multiple of the index size")); }
    bound_range(s.buffers, dev_id, buf_id, GpuBufferUsage::INDEX, offset, size).ok_or_else(|| "Invalid index buffer or range".into())
}

fn indirect_buffer(buffers: &HashMap<u64, BufferState>, dev_id: u64, buf_id: u64, offset: u64, bytes: u64) -> Option<GpuBufferId> {
    if offset % 4 != 0 { return None; }
    bound_range(buffers, dev_id, buf_id, GpuBufferUsage::INDIRECT, offset, Some(bytes)).map(|(buffer, _)| buffer)
}

fn bound_range(buffers: &HashMap<u64, BufferState>, dev_id: u64, buf_id: u64, usage: GpuBufferUsage, offset: u64, size: Option<u64>) -> Option<(GpuBufferId, u64)> {
    let (buffer, has, len) = pass_buffer(buffers, Some(dev_id), buf_id)?;
    let rest = len.checked_sub(offset)?;
    let bytes = size.unwrap_or(rest);
    (has.contains(usage) && bytes <= rest).then_some((buffer?, bytes))
}
