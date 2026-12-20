#![forbid(unsafe_code)]

//! `GPUCommandEncoder`, `GPUCommandBuffer`, and shared pass bind-group helpers.

use std::collections::HashMap;
use std::sync::Arc;

use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue, ObjId};
use makepad_web_types::gpu_types::{check_texture_region, mip_extent};
use makepad_web_types::{
    GpuBufferUsage, GpuColorAttachment, GpuCommand, GpuDepthStencilAttachment, GpuError, GpuLoadOp,
    GpuRenderTarget, GpuResourceBinding, GpuStoreOp, GpuTextureAspect, GpuTextureCopyEndpoint,
    GpuTextureCopyOp, GpuTextureDimension, GpuTextureFormat, GpuTextureUsage, GpuTextureViewDimension,
};

use crate::adapter_device::record_device_error;
use crate::bind_groups::{BindGroupLayoutState, BindGroupState};
use crate::buffer::BufferState;
use crate::pipelines_bind::PipelineGroups;
use crate::format_caps::{aspect_format, has_aspect};
use crate::helpers::{
    label_accessor, arg, collect_sequence, method, opt_bool, opt_f32, opt_label, opt_str, opt_u32,
    opt_u32_opt, opt_u64, prop, retain, to_u32_enforced, to_u64_enforced, with_state,
};
use crate::parse::{
    parse_color, parse_extent_3d, parse_texture_copy, DescriptorEnum, TextureCopy,
};
use crate::passes::{pass_buffer, AttachmentState, ComputePassState, RenderCommands, RenderPassState};
use crate::resources::{resource_view, QuerySetState, TextureBacking, TextureViewState};
use crate::{creation_result, GpuErrorKind, HostClass, WebGpuHostState};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EncoderState {
    Open,
    Locked,
    Ended,
}

/// Encoders and passes retain the first validation failure until finish().
/// An unbalanced debug stack only supersedes a successful recording.
#[derive(Default)]
pub(crate) struct EncoderValidation {
    error: Option<String>,
    debug_depth: usize,
}

impl EncoderValidation {
    pub(crate) fn defer(&mut self, msg: String) {
        self.error.get_or_insert(msg);
    }

    pub(crate) fn record<C>(&mut self, commands: &mut Vec<C>, result: Result<Option<C>, String>) {
        match result {
            Ok(command) => commands.extend(command),
            Err(msg) => self.defer(msg),
        }
    }

    pub(crate) fn finish(&mut self, method: &str) -> Option<String> {
        self.error.take().or_else(|| (self.debug_depth != 0).then(|| format!("{method}() with an open debug group")))
    }
}

pub(crate) struct CommandEncoderState {
    pub device_id: u64,
    pub device_obj: ObjId,
    state: EncoderState,
    validation: EncoderValidation,
    pub commands: Vec<GpuCommand>,
    pub label: String,
}

impl CommandEncoderState {
    pub(crate) fn end_pass(&mut self, error: Option<String>, commands: impl IntoIterator<Item = GpuCommand>) {
        if self.state == EncoderState::Locked { self.state = EncoderState::Open; }
        if let Some(msg) = error {
            self.validation.defer(msg);
        } else {
            self.commands.extend(commands);
        }
    }

    /// WebGPU "validate the encoder state". A locked encoder is invalidated. An ended one is an error at the call.
    fn check_open(&mut self) -> Result<(), Option<&'static str>> {
        match self.state {
            EncoderState::Open => Ok(()),
            EncoderState::Locked => {
                self.validation.defer("GPUCommandEncoder is locked by an open pass".into());
                Err(None)
            }
            EncoderState::Ended => Err(Some("GPUCommandEncoder is already finished")),
        }
    }
}

