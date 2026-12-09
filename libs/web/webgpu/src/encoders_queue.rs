#![forbid(unsafe_code)]

//! `GPUCommandEncoder`, `GPUCommandBuffer`, and shared pass bind-group helpers.

use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue, ObjId};
use makepad_web_types::{
    GpuBufferUsage, GpuColorAttachment, GpuCommand, GpuDepthStencilAttachment, GpuLoadOp,
    GpuRenderTarget, GpuResourceBinding, GpuTextureAspect, GpuTextureCopyEndpoint,
    GpuTextureCopyOp, GpuTextureUsage,
};

use crate::adapter_device::record_device_error;
use crate::helpers::{
    accessor, arg, collect_sequence, method, opt_bool, opt_f32, opt_label, opt_str, opt_u32,
    opt_u32_opt, opt_u64, prop, to_u64_enforced, with_state,
};
use crate::parse::{
    parse_color, parse_extent_3d, parse_origin_3d, parse_store_op, parse_texture_aspect,
};
use crate::passes::{ComputePassState, RenderPassState};
use crate::resources::TextureBacking;
use crate::{GpuErrorKind, HostClass, WebGpuHostState};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EncoderState {
    Open,
    Locked,
    Ended,
}

pub(crate) struct CommandEncoderState {
    pub device_id: u64,
    pub device_obj: ObjId,
    pub state: EncoderState,
    pub commands: Vec<GpuCommand>,
    pub valid: bool,
    pub label: String,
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
    accessor(vm, ep, "label", Some(enc_get_label), Some(enc_set_label));
    method(vm, ep, "beginRenderPass", 1, enc_begin_render_pass);
    method(vm, ep, "beginComputePass", 0, enc_begin_compute_pass);
    method(vm, ep, "copyBufferToBuffer", 5, enc_copy_buffer_to_buffer);
    method(vm, ep, "copyBufferToTexture", 3, enc_copy_buffer_to_texture);
    method(vm, ep, "copyTextureToBuffer", 3, enc_copy_texture_to_buffer);
    method(vm, ep, "copyTextureToTexture", 3, enc_copy_texture_to_texture);
    method(vm, ep, "clearBuffer", 1, enc_clear_buffer);
    method(vm, ep, "resolveQuerySet", 5, enc_resolve_query_set);
    method(vm, ep, "pushDebugGroup", 1, enc_noop_debug);
    method(vm, ep, "popDebugGroup", 0, enc_noop_debug);
    method(vm, ep, "insertDebugMarker", 1, enc_noop_debug);
    method(vm, ep, "finish", 0, enc_finish);

    let cbp = state.proto(HostClass::GpuCommandBuffer);
    accessor(vm, cbp, "label", Some(cb_get_label), Some(cb_set_label));
}

pub(crate) fn parse_dynamic_offsets(cx: &mut JsContext<'_>, args: &[JsValue]) -> JsResult<Vec<u32>> {
    let offsets_v = arg(args, 2);
    if offsets_v.is_nullish() {
        return Ok(Vec::new());
    }
    let start_v = arg(args, 3);
    let len_v = arg(args, 4);
    if !start_v.is_undefined() || !len_v.is_undefined() {
        let start = if start_v.is_undefined() { 0 } else { cx.to_uint32(start_v)? as usize };
        let count = if len_v.is_undefined() { 0 } else { cx.to_uint32(len_v)? as usize };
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
        out.push(cx.to_uint32(item)?);
    }
    Ok(out)
}

pub(crate) fn collect_active_bindings(
    state: &WebGpuHostState,
    bind_groups: &[Option<(u64, Vec<u32>)>; 4],
) -> Vec<GpuResourceBinding> {
    let mut out = Vec::new();
    for (group_idx, slot) in bind_groups.iter().enumerate() {
        let Some((bg_id, dyn_offsets)) = slot else { continue };
        let Some(bg) = state.bind_groups.get(bg_id) else { continue };
        if !bg.valid { continue; }
        let mut dyn_cursor = 0usize;
        for entry in &bg.entries {
            let dyn_off = if entry.has_dynamic_offset {
                let v = dyn_offsets.get(dyn_cursor).copied().unwrap_or(0);
                dyn_cursor += 1;
                u64::from(v)
            } else {
                0
            };
            out.push(entry.to_gpu_binding(group_idx as u32, dyn_off));
        }
    }
    out
}

