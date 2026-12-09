#![forbid(unsafe_code)]

//! `GPUCanvasContext`: `configure`, `unconfigure`, `getConfiguration`, `getCurrentTexture`,
//! resize tracking, and frame presentation.

use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{GcTracer, JsContext, JsException, JsValue, ObjId};
use makepad_web_types::{
    CanvasSurfaceDesc, GpuError, GpuSurfaceId, GpuTextureDimension, GpuTextureFormat,
    GpuTextureUsage,
};

use crate::adapter_device::record_gpu_error;
use crate::constants::{TEXTURE_USAGE_ALL_KNOWN, TEXTURE_USAGE_RENDER_ATTACHMENT};
use crate::helpers::{
    accessor, arg, define_readonly_field, method, opt_str, opt_u32, prop, throw_dom_exception,
    with_state,
};
use crate::parse::{parse_texture_format, texture_format_name};
use crate::resources::{TextureBacking, TextureState};
use crate::{HostClass, PresentedCanvas, WebGpuHostState};

pub(crate) struct CanvasContextState {
    pub canvas_obj: JsValue,
    pub width: u32,
    pub height: u32,
    pub device_id: Option<u64>,
    pub device_obj: Option<ObjId>,
    pub surface_id: Option<GpuSurfaceId>,
    pub format: GpuTextureFormat,
    pub usage: GpuTextureUsage,
    pub alpha_mode: String,
    pub color_space: String,
    pub current_texture_obj: Option<ObjId>,
    pub current_texture_id: Option<u64>,
    pub dirty: bool,
}

impl CanvasContextState {
    pub(crate) fn trace(&self, tr: &mut GcTracer<'_>) {
        tr.mark_value(self.canvas_obj);
        if let Some(d) = self.device_obj {
            tr.mark_obj(d);
        }
        if let Some(t) = self.current_texture_obj {
            tr.mark_obj(t);
        }
    }
}

pub(crate) fn install(vm: &mut Vm, state: &mut WebGpuHostState) {
    let ctx_p = state.proto(HostClass::GpuCanvasContext);
    accessor(vm, ctx_p, "canvas", Some(canvas_ctx_get_canvas), None);
    method(vm, ctx_p, "configure", 1, canvas_ctx_configure);
    method(vm, ctx_p, "unconfigure", 0, canvas_ctx_unconfigure);
    method(vm, ctx_p, "getConfiguration", 0, canvas_ctx_get_configuration);
    method(vm, ctx_p, "getCurrentTexture", 0, canvas_ctx_get_current_texture);
}

/// Creates a `GPUCanvasContext` host object bound to `canvas` (called by `HTMLCanvasElement.getContext("webgpu")`).
pub fn create_canvas_context(
    cx: &mut JsContext<'_>,
    canvas: JsValue,
    width: u32,
    height: u32,
) -> Result<(u64, JsValue), JsException> {
    with_state(cx, |vm, s| Ok(create_canvas_context_inner(vm, s, canvas, width, height)))
}

pub(crate) fn create_canvas_context_inner(
    vm: &mut Vm,
    state: &mut WebGpuHostState,
    canvas_obj: JsValue,
    width: u32,
    height: u32,
) -> (u64, JsValue) {
    let id = state.fresh_id();
    let obj = state.alloc_host(vm, HostClass::GpuCanvasContext, id, vec![canvas_obj]);
    state.canvas_contexts.insert(
        id,
        CanvasContextState {
            canvas_obj,
            width: width.max(1),
            height: height.max(1),
            device_id: None,
            device_obj: None,
            surface_id: None,
            format: GpuTextureFormat::Bgra8Unorm,
            usage: GpuTextureUsage::RENDER_ATTACHMENT,
            alpha_mode: "opaque".to_string(),
            color_space: "srgb".to_string(),
            current_texture_obj: None,
            current_texture_id: None,
            dirty: false,
        },
    );
    (id, JsValue::from_obj(obj))
}

pub(crate) fn resize_canvas_context_inner(
    state: &mut WebGpuHostState,
    ctx_id: u64,
    width: u32,
    height: u32,
) -> Result<(), GpuError> {
    let w = width.max(1);
    let h = height.max(1);
    let Some(ctx) = state.canvas_contexts.get_mut(&ctx_id) else {
        return Ok(());
    };
    if ctx.width == w && ctx.height == h {
        return Ok(());
    }
    ctx.width = w;
    ctx.height = h;
    ctx.current_texture_obj = None;
    ctx.current_texture_id = None;
    if let (Some(dev_id), Some(surf_id)) = (ctx.device_id, ctx.surface_id) {
        if let Some(dev) = state.devices.get_mut(&dev_id) {
            dev.backend.resize_canvas_surface(surf_id, w, h)?;
        }
    }
    Ok(())
}