/// A command on an ended encoder reports a validation error immediately.
/// Record it after the host state borrow ends, as reporting can run script.
pub(crate) fn encoder_call(
    cx: &mut JsContext<'_>,
    record: impl FnOnce(&mut WebGpuHostState) -> Option<(u64, &'static str)>,
) -> JsResult<JsValue> {
    if let Some((device, message)) = with_state(cx, |_, s| Ok(record(s)))? {
        record_device_error(cx, device, GpuErrorKind::Validation, message)?;
    }
    Ok(JsValue::UNDEFINED)
}

fn record_command(
    cx: &mut JsContext<'_>,
    id: u64,
    build: impl FnOnce(u64, &HashMap<u64, BufferState>, &HashMap<u64, QuerySetState>) -> Result<GpuCommand, String>,
) -> JsResult<JsValue> {
    encoder_call(cx, |s| {
        let enc = s.command_encoders.get_mut(&id)?;
        if let Err(now) = enc.check_open() {
            return now.map(|msg| (enc.device_id, msg));
        }
        let command = build(enc.device_id, &s.buffers, &s.query_sets);
        enc.validation.record(&mut enc.commands, command.map(Some));
        None
    })
}

pub(crate) struct CommandBufferState {
    pub device_id: u64,
    pub commands: Vec<GpuCommand>,
    pub used: bool,
    pub valid: bool,
    pub label: String,
}

pub(crate) fn install(vm: &mut Vm, state: &mut WebGpuHostState) {
    let ep = state.proto(HostClass::GpuCommandEncoder);
    label_accessor!(vm, state, GpuCommandEncoder, command_encoders.label);
    method(vm, ep, "beginRenderPass", 1, enc_begin_render_pass);
    method(vm, ep, "beginComputePass", 0, enc_begin_compute_pass);
    method(vm, ep, "copyBufferToBuffer", 2, enc_copy_buffer_to_buffer);
    method(vm, ep, "copyBufferToTexture", 3, |cx, t, a| enc_copy_texture(cx, t, a, CopyKind::BufferToTexture));
    method(vm, ep, "copyTextureToBuffer", 3, |cx, t, a| enc_copy_texture(cx, t, a, CopyKind::TextureToBuffer));
    method(vm, ep, "copyTextureToTexture", 3, |cx, t, a| enc_copy_texture(cx, t, a, CopyKind::TextureToTexture));
    method(vm, ep, "clearBuffer", 1, enc_clear_buffer);
    method(vm, ep, "resolveQuerySet", 5, enc_resolve_query_set);
    method(vm, ep, "finish", 0, enc_finish);

    // Each copy of GPUDebugCommandsMixin checks its own interface's receiver.
    macro_rules! debug_methods {
        ($class:path) => {{
            let proto = state.proto($class);
            method(vm, proto, "pushDebugGroup", 1, |cx, this, args| debug_command(cx, this, args, $class, DebugCommand::Push));
            method(vm, proto, "popDebugGroup", 0, |cx, this, args| debug_command(cx, this, args, $class, DebugCommand::Pop));
            method(vm, proto, "insertDebugMarker", 1, |cx, this, args| debug_command(cx, this, args, $class, DebugCommand::Marker));
        }};
    }
    debug_methods!(HostClass::GpuCommandEncoder);
    debug_methods!(HostClass::GpuRenderPassEncoder);
    debug_methods!(HostClass::GpuComputePassEncoder);
    debug_methods!(HostClass::GpuRenderBundleEncoder);

    label_accessor!(vm, state, GpuCommandBuffer, command_buffers.label);
}

pub(crate) fn parse_dynamic_offsets(cx: &mut JsContext<'_>, args: &[JsValue]) -> JsResult<Vec<u32>> {
    let offsets_v = arg(args, 2);
    if offsets_v.is_nullish() {
        return Ok(Vec::new());
    }
    let start_v = arg(args, 3);
    let len_v = arg(args, 4);
    if !start_v.is_undefined() || !len_v.is_undefined() {
        let start = if start_v.is_undefined() { 0 } else { to_u64_enforced(cx, start_v, "dynamicOffsetsDataStart")? as usize };
        let count = if len_v.is_undefined() { 0 } else { to_u32_enforced(cx, len_v, "dynamicOffsetsDataLength")? as usize };
        let Some(bytes) = cx.vm.as_bytes_view(offsets_v) else {
            return Err(cx.vm.type_error("dynamicOffsetsData must be a Uint32Array"));
        };
        let total = bytes.len() / 4;
        if start.checked_add(count).is_none_or(|e| e > total) {
            return Err(cx.vm.range_error("dynamicOffsetsData range out of bounds"));
        }
        return Ok((start..start + count)
            .map(|i| u32::from_le_bytes([bytes[i * 4], bytes[i * 4 + 1], bytes[i * 4 + 2], bytes[i * 4 + 3]]))
            .collect());
    }
    let items = collect_sequence(cx, offsets_v)?;
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        out.push(to_u32_enforced(cx, item, "dynamicOffsets")?);
    }
    Ok(out)
}

/// Bindings persist across pipeline switches. Check compatibility only at a draw or dispatch
/// after either state changes, independently of emitting the changed resources to the backend.
#[derive(Default)]
pub(crate) struct ProgrammableBindings {
    pipeline: Option<Arc<PipelineGroups>>,
    groups: [Option<(u64, Vec<u32>)>; 4],
    dirty: bool,
    checked: bool,
}

impl ProgrammableBindings {
    pub fn set_pipeline(&mut self, pipeline: &Arc<PipelineGroups>) {
        self.pipeline = Some(pipeline.clone());
        self.checked = false;
    }

    pub fn set_group(&mut self, index: u32, group: Option<u64>, offsets: Vec<u32>, device: u64,
        groups: &HashMap<u64, BindGroupState>) -> Result<(), String>
    {
        let slot = self.groups.get_mut(index as usize).ok_or_else(|| format!("Bind group index {index} >= maxBindGroups"))?;
        if let Some(id) = group {
            let Some(bg) = groups.get(&id).filter(|b| b.device_id == device) else {
                return Err("Invalid GPUBindGroup or one of another device".into());
            };
            bg.check_dynamic_offsets(&offsets)?;
        }
        *slot = group.map(|id| (id, offsets));
        self.dirty = true;
        self.checked = false;
        Ok(())
    }

    pub fn check(&mut self, groups: &HashMap<u64, BindGroupState>, layouts: &HashMap<u64, BindGroupLayoutState>) -> Result<(), String> {
        if self.checked { return Ok(()) }
        let Some(pipeline) = &self.pipeline else { return Err("A pipeline must be set before drawing or dispatching".into()) };
        for (index, entries) in pipeline.entries.iter().enumerate() {
            if entries.is_empty() { continue; }
            let layout = self.groups.get(index).and_then(Option::as_ref)
                .and_then(|(id, _)| groups.get(id))
                .and_then(|group| layouts.get(&group.layout_id))
                .ok_or_else(|| format!("Missing bind group at index {index}"))?;
            // Entries are sorted by binding number in both explicit and automatic layouts.
            if pipeline.exclusive_pipeline != layout.exclusive_pipeline || *entries != layout.entries
                || pipeline.access[index] != layout.access
            {
                return Err(format!("Bind group {index} is incompatible with the current pipeline"));
            }
        }
        self.checked = true;
        Ok(())
    }

    pub fn flush(&mut self, groups: &HashMap<u64, BindGroupState>) -> Option<Vec<GpuResourceBinding>> {
        if !self.dirty { return None }
        self.dirty = false;
        let mut out = Vec::new();
        for (group_idx, slot) in self.groups.iter().enumerate() {
            let Some((bg_id, offsets)) = slot else { continue };
            let Some(bg) = groups.get(bg_id) else { continue };
            bg.append_bindings(group_idx as u32, offsets, &mut out);
        }
        Some(out)
    }
}

pub(crate) fn device_create_command_encoder(
    cx: &mut JsContext<'_>,
    this: JsValue,
    args: &[JsValue],
) -> JsResult<JsValue> {
    let dev_id = HostClass::GpuDevice.receiver(cx, this)?;
    let label = opt_label(cx, arg(args, 0))?;
    let dev_obj = this.as_obj().unwrap();
    with_state(cx, |vm, s| {
        let (id, obj) = s.fresh_host(vm, HostClass::GpuCommandEncoder, vec![this]);
        s.command_encoders.insert(
            id,
            CommandEncoderState {
                device_id: dev_id,
                device_obj: dev_obj,
                state: EncoderState::Open,
                validation: EncoderValidation::default(),
                commands: Vec::new(),
                label,
            },
        );
        Ok(JsValue::from_obj(obj))
    })
}