pub(crate) fn device_create_command_encoder(
    cx: &mut JsContext<'_>,
    this: JsValue,
    args: &[JsValue],
) -> JsResult<JsValue> {
    let dev_id = with_state(cx, |vm, s| s.receiver_id(vm, this, HostClass::GpuDevice))?;
    let label = opt_label(cx, arg(args, 0))?;
    let dev_obj = this.as_obj().unwrap();
    with_state(cx, |vm, s| {
        let id = s.fresh_id();
        let obj = s.alloc_host(vm, HostClass::GpuCommandEncoder, id, vec![this]);
        s.command_encoders.insert(
            id,
            CommandEncoderState {
                device_id: dev_id,
                device_obj: dev_obj,
                state: EncoderState::Open,
                commands: Vec::new(),
                valid: true,
                label,
            },
        );
        Ok(JsValue::from_obj(obj))
    })
}

fn enc_get_label(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuCommandEncoder)?;
        let l = s.command_encoders.get(&id).map_or("", |e| e.label.as_str()).to_string();
        Ok(vm.new_string(&l))
    })
}

fn enc_set_label(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let text = cx.to_string(arg(args, 0))?.to_string();
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuCommandEncoder)?;
        if let Some(e) = s.command_encoders.get_mut(&id) { e.label = text; }
        Ok(JsValue::UNDEFINED)
    })
}

fn enc_noop_debug(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_state(cx, |vm, s| { s.receiver_id(vm, this, HostClass::GpuCommandEncoder)?; Ok(JsValue::UNDEFINED) })
}

/// The render target of attachment view `vid` of a pass on device `dev_id`: a view of this
/// device's texture with RENDER_ATTACHMENT usage, one mip level and one array layer.
fn view_to_render_target(state: &mut WebGpuHostState, vid: u64, dev_id: u64) -> Result<GpuRenderTarget, String> {
    let v = state.texture_views.get(&vid).ok_or("unknown GPUTextureView")?;
    if v.device_id != dev_id {
        return Err("the view belongs to another device".into());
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
            array_layer: v.base_array_layer,
        },
    })
}