pub(crate) fn present_dirty_canvases_inner(state: &mut WebGpuHostState) -> Vec<PresentedCanvas> {
    let dirty_ids: Vec<u64> = state
        .canvas_contexts
        .iter()
        .filter(|(_, c)| c.dirty && c.surface_id.is_some() && c.device_id.is_some())
        .map(|(&id, _)| id)
        .collect();
    let mut out = Vec::new();
    for ctx_id in dirty_ids {
        let Some(ctx) = state.canvas_contexts.get_mut(&ctx_id) else { continue };
        let (Some(dev_id), Some(surf_id)) = (ctx.device_id, ctx.surface_id) else { continue };
        let canvas_obj = ctx.canvas_obj;
        ctx.dirty = false;
        ctx.current_texture_obj = None;
        ctx.current_texture_id = None;
        if let Some(dev) = state.devices.get_mut(&dev_id) {
            if let Ok(surface) = dev.backend.present_canvas(surf_id) {
                out.push(PresentedCanvas { ctx_id, canvas_obj, surface });
            }
        }
    }
    out
}

fn canvas_ctx_get_canvas(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuCanvasContext)?;
        Ok(s.canvas_contexts.get(&id).map_or(JsValue::NULL, |c| c.canvas_obj))
    })
}

fn canvas_ctx_configure(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let ctx_id = with_state(cx, |vm, s| s.receiver_id(vm, this, HostClass::GpuCanvasContext))?;
    let cfg = arg(args, 0);
    if cfg.is_nullish() {
        return Err(cx.vm.type_error("GPUCanvasContext.configure requires a configuration object"));
    }
    let dev_val = prop(cx, cfg, "device")?;
    let dev_id = with_state(cx, |vm, s| s.receiver_id(vm, dev_val, HostClass::GpuDevice))?;
    let format_str = opt_str(cx, cfg, "format")?
        .ok_or_else(|| cx.vm.type_error("GPUCanvasConfiguration.format is required"))?;
    let format = parse_texture_format(&format_str)
        .ok_or_else(|| cx.vm.type_error(&format!("Invalid canvas texture format: {format_str}")))?;
    let usage_bits = opt_u32(cx, cfg, "usage", TEXTURE_USAGE_RENDER_ATTACHMENT)?;
    if usage_bits == 0 || (usage_bits & !TEXTURE_USAGE_ALL_KNOWN) != 0 {
        return Err(cx.vm.type_error("Invalid GPUTextureUsage flags"));
    }
    let alpha_mode = opt_str(cx, cfg, "alphaMode")?.unwrap_or_else(|| "opaque".to_string());
    if alpha_mode != "opaque" && alpha_mode != "premultiplied" {
        return Err(cx.vm.type_error(&format!("Invalid alphaMode: {alpha_mode}")));
    }
    let color_space = opt_str(cx, cfg, "colorSpace")?.unwrap_or_else(|| "srgb".to_string());

    let canvas_obj = with_state(cx, |_, s| {
        Ok(s.canvas_contexts.get(&ctx_id).map_or(JsValue::UNDEFINED, |c| c.canvas_obj))
    })?;
    let (cw, ch) = read_canvas_dims(cx, canvas_obj)?;

    let err = with_state(cx, |_, s| {
        if let Some(old_ctx) = s.canvas_contexts.get_mut(&ctx_id) {
            if let (Some(old_dev), Some(old_surf)) = (old_ctx.device_id.take(), old_ctx.surface_id.take()) {
                if let Some(d) = s.devices.get_mut(&old_dev) {
                    d.backend.destroy_canvas_surface(old_surf);
                }
            }
            if let Some(w) = cw { old_ctx.width = w.max(1); }
            if let Some(h) = ch { old_ctx.height = h.max(1); }
        }
        let (width, height) = s.canvas_contexts.get(&ctx_id).map_or((300, 150), |c| (c.width, c.height));
        let desc = CanvasSurfaceDesc {
            width,
            height,
            format,
            alpha: alpha_mode == "premultiplied",
            depth: false,
            stencil: false,
            antialias: false,
            premultiplied_alpha: alpha_mode == "premultiplied",
            preserve_drawing_buffer: false,
        };
        let res = match s.devices.get_mut(&dev_id) {
            Some(dev) => dev.backend.create_canvas_surface(desc),
            None => Err(GpuError::ContextLost("GPUDevice not found".into())),
        };
        match res {
            Ok(surf_id) => {
                if let Some(ctx) = s.canvas_contexts.get_mut(&ctx_id) {
                    ctx.device_id = Some(dev_id);
                    ctx.device_obj = dev_val.as_obj();
                    ctx.surface_id = Some(surf_id);
                    ctx.format = format;
                    ctx.usage = GpuTextureUsage(usage_bits);
                    ctx.alpha_mode = alpha_mode;
                    ctx.color_space = color_space;
                    ctx.current_texture_obj = None;
                    ctx.current_texture_id = None;
                    ctx.dirty = false;
                }
                Ok(None)
            }
            Err(e) => Ok(Some(e)),
        }
    })?;
    if let Some(e) = err {
        record_gpu_error(cx, dev_id, e)?;
    }
    Ok(JsValue::UNDEFINED)
}