enum DebugCommand {
    Push,
    Pop,
    Marker,
}

fn debug_command(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue], class: HostClass, cmd: DebugCommand) -> JsResult<JsValue> {
    let id = class.receiver(cx, this)?;
    if !matches!(cmd, DebugCommand::Pop) {
        let Some(&label) = args.first() else { return Err(cx.vm.type_error("A debug label is required")) };
        // Label conversion can run script. Only the stack depth is needed for validation.
        cx.to_string(label)?;
    }
    encoder_call(cx, |s| {
        macro_rules! open_encoder {
            ($map:ident $(.$field:ident)?) => {{
                let e = s.$map.get_mut(&id)?;
                $(let e = &mut e.$field;)?
                if e.ended { return Some((e.device_id, "Encoder already ended")) }
                &mut e.validation
            }};
        }
        let validation = match class {
            HostClass::GpuCommandEncoder => {
                let e = s.command_encoders.get_mut(&id)?;
                if let Err(now) = e.check_open() { return now.map(|msg| (e.device_id, msg)) }
                &mut e.validation
            }
            HostClass::GpuComputePassEncoder => open_encoder!(compute_passes),
            HostClass::GpuRenderPassEncoder => open_encoder!(render_passes.render),
            HostClass::GpuRenderBundleEncoder => open_encoder!(render_bundle_encoders.render),
            _ => unreachable!(),
        };
        match cmd {
            DebugCommand::Push => validation.debug_depth += 1,
            DebugCommand::Pop if validation.debug_depth == 0 => {
                validation.defer("popDebugGroup with no open debug group".into());
            }
            DebugCommand::Pop => validation.debug_depth -= 1,
            DebugCommand::Marker => {}
        }
        None
    })
}

/// The render target of attachment view `v` of a pass on device `dev_id`: a view of this
/// device's texture with RENDER_ATTACHMENT usage, one mip level and one array layer.
fn view_to_render_target(state: &mut WebGpuHostState, v: &TextureViewState, dev_id: u64, slice: Option<u32>) -> Result<GpuRenderTarget, String> {
    if !v.valid || v.device_id != dev_id {
        return Err("the view is invalid or belongs to another device".into());
    }
    if !v.texture_usage.contains(GpuTextureUsage::RENDER_ATTACHMENT) {
        return Err("the view's texture lacks RENDER_ATTACHMENT usage".into());
    }
    if v.mip_level_count != 1 || v.array_layer_count != 1 {
        return Err(format!(
            "an attachment view must have 1 mip level and 1 array layer, not {} and {}",
            v.mip_level_count, v.array_layer_count
        ));
    }
    let array_layer = match (v.dimension, slice) {
        (GpuTextureViewDimension::D3, Some(z)) if z < v.depth => z,
        (GpuTextureViewDimension::D3, _) => return Err("A 3D attachment needs a depthSlice inside its mip level".into()),
        (GpuTextureViewDimension::D2 | GpuTextureViewDimension::D2Array, None) => v.base_array_layer,
        _ => return Err("A 2D attachment cannot specify depthSlice".into()),
    };
    Ok(match v.backing {
        TextureBacking::CanvasSurface(surf_id) => {
            for ctx in state.canvas_contexts.values_mut() {
                if ctx.surface_id == Some(surf_id) { ctx.dirty = true; }
            }
            GpuRenderTarget::Canvas(surf_id)
        }
        TextureBacking::DeviceTexture(tex_id) => GpuRenderTarget::Texture {
            texture: tex_id,
            mip_level: v.base_mip_level,
            array_layer,
        },
    })
}

fn attachment_view(cx: &mut JsContext<'_>, value: JsValue) -> JsResult<TextureViewState> {
    with_state(cx, |vm, s| resource_view(vm, s, value)
        .ok_or_else(|| vm.type_error("An attachment must be a GPUTexture or GPUTextureView")))
}

fn timestamp_error(cx: &mut JsContext<'_>, desc: JsValue) -> JsResult<Option<String>> {
    let writes = prop(cx, desc, "timestampWrites")?;
    Ok((!writes.is_nullish()).then(|| "timestampWrites is disabled (timestamp-query not supported)".into()))
}

/// Both pass kinds keep their encoder and its device in the first two slots.
/// A pass begun on a closed or locked encoder starts ended. It never held
/// the lock, so ending it must never release the lock of a different pass.
fn begin_pass(
    cx: &mut JsContext<'_>,
    enc_id: u64,
    class: HostClass,
    mut refs: Vec<JsValue>,
    mut error: Option<String>,
    store: impl FnOnce(&mut WebGpuHostState, u64, u64, bool, EncoderValidation),
) -> JsResult<JsValue> {
    let (device, pass, now) = with_state(cx, |vm, s| {
        let enc = s.command_encoders.get_mut(&enc_id).ok_or_else(|| vm.type_error("Invalid GPUCommandEncoder"))?;
        let state = enc.check_open();
        if state.is_ok() {
            enc.state = EncoderState::Locked;
        } else {
            error.get_or_insert_with(|| match class {
                HostClass::GpuRenderPassEncoder => "CommandEncoder is not open for beginRenderPass".into(),
                _ => "CommandEncoder is not open for beginComputePass".into(),
            });
        }
        let device = enc.device_id;
        let this = refs[0];
        refs[1] = JsValue::from_obj(enc.device_obj);
        let (id, obj) = s.fresh_host(vm, class, refs);
        let pass = JsValue::from_obj(obj);
        retain(vm, this, pass);
        store(s, id, device, state.is_err(), EncoderValidation { error, debug_depth: 0 });
        Ok((device, pass, state.err().flatten()))
    })?;
    if let Some(msg) = now {
        record_device_error(cx, device, GpuErrorKind::Validation, msg)?;
    }
    Ok(pass)
}