fn enc_begin_render_pass(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let enc_id = with_state(cx, |vm, s| s.receiver_id(vm, this, HostClass::GpuCommandEncoder))?;
    let desc = arg(args, 0);
    if desc.is_nullish() {
        return Err(cx.vm.type_error("beginRenderPass requires a GPURenderPassDescriptor"));
    }
    let label = opt_label(cx, desc)?;
    let ts_writes = prop(cx, desc, "timestampWrites")?;
    let mut validation_err = if !ts_writes.is_nullish() {
        Some("timestampWrites is disabled (timestamp-query not supported)".to_string())
    } else {
        None
    };

    let enc_dev = with_state(cx, |_, s| Ok(s.command_encoders.get(&enc_id).map_or(0, |e| e.device_id)))?;
    let ca_v = prop(cx, desc, "colorAttachments")?;
    let ca_items = collect_sequence(cx, ca_v)?;
    let mut color_attachments = Vec::with_capacity(ca_items.len());
    for item in ca_items {
        if item.is_nullish() { continue; }
        let view_v = prop(cx, item, "view")?;
        let view_id = with_state(cx, |vm, s| s.receiver_id(vm, view_v, HostClass::GpuTextureView))?;
        let resolve_v = prop(cx, item, "resolveTarget")?;
        let resolve_id = if resolve_v.is_nullish() {
            None
        } else {
            Some(with_state(cx, |vm, s| s.receiver_id(vm, resolve_v, HostClass::GpuTextureView))?)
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
        let store_s = opt_str(cx, item, "storeOp")?
            .ok_or_else(|| cx.vm.type_error("colorAttachment.storeOp is required"))?;
        let store_op = parse_store_op(&store_s)
            .ok_or_else(|| cx.vm.type_error(&format!("Invalid storeOp: {store_s}")))?;
        let (target, resolve) = with_state(cx, |_, s| {
            Ok((view_to_render_target(s, view_id, enc_dev), resolve_id.map(|rid| view_to_render_target(s, rid, enc_dev))))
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
            Ok(t) => color_attachments.push(GpuColorAttachment { target: t, resolve_target, load_op, store_op }),
            Err(why) => { validation_err.get_or_insert_with(|| format!("Invalid colorAttachment texture view: {why}")); }
        }
    }

    let ds_v = prop(cx, desc, "depthStencilAttachment")?;
    let depth_stencil_attachment = if ds_v.is_nullish() {
        None
    } else {
        let view_v = prop(cx, ds_v, "view")?;
        let view_id = with_state(cx, |vm, s| s.receiver_id(vm, view_v, HostClass::GpuTextureView))?;
        let depth_load_op = match opt_str(cx, ds_v, "depthLoadOp")? {
            Some(s) if s == "load" => Some(GpuLoadOp::Load),
            Some(s) if s == "clear" => Some(GpuLoadOp::Clear(opt_f32(cx, ds_v, "depthClearValue", 1.0)?)),
            Some(s) => return Err(cx.vm.type_error(&format!("Invalid depthLoadOp: {s}"))),
            None => None,
        };
        let depth_store_op = match opt_str(cx, ds_v, "depthStoreOp")? {
            Some(s) => Some(parse_store_op(&s).ok_or_else(|| cx.vm.type_error("Invalid depthStoreOp"))?),
            None => None,
        };
        let depth_read_only = opt_bool(cx, ds_v, "depthReadOnly", false)?;
        let stencil_load_op = match opt_str(cx, ds_v, "stencilLoadOp")? {
            Some(s) if s == "load" => Some(GpuLoadOp::Load),
            Some(s) if s == "clear" => Some(GpuLoadOp::Clear(opt_u32(cx, ds_v, "stencilClearValue", 0)?)),
            Some(s) => return Err(cx.vm.type_error(&format!("Invalid stencilLoadOp: {s}"))),
            None => None,
        };
        let stencil_store_op = match opt_str(cx, ds_v, "stencilStoreOp")? {
            Some(s) => Some(parse_store_op(&s).ok_or_else(|| cx.vm.type_error("Invalid stencilStoreOp"))?),
            None => None,
        };
        let stencil_read_only = opt_bool(cx, ds_v, "stencilReadOnly", false)?;
        let target = match with_state(cx, |_, s| Ok(view_to_render_target(s, view_id, enc_dev)))? {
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

    let (dev_id, pass_val) = with_state(cx, |vm, s| {
        let (dev_id, dev_obj, state_ok) = {
            let enc = s.command_encoders.get_mut(&enc_id).ok_or_else(|| vm.type_error("Invalid GPUCommandEncoder"))?;
            let ok = enc.state == EncoderState::Open;
            if ok { enc.state = EncoderState::Locked; } else { enc.valid = false; }
            (enc.device_id, enc.device_obj, ok)
        };
        if !state_ok {
            validation_err.get_or_insert_with(|| "CommandEncoder is not open for beginRenderPass".into());
        }
        let max_ca = s.devices.get(&dev_id).map_or(4, |d| d.limits.max_color_attachments);
        if color_attachments.len() as u32 > max_ca {
            validation_err.get_or_insert_with(|| format!("colorAttachments count exceeds {max_ca}"));
        }
        let pid = s.fresh_id();
        let obj = s.alloc_host(vm, HostClass::GpuRenderPassEncoder, pid, vec![this, JsValue::from_obj(dev_obj)]);
        s.render_passes.insert(
            pid,
            RenderPassState {
                device_id: dev_id,
                encoder_id: enc_id,
                color_attachments,
                depth_stencil_attachment,
                commands: Vec::new(),
                bind_groups: Default::default(),
                bindings_dirty: false,
                ended: false,
                valid: validation_err.is_none(),
                draw_count: 0,
                label,
            },
        );
        Ok((dev_id, JsValue::from_obj(obj)))
    })?;

    if let Some(msg) = validation_err {
        record_device_error(cx, dev_id, GpuErrorKind::Validation, &msg)?;
    }
    Ok(pass_val)
}

fn enc_begin_compute_pass(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let enc_id = with_state(cx, |vm, s| s.receiver_id(vm, this, HostClass::GpuCommandEncoder))?;
    let desc = arg(args, 0);
    let label = opt_label(cx, desc)?;
    let ts_writes = prop(cx, desc, "timestampWrites")?;
    let mut validation_err = if !ts_writes.is_nullish() {
        Some("timestampWrites is disabled (timestamp-query not supported)".to_string())
    } else {
        None
    };

    let (dev_id, pass_val) = with_state(cx, |vm, s| {
        let (dev_id, dev_obj, state_ok) = {
            let enc = s.command_encoders.get_mut(&enc_id).ok_or_else(|| vm.type_error("Invalid GPUCommandEncoder"))?;
            let ok = enc.state == EncoderState::Open;
            if ok { enc.state = EncoderState::Locked; } else { enc.valid = false; }
            (enc.device_id, enc.device_obj, ok)
        };
        if !state_ok {
            validation_err.get_or_insert_with(|| "CommandEncoder is not open for beginComputePass".into());
        }
        let pid = s.fresh_id();
        let obj = s.alloc_host(vm, HostClass::GpuComputePassEncoder, pid, vec![this, JsValue::from_obj(dev_obj)]);
        s.compute_passes.insert(
            pid,
            ComputePassState {
                device_id: dev_id,
                encoder_id: enc_id,
                commands: Vec::new(),
                bind_groups: Default::default(),
                bindings_dirty: false,
                ended: false,
                valid: validation_err.is_none(),
                dispatch_count: 0,
                label,
            },
        );
        Ok((dev_id, JsValue::from_obj(obj)))
    })?;

    if let Some(msg) = validation_err {
        record_device_error(cx, dev_id, GpuErrorKind::Validation, &msg)?;
    }
    Ok(pass_val)
}

fn enc_copy_buffer_to_buffer(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let enc_id = with_state(cx, |vm, s| s.receiver_id(vm, this, HostClass::GpuCommandEncoder))?;
    let src_id = with_state(cx, |vm, s| s.receiver_id(vm, arg(args, 0), HostClass::GpuBuffer))?;
    let src_off = to_u64_enforced(cx, arg(args, 1), "sourceOffset")?;
    let dst_id = with_state(cx, |vm, s| s.receiver_id(vm, arg(args, 2), HostClass::GpuBuffer))?;
    let dst_off = to_u64_enforced(cx, arg(args, 3), "destinationOffset")?;
    let size = to_u64_enforced(cx, arg(args, 4), "size")?;

    let (dev_id, err) = with_state(cx, |_, s| {
        let Some((dev_id, st)) = s.command_encoders.get(&enc_id).map(|e| (e.device_id, e.state)) else {
            return Ok((0, None));
        };
        if st != EncoderState::Open {
            if let Some(e) = s.command_encoders.get_mut(&enc_id) { e.valid = false; }
            return Ok((dev_id, Some("CommandEncoder is not open".to_string())));
        }
        let err: Option<String> = match (s.buffers.get(&src_id), s.buffers.get(&dst_id)) {
            (Some(sb), Some(db)) => {
                if !sb.usage.contains(GpuBufferUsage::COPY_SRC) {
                    Some("Source buffer lacks COPY_SRC usage".into())
                } else if !db.usage.contains(GpuBufferUsage::COPY_DST) {
                    Some("Destination buffer lacks COPY_DST usage".into())
                } else if src_off % 4 != 0 || dst_off % 4 != 0 || size % 4 != 0 {
                    Some("copyBufferToBuffer offsets and size must be multiples of 4".into())
                } else if src_off.checked_add(size).is_none_or(|e| e > sb.size)
                    || dst_off.checked_add(size).is_none_or(|e| e > db.size)
                {
                    Some("copyBufferToBuffer out of bounds".into())
                } else if let (Some(src), Some(dst)) = (sb.backend_id, db.backend_id) {
                    if let Some(enc) = s.command_encoders.get_mut(&enc_id) {
                        enc.commands.push(GpuCommand::CopyBufferToBuffer {
                            src, src_offset: src_off, dst, dst_offset: dst_off, size,
                        });
                    }
                    None
                } else {
                    Some("Invalid source or destination buffer".into())
                }
            }
            _ => Some("Unknown source or destination buffer".into()),
        };
        if err.is_some() {
            if let Some(e) = s.command_encoders.get_mut(&enc_id) { e.valid = false; }
        }
        Ok((dev_id, err))
    })?;
    if let Some(msg) = err {
        record_device_error(cx, dev_id, GpuErrorKind::Validation, &msg)?;
    }
    Ok(JsValue::UNDEFINED)
}

fn parse_copy_buffer_endpoint(
    cx: &mut JsContext<'_>,
    val: JsValue,
    required_usage: GpuBufferUsage,
) -> JsResult<Result<GpuTextureCopyEndpoint, String>> {
    let buf_v = prop(cx, val, "buffer")?;
    let buf_id = with_state(cx, |vm, s| s.receiver_id(vm, buf_v, HostClass::GpuBuffer))?;
    let offset = opt_u64(cx, val, "offset", 0)?;
    let bytes_per_row = opt_u32_opt(cx, val, "bytesPerRow")?;
    let rows_per_image = opt_u32_opt(cx, val, "rowsPerImage")?;
    with_state(cx, |_, s| {
        let Some(b) = s.buffers.get(&buf_id) else { return Ok(Err("Unknown GPUBuffer".into())); };
        if !b.usage.contains(required_usage) { return Ok(Err("GPUBuffer lacks required copy usage".into())); }
        let Some(bid) = b.backend_id else { return Ok(Err("GPUBuffer is invalid or destroyed".into())); };
        Ok(Ok(GpuTextureCopyEndpoint::Buffer { buffer: bid, offset, bytes_per_row, rows_per_image }))
    })
}

fn parse_copy_texture_endpoint(
    cx: &mut JsContext<'_>,
    val: JsValue,
    required_usage: GpuTextureUsage,
) -> JsResult<Result<GpuTextureCopyEndpoint, String>> {
    let tex_v = prop(cx, val, "texture")?;
    let tex_id = with_state(cx, |vm, s| s.receiver_id(vm, tex_v, HostClass::GpuTexture))?;
    let mip_level = opt_u32(cx, val, "mipLevel", 0)?;
    let origin_v = prop(cx, val, "origin")?;
    let origin = parse_origin_3d(cx, origin_v)?;
    let aspect = match opt_str(cx, val, "aspect")? {
        Some(s) => parse_texture_aspect(&s).ok_or_else(|| cx.vm.type_error("Invalid aspect"))?,
        None => GpuTextureAspect::All,
    };
    with_state(cx, |_, s| {
        let Some(t) = s.textures.get(&tex_id) else { return Ok(Err("Unknown GPUTexture".into())); };
        if !t.usage.contains(required_usage) { return Ok(Err("GPUTexture lacks required copy usage".into())); }
        Ok(Ok(match t.backing {
            TextureBacking::DeviceTexture(tid) => {
                GpuTextureCopyEndpoint::Texture { texture: tid, mip_level, origin, aspect }
            }
            TextureBacking::CanvasSurface(sid) => GpuTextureCopyEndpoint::Canvas(sid),
        }))
    })
}

fn push_copy_texture_cmd(
    cx: &mut JsContext<'_>,
    enc_id: u64,
    src_res: Result<GpuTextureCopyEndpoint, String>,
    dst_res: Result<GpuTextureCopyEndpoint, String>,
    extent: [u32; 3],
) -> JsResult<JsValue> {
    let (dev_id, err) = with_state(cx, |_, s| {
        let Some(enc) = s.command_encoders.get_mut(&enc_id) else { return Ok((0, None)); };
        let dev_id = enc.device_id;
        if enc.state != EncoderState::Open {
            enc.valid = false;
            return Ok((dev_id, Some("CommandEncoder is not open".to_string())));
        }
        match (src_res, dst_res) {
            (Ok(src), Ok(dst)) => {
                enc.commands.push(GpuCommand::CopyTexture(GpuTextureCopyOp {
                    src, dst, extent, linear_filter: false,
                }));
                Ok((dev_id, None))
            }
            (Err(m), _) | (_, Err(m)) => {
                enc.valid = false;
                Ok((dev_id, Some(m)))
            }
        }
    })?;
    if let Some(msg) = err {
        record_device_error(cx, dev_id, GpuErrorKind::Validation, &msg)?;
    }
    Ok(JsValue::UNDEFINED)
}

fn enc_copy_buffer_to_texture(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let enc_id = with_state(cx, |vm, s| s.receiver_id(vm, this, HostClass::GpuCommandEncoder))?;
    let src = parse_copy_buffer_endpoint(cx, arg(args, 0), GpuBufferUsage::COPY_SRC)?;
    let dst = parse_copy_texture_endpoint(cx, arg(args, 1), GpuTextureUsage::COPY_DST)?;
    let extent = parse_extent_3d(cx, arg(args, 2))?;
    push_copy_texture_cmd(cx, enc_id, src, dst, extent)
}

fn enc_copy_texture_to_buffer(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let enc_id = with_state(cx, |vm, s| s.receiver_id(vm, this, HostClass::GpuCommandEncoder))?;
    let src = parse_copy_texture_endpoint(cx, arg(args, 0), GpuTextureUsage::COPY_SRC)?;
    let dst = parse_copy_buffer_endpoint(cx, arg(args, 1), GpuBufferUsage::COPY_DST)?;
    let extent = parse_extent_3d(cx, arg(args, 2))?;
    push_copy_texture_cmd(cx, enc_id, src, dst, extent)
}

fn enc_copy_texture_to_texture(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let enc_id = with_state(cx, |vm, s| s.receiver_id(vm, this, HostClass::GpuCommandEncoder))?;
    let src = parse_copy_texture_endpoint(cx, arg(args, 0), GpuTextureUsage::COPY_SRC)?;
    let dst = parse_copy_texture_endpoint(cx, arg(args, 1), GpuTextureUsage::COPY_DST)?;
    let extent = parse_extent_3d(cx, arg(args, 2))?;
    push_copy_texture_cmd(cx, enc_id, src, dst, extent)
}

fn enc_clear_buffer(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let enc_id = with_state(cx, |vm, s| s.receiver_id(vm, this, HostClass::GpuCommandEncoder))?;
    let buf_id = with_state(cx, |vm, s| s.receiver_id(vm, arg(args, 0), HostClass::GpuBuffer))?;
    let off_v = arg(args, 1);
    let size_v = arg(args, 2);
    let offset = if off_v.is_undefined() { 0 } else { to_u64_enforced(cx, off_v, "offset")? };
    let size_opt = if size_v.is_undefined() { None } else { Some(to_u64_enforced(cx, size_v, "size")?) };

    let (dev_id, err) = with_state(cx, |_, s| {
        let Some((dev_id, st)) = s.command_encoders.get(&enc_id).map(|e| (e.device_id, e.state)) else {
            return Ok((0, None));
        };
        if st != EncoderState::Open {
            if let Some(e) = s.command_encoders.get_mut(&enc_id) { e.valid = false; }
            return Ok((dev_id, Some("CommandEncoder is not open".to_string())));
        }
        let err: Option<String> = match s.buffers.get(&buf_id) {
            Some(b) => {
                let sz = size_opt.unwrap_or_else(|| b.size.saturating_sub(offset));
                if !b.usage.contains(GpuBufferUsage::COPY_DST) {
                    Some("clearBuffer buffer lacks COPY_DST usage".into())
                } else if offset % 4 != 0 || sz % 4 != 0 || offset.checked_add(sz).is_none_or(|e| e > b.size) {
                    Some("clearBuffer range invalid".into())
                } else if let Some(bid) = b.backend_id {
                    if let Some(e) = s.command_encoders.get_mut(&enc_id) {
                        e.commands.push(GpuCommand::ClearBuffer { buffer: bid, offset, size: sz });
                    }
                    None
                } else {
                    Some("Invalid buffer".into())
                }
            }
            None => Some("Unknown GPUBuffer".into()),
        };
        if err.is_some() {
            if let Some(e) = s.command_encoders.get_mut(&enc_id) { e.valid = false; }
        }
        Ok((dev_id, err))
    })?;
    if let Some(msg) = err {
        record_device_error(cx, dev_id, GpuErrorKind::Validation, &msg)?;
    }
    Ok(JsValue::UNDEFINED)
}

fn enc_resolve_query_set(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let enc_id = with_state(cx, |vm, s| s.receiver_id(vm, this, HostClass::GpuCommandEncoder))?;
    let qs_id = with_state(cx, |vm, s| s.receiver_id(vm, arg(args, 0), HostClass::GpuQuerySet))?;
    let first = cx.to_uint32(arg(args, 1))?;
    let count = cx.to_uint32(arg(args, 2))?;
    let dst_id = with_state(cx, |vm, s| s.receiver_id(vm, arg(args, 3), HostClass::GpuBuffer))?;
    let dst_off = to_u64_enforced(cx, arg(args, 4), "destinationOffset")?;

    let (dev_id, err) = with_state(cx, |_, s| {
        let dev_id = s.command_encoders.get(&enc_id).map_or(0, |e| e.device_id);
        let err: Option<String> = match (s.query_sets.get(&qs_id), s.buffers.get(&dst_id)) {
            (Some(q), Some(b)) => {
                let bytes = u64::from(count).saturating_mul(8);
                if !q.valid || q.destroyed {
                    Some("Invalid or destroyed GPUQuerySet".into())
                } else if first.saturating_add(count) > q.count {
                    Some("resolveQuerySet range exceeds query count".into())
                } else if !b.usage.contains(GpuBufferUsage::QUERY_RESOLVE) {
                    Some("resolveQuerySet destination lacks QUERY_RESOLVE usage".into())
                } else if dst_off % 256 != 0 || dst_off.checked_add(bytes).is_none_or(|e| e > b.size) {
                    Some("resolveQuerySet destination range invalid".into())
                } else if let Some(bid) = b.backend_id {
                    if let Some(enc) = s.command_encoders.get_mut(&enc_id) {
                        enc.commands.push(GpuCommand::ClearBuffer { buffer: bid, offset: dst_off, size: bytes });
                    }
                    None
                } else {
                    Some("Invalid destination buffer".into())
                }
            }
            _ => Some("Invalid querySet or destination buffer".into()),
        };
        Ok((dev_id, err))
    })?;
    if let Some(msg) = err {
        record_device_error(cx, dev_id, GpuErrorKind::Validation, &msg)?;
    }
    Ok(JsValue::UNDEFINED)
}

fn enc_finish(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let enc_id = with_state(cx, |vm, s| s.receiver_id(vm, this, HostClass::GpuCommandEncoder))?;
    let label = opt_label(cx, arg(args, 0))?;
    let (dev_id, cb_val, err) = with_state(cx, |vm, s| {
        let enc = s
            .command_encoders
            .get_mut(&enc_id)
            .ok_or_else(|| vm.type_error("Invalid GPUCommandEncoder"))?;
        let dev_id = enc.device_id;
        let dev_obj = enc.device_obj;
        let mut err = None;
        if enc.state != EncoderState::Open {
            err = Some("GPUCommandEncoder is locked or already finished".to_string());
            enc.valid = false;
        }
        enc.state = EncoderState::Ended;
        let valid = enc.valid && err.is_none();
        let commands = if valid { std::mem::take(&mut enc.commands) } else { Vec::new() };
        let cb_id = s.fresh_id();
        let obj = s.alloc_host(vm, HostClass::GpuCommandBuffer, cb_id, vec![JsValue::from_obj(dev_obj)]);
        s.command_buffers.insert(
            cb_id,
            CommandBufferState { device_id: dev_id, commands, used: false, valid, label },
        );
        Ok((dev_id, JsValue::from_obj(obj), err))
    })?;
    if let Some(msg) = err {
        record_device_error(cx, dev_id, GpuErrorKind::Validation, &msg)?;
    }
    Ok(cb_val)
}

fn cb_get_label(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuCommandBuffer)?;
        let l = s.command_buffers.get(&id).map_or("", |c| c.label.as_str()).to_string();
        Ok(vm.new_string(&l))
    })
}

fn cb_set_label(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let t = cx.to_string(arg(args, 0))?.to_string();
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuCommandBuffer)?;
        if let Some(c) = s.command_buffers.get_mut(&id) { c.label = t; }
        Ok(JsValue::UNDEFINED)
    })
}