fn canvas_ctx_unconfigure(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_state(cx, |vm, s| {
        let ctx_id = s.receiver_id(vm, this, HostClass::GpuCanvasContext)?;
        if let Some(ctx) = s.canvas_contexts.get_mut(&ctx_id) {
            if let (Some(dev_id), Some(surf_id)) = (ctx.device_id.take(), ctx.surface_id.take()) {
                if let Some(dev) = s.devices.get_mut(&dev_id) {
                    dev.backend.destroy_canvas_surface(surf_id);
                }
            }
            ctx.device_obj = None;
            ctx.current_texture_obj = None;
            ctx.current_texture_id = None;
            ctx.dirty = false;
        }
        Ok(JsValue::UNDEFINED)
    })
}

fn canvas_ctx_get_configuration(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_state(cx, |vm, s| {
        let ctx_id = s.receiver_id(vm, this, HostClass::GpuCanvasContext)?;
        let Some(ctx) = s.canvas_contexts.get(&ctx_id) else {
            return Ok(JsValue::NULL);
        };
        let Some(dev_obj) = ctx.device_obj else {
            return Ok(JsValue::NULL);
        };
        let obj = vm.new_object();
        let fmt = vm.new_string(texture_format_name(ctx.format));
        let alpha = vm.new_string(&ctx.alpha_mode);
        let cs = vm.new_string(&ctx.color_space);
        define_readonly_field(vm, obj, "device", JsValue::from_obj(dev_obj));
        define_readonly_field(vm, obj, "format", fmt);
        define_readonly_field(vm, obj, "usage", JsValue::from_i32(ctx.usage.0 as i32));
        define_readonly_field(vm, obj, "alphaMode", alpha);
        define_readonly_field(vm, obj, "colorSpace", cs);
        Ok(JsValue::from_obj(obj))
    })
}

fn canvas_ctx_get_current_texture(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let ctx_id = with_state(cx, |vm, s| s.receiver_id(vm, this, HostClass::GpuCanvasContext))?;
    let canvas_obj = with_state(cx, |_, s| {
        Ok(s.canvas_contexts.get(&ctx_id).map_or(JsValue::UNDEFINED, |c| c.canvas_obj))
    })?;
    let (cw, ch) = read_canvas_dims(cx, canvas_obj)?;

    with_state(cx, |vm, s| {
        if let (Some(w), Some(h)) = (cw, ch) {
            let _ = resize_canvas_context_inner(s, ctx_id, w, h);
        }
        let (dev_id, dev_obj, surf_id, width, height, format, usage, existing) = {
            let ctx = s.canvas_contexts.get_mut(&ctx_id).ok_or_else(|| {
                throw_dom_exception(vm, "InvalidStateError", "GPUCanvasContext is not configured")
            })?;
            let (Some(dev_id), Some(surf_id), Some(dev_obj)) = (ctx.device_id, ctx.surface_id, ctx.device_obj) else {
                return Err(throw_dom_exception(vm, "InvalidStateError", "GPUCanvasContext is not configured"));
            };
            ctx.dirty = true;
            (dev_id, dev_obj, surf_id, ctx.width, ctx.height, ctx.format, ctx.usage, ctx.current_texture_obj)
        };
        if let Some(tex_obj) = existing {
            return Ok(JsValue::from_obj(tex_obj));
        }
        let tex_id = s.fresh_id();
        let tex_obj = s.alloc_host(vm, HostClass::GpuTexture, tex_id, vec![JsValue::from_obj(dev_obj)]);
        s.textures.insert(
            tex_id,
            TextureState {
                device_id: dev_id,
                device_obj: dev_obj,
                backing: TextureBacking::CanvasSurface(surf_id),
                width,
                height,
                depth_or_array_layers: 1,
                mip_level_count: 1,
                sample_count: 1,
                dimension: GpuTextureDimension::D2,
                format,
                usage,
                label: String::new(),
                destroyed: false,
            },
        );
        if let Some(ctx) = s.canvas_contexts.get_mut(&ctx_id) {
            ctx.current_texture_obj = Some(tex_obj);
            ctx.current_texture_id = Some(tex_id);
        }
        Ok(JsValue::from_obj(tex_obj))
    })
}

fn read_canvas_dims(cx: &mut JsContext<'_>, canvas: JsValue) -> JsResult<(Option<u32>, Option<u32>)> {
    if canvas.is_nullish() {
        return Ok((None, None));
    }
    let w = prop(cx, canvas, "width")?;
    let h = prop(cx, canvas, "height")?;
    let cw = if !w.is_nullish() { Some(cx.to_uint32(w)?) } else { None };
    let ch = if !h.is_nullish() { Some(cx.to_uint32(h)?) } else { None };
    Ok((cw, ch))
}