fn enc_begin_render_pass(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (enc_id, desc) = HostClass::GpuCommandEncoder
        .required_descriptor(cx, this, args, "beginRenderPass requires a GPURenderPassDescriptor")?;
    let label = opt_label(cx, desc)?;
    let mut validation_err = timestamp_error(cx, desc)?;

    let enc_dev = with_state(cx, |_, s| Ok(s.command_encoders.get(&enc_id).map_or(0, |e| e.device_id)))?;
    let ca_v = prop(cx, desc, "colorAttachments")?;
    let ca_items = collect_sequence(cx, ca_v)?;
    let mut color_attachments = Vec::with_capacity(ca_items.len());
    let mut attachment_formats = Vec::with_capacity(ca_items.len());
    // The pass keeps its attachment views alive; every attachment has one sample count.
    let mut views = vec![this, JsValue::UNDEFINED];
    let mut shape = None;
    let mut check_shape = |view: &TextureViewState, error: &mut Option<String>| {
        let current = (view.extent, view.sample_count);
        if *shape.get_or_insert(current) != current {
            error.get_or_insert_with(|| "Render pass attachments must have equal extents and sample counts".into());
        }
    };
    let mut used = std::collections::HashSet::new();
    for item in ca_items {
        // Validation uses the declared slots. The pipeline and WGSL outputs use
        // the dense rank of each non-null colour target in the backend pass.
        if item.is_nullish() { attachment_formats.push(None); continue; }
        let view_v = prop(cx, item, "view")?;
        let view = attachment_view(cx, view_v)?;
        let slice = opt_u32_opt(cx, item, "depthSlice")?;
        attachment_formats.push(Some(view.format));
        check_shape(&view, &mut validation_err);
        views.push(view_v);
        let resolve_v = prop(cx, item, "resolveTarget")?;
        views.push(resolve_v);
        let resolve_view = if resolve_v.is_nullish() {
            None
        } else {
            Some(attachment_view(cx, resolve_v)?)
        };
        let load_s = opt_str(cx, item, "loadOp")?
            .ok_or_else(|| cx.vm.type_error("colorAttachment.loadOp is required"))?;
        let load_op = match load_s.as_str() {
            "load" => GpuLoadOp::Load,
            "clear" => {
                let cv = prop(cx, item, "clearValue")?;
                GpuLoadOp::Clear(parse_color(cx, cv)?)
            }
            _ => return Err(cx.vm.type_error(&format!("Invalid loadOp: {load_s}"))),
        };
        let store_op = GpuStoreOp::member(cx, item, "storeOp")?
            .ok_or_else(|| cx.vm.type_error("colorAttachment.storeOp is required"))?;
        if view.texture_usage.contains(GpuTextureUsage::TRANSIENT_ATTACHMENT) && !(matches!(load_op, GpuLoadOp::Clear(_)) && store_op == GpuStoreOp::Discard) {
            validation_err.get_or_insert_with(|| "A transient colour attachment is cleared on load and discarded on store".into());
        }
        if let Some(r) = &resolve_view {
            if view.sample_count <= 1 || r.sample_count != 1 {
                validation_err.get_or_insert_with(|| "A resolve needs a multisampled source and a single-sampled target".into());
            }
            if !crate::format_caps::resolvable(r.format) {
                validation_err.get_or_insert_with(|| "The target format does not support multisample resolve".into());
            }
            if r.format != view.format || r.extent != view.extent {
                validation_err.get_or_insert_with(|| "Resolve target format and size must match the colour attachment".into());
            }
            if r.texture_usage.contains(GpuTextureUsage::TRANSIENT_ATTACHMENT) {
                validation_err.get_or_insert_with(|| "A resolve target is never a transient attachment".into());
            }
        }
        let (target, resolve) = with_state(cx, |_, s| {
            Ok((view_to_render_target(s, &view, enc_dev, slice), resolve_view.as_ref().map(|r| view_to_render_target(s, r, enc_dev, None))))
        })?;
        let resolve_target = match resolve {
            Some(Err(why)) => {
                validation_err.get_or_insert_with(|| format!("Invalid colorAttachment resolveTarget texture view: {why}"));
                None
            }
            Some(Ok(rt)) => Some(rt),
            None => None,
        };
        match target {
            Ok(t) => {
                if !used.insert(t) || resolve_target.is_some_and(|rt| !used.insert(rt)) {
                    validation_err.get_or_insert_with(|| "Colour attachments must use distinct texture subresources".into());
                }
                color_attachments.push(GpuColorAttachment { view_format: Some(view.format), target: t, resolve_target, load_op, store_op });
            }
            Err(why) => { validation_err.get_or_insert_with(|| format!("Invalid colorAttachment texture view: {why}")); }
        }
    }

    let ds_v = prop(cx, desc, "depthStencilAttachment")?;
    let mut depth_format = None;
    let depth_stencil_attachment = if ds_v.is_nullish() {
        None
    } else {
        let view_v = prop(cx, ds_v, "view")?;
        let view = attachment_view(cx, view_v)?;
        let format = view.format;
        depth_format = Some(format);
        check_shape(&view, &mut validation_err);
        if !format.is_depth_stencil() || view.aspect != GpuTextureAspect::All {
            validation_err.get_or_insert_with(|| "A depth-stencil attachment needs all aspects of a depth or stencil format".into());
        }
        views.push(view_v);
        let depth_load_op = match opt_str(cx, ds_v, "depthLoadOp")? {
            Some(s) if s == "load" => Some(GpuLoadOp::Load),
            Some(s) if s == "clear" => {
                let clear = opt_f32(cx, ds_v, "depthClearValue", f32::NAN)?;
                if !(0.0..=1.0).contains(&clear) {
                    validation_err.get_or_insert_with(|| "Clearing depth requires depthClearValue in [0, 1]".into());
                }
                Some(GpuLoadOp::Clear(clear))
            }
            Some(s) => return Err(cx.vm.type_error(&format!("Invalid depthLoadOp: {s}"))),
            None => None,
        };
        let depth_store_op = GpuStoreOp::key_only_member(cx, ds_v, "depthStoreOp")?;
        let depth_read_only = opt_bool(cx, ds_v, "depthReadOnly", false)?;
        let stencil_load_op = match opt_str(cx, ds_v, "stencilLoadOp")? {
            Some(s) if s == "load" => Some(GpuLoadOp::Load),
            Some(s) if s == "clear" => Some(GpuLoadOp::Clear(opt_u32(cx, ds_v, "stencilClearValue", 0)?)),
            Some(s) => return Err(cx.vm.type_error(&format!("Invalid stencilLoadOp: {s}"))),
            None => None,
        };
        let stencil_store_op = GpuStoreOp::key_only_member(cx, ds_v, "stencilStoreOp")?;
        let stencil_read_only = opt_bool(cx, ds_v, "stencilReadOnly", false)?;
        let writable_depth = format.has_depth() && !depth_read_only;
        let writable_stencil = format.has_stencil() && !stencil_read_only;
        if depth_load_op.is_some() != writable_depth || depth_store_op.is_some() != writable_depth
            || stencil_load_op.is_some() != writable_stencil || stencil_store_op.is_some() != writable_stencil
        {
            validation_err.get_or_insert_with(|| "Only writable depth and stencil aspects require load and store operations".into());
        }
        let transient_ok = |aspect: bool, cleared: bool, store: Option<GpuStoreOp>| {
            !aspect || (cleared && store == Some(GpuStoreOp::Discard))
        };
        if view.texture_usage.contains(GpuTextureUsage::TRANSIENT_ATTACHMENT)
            && !(transient_ok(format.has_depth(), matches!(depth_load_op, Some(GpuLoadOp::Clear(_))), depth_store_op)
                && transient_ok(format.has_stencil(), matches!(stencil_load_op, Some(GpuLoadOp::Clear(_))), stencil_store_op))
        {
            validation_err.get_or_insert_with(|| "A transient depth-stencil attachment clears and discards each aspect".into());
        }
        let target = match with_state(cx, |_, s| Ok(view_to_render_target(s, &view, enc_dev, None)))? {
            Ok(t) => Some(t),
            Err(why) => {
                validation_err.get_or_insert_with(|| format!("Invalid depthStencilAttachment texture view: {why}"));
                None
            }
        };
        target.map(|t| GpuDepthStencilAttachment {
            target: t,
            depth_load_op,
            depth_store_op,
            depth_read_only,
            stencil_load_op,
            stencil_store_op,
            stencil_read_only,
        })
    };

    if attachment_formats.iter().all(Option::is_none) && depth_stencil_attachment.is_none() && validation_err.is_none() {
        validation_err = Some("A render pass needs at least one attachment".into());
    }
    let read_only = depth_stencil_attachment.as_ref().map_or([false; 2], |d| [d.depth_read_only, d.stencil_read_only]);
    let max_draw_count = opt_u64(cx, desc, "maxDrawCount", 50_000_000)?;
    // the queries of the pass count into its occlusion query set (kept alive with the encoder)
    let qs_v = prop(cx, desc, "occlusionQuerySet")?;
    let occlusion_set = if qs_v.is_nullish() { None } else {
        let qs_id = HostClass::GpuQuerySet.receiver(cx, qs_v)?;
        retain(cx.vm, this, qs_v);
        let set = with_state(cx, |_, s| Ok(s.query_sets.get(&qs_id).map(|q| (q.device_id, q.valid, q.buffer, q.count))))?;
        match set {
            Some((dev, true, Some(buffer), count)) if dev == enc_dev => Some((buffer, count)),
            Some((dev, ..)) if dev != enc_dev => {
                validation_err.get_or_insert_with(|| "occlusionQuerySet belongs to another device".into());
                None
            }
            _ => {
                validation_err.get_or_insert_with(|| "Invalid occlusionQuerySet".into());
                None
            }
        }
    };
    begin_pass(cx, enc_id, HostClass::GpuRenderPassEncoder, views, validation_err, |s, pid, dev_id, ended, mut validation| {
        let remaining_draws = s.devices.get(&dev_id).map_or(0, |d| {
            if let Err(msg) = crate::limit_checks::check_color_targets(&attachment_formats, &d.limits) {
                validation.defer(msg);
            }
            max_draw_count.min(u64::from(d.raw_limits.max_draws_per_frame)) as u32
        });
        let attachments = AttachmentState::new(attachment_formats, depth_format, shape.map_or(1, |(_, samples)| samples));
        s.render_passes.insert(
            pid,
            RenderPassState {
                render: RenderCommands {
                    device_id: dev_id,
                    attachments,
                    read_only,
                    label,
                    ended,
                    validation,
                    ..Default::default()
                },
                encoder_id: enc_id,
                color_attachments,
                depth_stencil_attachment,
                extent: shape.map_or((0, 0), |(extent, _)| extent),
                remaining_draws,
                occlusion_set,
                occlusion_used: Vec::new(),
                occlusion_open: None,
            },
        );
    })
}

fn enc_begin_compute_pass(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let enc_id = HostClass::GpuCommandEncoder.receiver(cx, this)?;
    let desc = arg(args, 0);
    let label = opt_label(cx, desc)?;
    let validation_err = timestamp_error(cx, desc)?;

    let refs = vec![this, JsValue::UNDEFINED];
    begin_pass(cx, enc_id, HostClass::GpuComputePassEncoder, refs, validation_err, |s, pid, dev_id, ended, validation| {
        s.compute_passes.insert(
            pid,
            ComputePassState {
                device_id: dev_id,
                encoder_id: enc_id,
                commands: Vec::new(),
                bindings: Default::default(),
                ended,
                validation,
                dispatch_count: 0,
                label,
            },
        );
    })
}

/// `copyBufferToBuffer(source, [sourceOffset,] destination, [destinationOffset,] size?)`: the
/// short overload copies from offset 0; a missing size copies the rest of the source.
fn enc_copy_buffer_to_buffer(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let enc_id = HostClass::GpuCommandEncoder.receiver(cx, this)?;
    let src_id = HostClass::GpuBuffer.receiver(cx, arg(args, 0))?;
    let short = with_state(cx, |vm, s| Ok(s.try_id(vm, arg(args, 1), HostClass::GpuBuffer).is_some()))?;
    let (src_off, dst_i, size_i) = if short { (0, 1, 2) } else { (to_u64_enforced(cx, arg(args, 1), "sourceOffset")?, 2, 4) };
    let dst_id = HostClass::GpuBuffer.receiver(cx, arg(args, dst_i))?;
    let dst_off = if short { 0 } else { to_u64_enforced(cx, arg(args, 3), "destinationOffset")? };
    let size_v = arg(args, size_i);
    let size = if size_v.is_undefined() { None } else { Some(to_u64_enforced(cx, size_v, "size")?) };
    retain(cx.vm, this, arg(args, 0));
    retain(cx.vm, this, arg(args, dst_i));

    record_command(cx, enc_id, |dev_id, buffers, _| {
        let (Some(sb), Some(db)) = (buffers.get(&src_id), buffers.get(&dst_id)) else {
            return Err("Unknown source or destination buffer".into());
        };
        let size = size.unwrap_or(sb.size.saturating_sub(src_off));
        if sb.device_id != dev_id || db.device_id != dev_id || !sb.valid || !db.valid {
            return Err("copyBufferToBuffer names an invalid buffer or one of another device".into());
        }
        if src_id == dst_id { return Err("copyBufferToBuffer cannot copy a buffer into itself".into()); }
        if !sb.usage.contains(GpuBufferUsage::COPY_SRC) { return Err("Source buffer lacks COPY_SRC usage".into()); }
        if !db.usage.contains(GpuBufferUsage::COPY_DST) { return Err("Destination buffer lacks COPY_DST usage".into()); }
        if src_off % 4 != 0 || dst_off % 4 != 0 || size % 4 != 0 {
            return Err("copyBufferToBuffer offsets and size must be multiples of 4".into());
        }
        if src_off.checked_add(size).is_none_or(|e| e > sb.size) || dst_off.checked_add(size).is_none_or(|e| e > db.size) {
            return Err("copyBufferToBuffer out of bounds".into());
        }
        let (Some(src), Some(dst)) = (sb.backend_id, db.backend_id) else {
            return Err("Invalid source or destination buffer".into());
        };
        Ok(GpuCommand::CopyBufferToBuffer { src, src_offset: src_off, dst, dst_offset: dst_off, size })
    })
}

type CopyEndpoint = (GpuTextureCopyEndpoint, Option<CopyTexture>);

/// Keep a converted resource alive even when validation fails. The other
/// endpoint and extent still need WebIDL conversion before reporting an error.
fn copy_resource(
    cx: &mut JsContext<'_>,
    (encoder, id): (JsValue, u64),
    resource: JsValue,
    resolve: impl FnOnce(&WebGpuHostState, Option<u64>) -> Result<CopyEndpoint, String>,
) -> JsResult<Result<CopyEndpoint, String>> {
    retain(cx.vm, encoder, resource);
    with_state(cx, |_, s| Ok(resolve(s, s.command_encoders.get(&id).map(|enc| enc.device_id))))
}

fn parse_copy_buffer_endpoint(
    cx: &mut JsContext<'_>,
    enc: (JsValue, u64),
    val: JsValue,
    required_usage: GpuBufferUsage,
) -> JsResult<Result<CopyEndpoint, String>> {
    let buf_v = prop(cx, val, "buffer")?;
    let buf_id = HostClass::GpuBuffer.receiver(cx, buf_v)?;
    let offset = opt_u64(cx, val, "offset", 0)?;
    let bytes_per_row = opt_u32_opt(cx, val, "bytesPerRow")?;
    let rows_per_image = opt_u32_opt(cx, val, "rowsPerImage")?;
    copy_resource(cx, enc, buf_v, |s, dev_id| {
        let (bid, usage, _) = pass_buffer(&s.buffers, dev_id, buf_id).ok_or("Unknown GPUBuffer")?;
        if !usage.contains(required_usage) { return Err("GPUBuffer lacks required copy usage".into()); }
        let buffer = bid.ok_or("GPUBuffer is invalid or of another device")?;
        if bytes_per_row.is_some_and(|b| b % 256 != 0) { return Err("bytesPerRow must be a multiple of 256".into()); }
        Ok((GpuTextureCopyEndpoint::Buffer { buffer, offset, bytes_per_row, rows_per_image }, None))
    })
}

/// What the copy checks need of a texture end.
#[derive(Clone, Copy)]
pub(crate) struct CopyTexture {
    format: GpuTextureFormat,
    samples: u32,
    dimension: GpuTextureDimension,
    size: [u32; 3],
    mips: u32,
}

fn parse_copy_texture_endpoint(
    cx: &mut JsContext<'_>,
    enc: (JsValue, u64),
    val: JsValue,
    required_usage: GpuTextureUsage,
) -> JsResult<Result<CopyEndpoint, String>> {
    let TextureCopy { texture, tex_id, mip_level, origin, aspect } = parse_texture_copy(cx, val)?;
    copy_resource(cx, enc, texture, |s, dev_id| {
        let t = s.textures.get(&tex_id).ok_or("Unknown GPUTexture")?;
        if !t.valid || Some(t.device_id) != dev_id { return Err("GPUTexture is invalid or of another device".into()); }
        if !t.usage.contains(required_usage) { return Err("GPUTexture lacks required copy usage".into()); }
        let info = CopyTexture {
            format: t.format,
            samples: t.sample_count.max(1),
            dimension: t.dimension,
            size: [t.width, t.height, t.depth_or_array_layers],
            mips: t.mip_level_count,
        };
        Ok((match t.backing {
            TextureBacking::DeviceTexture(tid) => {
                GpuTextureCopyEndpoint::Texture { texture: tid, mip_level, origin, aspect }
            }
            TextureBacking::CanvasSurface(sid) => GpuTextureCopyEndpoint::Canvas(sid),
        }, Some(info)))
    })
}

/// WebGPU's encode-time checks of a copy's texture end ("validating GPUTexelCopyTextureInfo"
/// and the texture copy range): the region lies in the mip in whole texel blocks, the aspect
/// exists, and a depth-stencil or multisampled texture copies whole subresources.
fn check_copy_texture(t: &CopyTexture, mip: u32, origin: [u32; 3], aspect: GpuTextureAspect, extent: [u32; 3]) -> Result<(), String> {
    let block = if t.format.is_compressed() { 4 } else { 1 };
    check_texture_region(t.size, t.dimension, (t.mips, block), mip, origin, extent).map_err(|e| e.to_string())?;
    if !has_aspect(t.format, aspect) {
        return Err(format!("{:?} has no {aspect:?} aspect", t.format));
    }
    let whole = origin[0] == 0 && origin[1] == 0 && (extent[0], extent[1]) == mip_extent(t.size[0], t.size[1], mip);
    if (t.format.is_depth_stencil() || t.samples > 1) && !whole {
        return Err(format!("A copy of {:?} with {} samples covers whole subresources", t.format, t.samples));
    }
    Ok(())
}

/// The bytes per texel block a buffer copy of `aspect` of `f` moves, or why it cannot: one
/// aspect of a depth-stencil format, its depth readable as 16-bit or f32 and writable as 16-bit.
fn buffer_copy_block_bytes(f: GpuTextureFormat, aspect: GpuTextureAspect, to_buffer: bool) -> Result<u32, String> {
    use GpuTextureFormat::*;
    let selected = aspect_format(f, aspect);
    match selected {
        Stencil8 => Ok(1),
        Depth16Unorm => Ok(2),
        Depth32Float if to_buffer => Ok(4),
        f if f.is_depth_stencil() => Err(format!("The {aspect:?} aspect of {f:?} cannot be copied {}", if to_buffer { "to a buffer" } else { "from a buffer" })),
        // A 4x4 block of BC1 takes 8 bytes, of the other compressed formats 16.
        f => Ok(f.bytes_per_pixel().unwrap_or(if matches!(f, Bc1RgbaUnorm | Bc1RgbaUnormSrgb) { 8 } else { 16 })),
    }
}

/// A texture-to-texture copy within one texture must not overlap: the same mip level of a 3D
/// texture, or the same mip level and overlapping array layers otherwise.
fn copy_overlaps(src: &GpuTextureCopyEndpoint, dst: &GpuTextureCopyEndpoint, dim: GpuTextureDimension, depth: u32) -> bool {
    use GpuTextureCopyEndpoint::Texture;
    let (Texture { texture: a, mip_level: ma, origin: oa, .. }, Texture { texture: b, mip_level: mb, origin: ob, .. }) = (src, dst) else {
        return matches!((src, dst), (GpuTextureCopyEndpoint::Canvas(a), GpuTextureCopyEndpoint::Canvas(b)) if a == b);
    };
    let layers = |o: &[u32; 3]| (u64::from(o[2]), u64::from(o[2]) + u64::from(depth));
    let ((s0, s1), (d0, d1)) = (layers(oa), layers(ob));
    a == b && ma == mb && (dim == GpuTextureDimension::D3 || s0 < d1 && d0 < s1)
}

/// The copy's validation error, if any: each texture end, then what the pair needs (matching
/// sample counts and copy-compatible formats copying all aspects between textures; a buffer's
/// offset aligned to the texel block, 4 bytes for depth or stencil).
fn copy_error(src: (&GpuTextureCopyEndpoint, Option<CopyTexture>), dst: (&GpuTextureCopyEndpoint, Option<CopyTexture>), extent: [u32; 3]) -> Option<String> {
    use GpuTextureCopyEndpoint::{Buffer, Texture};
    let end = |(e, t): (&GpuTextureCopyEndpoint, Option<CopyTexture>)| match (e, t) {
        (Texture { mip_level, origin, aspect, .. }, Some(t)) => check_copy_texture(&t, *mip_level, *origin, *aspect, extent).err(),
        (GpuTextureCopyEndpoint::Canvas(_), Some(t)) => check_copy_texture(&t, 0, [0; 3], GpuTextureAspect::All, extent).err(),
        _ => None,
    };
    if let Some(e) = end(src).or_else(|| end(dst)) {
        return Some(e);
    }
    match (src, dst) {
        ((s_end, Some(s)), (d_end, Some(d))) => {
            let aspect = |e: &GpuTextureCopyEndpoint| match e { Texture { aspect, .. } => *aspect, _ => GpuTextureAspect::All };
            if s.samples != d.samples {
                Some("A texture copy's source and destination have different sample counts".into())
            } else if s.format.linear() != d.format.linear() {
                Some(format!("{:?} and {:?} are not copy-compatible formats", s.format, d.format))
            } else if !s.format.is_whole_aspect(aspect(s_end)) || !d.format.is_whole_aspect(aspect(d_end)) {
                Some("A texture-to-texture copy copies all aspects".into())
            } else if copy_overlaps(s_end, d_end, s.dimension, extent[2]) {
                Some("A copy within one texture overlaps its source and destination subresources".into())
            } else {
                None
            }
        }
        ((Texture { aspect, .. }, Some(t)), (Buffer { offset, .. }, None)) | ((Buffer { offset, .. }, None), (Texture { aspect, .. }, Some(t))) => {
            let to_buffer = matches!(dst.0, Buffer { .. });
            if t.samples > 1 {
                return Some("A multisampled texture cannot be copied to or from a buffer".into());
            }
            let block_bytes = match buffer_copy_block_bytes(t.format, *aspect, to_buffer) {
                Ok(b) => b,
                Err(e) => return Some(e),
            };
            let align = if t.format.is_depth_stencil() { 4 } else { u64::from(block_bytes) };
            (offset % align != 0).then(|| format!("The buffer offset {offset} is not a multiple of {align}"))
        }
        _ => None,
    }
}

enum CopyKind { BufferToTexture, TextureToBuffer, TextureToTexture }

fn enc_copy_texture(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue], kind: CopyKind) -> JsResult<JsValue> {
    let enc_id = HostClass::GpuCommandEncoder.receiver(cx, this)?;
    let enc = (this, enc_id);
    let src_res = match kind {
        CopyKind::BufferToTexture => parse_copy_buffer_endpoint(cx, enc, arg(args, 0), GpuBufferUsage::COPY_SRC)?,
        _ => parse_copy_texture_endpoint(cx, enc, arg(args, 0), GpuTextureUsage::COPY_SRC)?,
    };
    let dst_res = match kind {
        CopyKind::TextureToBuffer => parse_copy_buffer_endpoint(cx, enc, arg(args, 1), GpuBufferUsage::COPY_DST)?,
        _ => parse_copy_texture_endpoint(cx, enc, arg(args, 1), GpuTextureUsage::COPY_DST)?,
    };
    let extent = parse_extent_3d(cx, arg(args, 2))?;
    record_command(cx, enc_id, |_, _, _| {
        let (src, s) = src_res?;
        let (dst, d) = dst_res?;
        if let Some(msg) = copy_error((&src, s), (&dst, d), extent) { return Err(msg); }
        Ok(GpuCommand::CopyTexture(GpuTextureCopyOp { src, dst, extent, linear_filter: false }))
    })
}

fn enc_clear_buffer(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let enc_id = HostClass::GpuCommandEncoder.receiver(cx, this)?;
    let buf_id = HostClass::GpuBuffer.receiver(cx, arg(args, 0))?;
    let off_v = arg(args, 1);
    let size_v = arg(args, 2);
    let offset = if off_v.is_undefined() { 0 } else { to_u64_enforced(cx, off_v, "offset")? };
    let size_opt = if size_v.is_undefined() { None } else { Some(to_u64_enforced(cx, size_v, "size")?) };
    retain(cx.vm, this, arg(args, 0));

    record_command(cx, enc_id, |dev_id, buffers, _| {
        let b = buffers.get(&buf_id).ok_or("Unknown GPUBuffer")?;
        let size = size_opt.unwrap_or_else(|| b.size.saturating_sub(offset));
        if b.device_id != dev_id || !b.valid {
            return Err("clearBuffer names an invalid buffer or one of another device".into());
        }
        if !b.usage.contains(GpuBufferUsage::COPY_DST) { return Err("clearBuffer buffer lacks COPY_DST usage".into()); }
        if offset % 4 != 0 || size % 4 != 0 || offset.checked_add(size).is_none_or(|e| e > b.size) {
            return Err("clearBuffer range invalid".into());
        }
        let buffer = b.backend_id.ok_or("Invalid buffer")?;
        Ok(GpuCommand::ClearBuffer { buffer, offset, size })
    })
}

fn enc_resolve_query_set(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let enc_id = HostClass::GpuCommandEncoder.receiver(cx, this)?;
    let qs_id = HostClass::GpuQuerySet.receiver(cx, arg(args, 0))?;
    let first = cx.to_uint32(arg(args, 1))?;
    let count = cx.to_uint32(arg(args, 2))?;
    let dst_id = HostClass::GpuBuffer.receiver(cx, arg(args, 3))?;
    let dst_off = to_u64_enforced(cx, arg(args, 4), "destinationOffset")?;
    retain(cx.vm, this, arg(args, 0));
    retain(cx.vm, this, arg(args, 3));

    record_command(cx, enc_id, |dev_id, buffers, queries| {
        let (Some(q), Some(b)) = (queries.get(&qs_id), buffers.get(&dst_id)) else {
            return Err("Invalid querySet or destination buffer".into());
        };
        let bytes = u64::from(count) * 8;
        if q.device_id != dev_id || b.device_id != dev_id || !b.valid {
            return Err("resolveQuerySet names an invalid buffer or a query set or buffer of another device".into());
        }
        if !q.valid { return Err("Invalid GPUQuerySet".into()); }
        if first.saturating_add(count) > q.count { return Err("resolveQuerySet range exceeds query count".into()); }
        if !b.usage.contains(GpuBufferUsage::QUERY_RESOLVE) {
            return Err("resolveQuerySet destination lacks QUERY_RESOLVE usage".into());
        }
        if dst_off % 256 != 0 || dst_off.checked_add(bytes).is_none_or(|e| e > b.size) {
            return Err("resolveQuerySet destination range invalid".into());
        }
        let (Some(dst), Some(src)) = (b.backend_id, q.buffer) else {
            return Err("Invalid destination buffer".into());
        };
        let src_offset = u64::from(first) * 8;
        Ok(GpuCommand::CopyBufferToBuffer { src, src_offset, dst, dst_offset: dst_off, size: bytes })
    })
}

fn enc_finish(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let enc_id = HostClass::GpuCommandEncoder.receiver(cx, this)?;
    let label = opt_label(cx, arg(args, 0))?;
    let (dev_id, cb_val, err) = with_state(cx, |vm, s| {
        let enc = s
            .command_encoders
            .get_mut(&enc_id)
            .ok_or_else(|| vm.type_error("Invalid GPUCommandEncoder"))?;
        let dev_id = enc.device_id;
        let dev_obj = enc.device_obj;
        let err = match enc.state {
            EncoderState::Open => enc.validation.finish("finish"),
            EncoderState::Locked => Some("GPUCommandEncoder is locked by a pass that has not ended".to_string()),
            EncoderState::Ended => Some("GPUCommandEncoder is already finished".to_string()),
        };
        enc.state = EncoderState::Ended;
        let valid = err.is_none();
        let commands = if valid { std::mem::take(&mut enc.commands) } else { Vec::new() };
        // The command buffer keeps its encoder, and so every resource its commands name, alive.
        let (cb_id, obj) = s.fresh_host(vm, HostClass::GpuCommandBuffer, vec![JsValue::from_obj(dev_obj), this]);
        s.command_buffers.insert(
            cb_id,
            CommandBufferState { device_id: dev_id, commands, used: false, valid, label },
        );
        Ok((dev_id, JsValue::from_obj(obj), err))
    })?;
    creation_result(cx, dev_id, cb_val, err.map(GpuError::Validation))
}
