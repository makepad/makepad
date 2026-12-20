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
use crate::format_caps;
use crate::limit_checks::check_texture_size;
use crate::limits::ResolvedLimits;
use crate::constants::{TEXTURE_USAGE_ALL_KNOWN, TEXTURE_USAGE_RENDER_ATTACHMENT};
use crate::helpers::{
    accessor, define_readonly_field, method, opt_str, opt_u32, prop, throw_dom_exception,
    with_state,
};
use crate::parse::{texture_format_name, DescriptorEnum};
use crate::resources::{check_format_feature, read_view_formats, TextureBacking, TextureState};
use crate::{HostClass, PresentedCanvas, WebGpuHostState};

pub(crate) struct CanvasContextState {
    pub canvas_obj: JsValue,
    /// The canvas size the surface has (a resize is published only once the backend took it).
    pub width: u32,
    pub height: u32,
    /// The configuration's device: set while configured.
    pub device_id: Option<u64>,
    pub device_obj: Option<ObjId>,
    /// The configuration's surface: none while the canvas size is one the device cannot make
    /// (it is made once the size is valid again).
    pub surface_id: Option<GpuSurfaceId>,
    pub format: GpuTextureFormat,
    pub view_formats: Vec<GpuTextureFormat>,
    pub usage: GpuTextureUsage,
    pub alpha_mode: String,
    pub color_space: String,
    pub tone_mapping: String,
    pub current_texture_obj: Option<ObjId>,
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
    let (id, obj) = state.fresh_host(vm, HostClass::GpuCanvasContext, vec![canvas_obj]);
    state.canvas_contexts.insert(
        id,
        CanvasContextState {
            canvas_obj,
            width,
            height,
            device_id: None,
            device_obj: None,
            surface_id: None,
            format: GpuTextureFormat::Bgra8Unorm,
            view_formats: Vec::new(),
            usage: GpuTextureUsage::RENDER_ATTACHMENT,
            alpha_mode: "opaque".to_string(),
            color_space: "srgb".to_string(),
            tone_mapping: "standard".to_string(),
            current_texture_obj: None,
            dirty: false,
        },
    );
    (id, JsValue::from_obj(obj))
}

/// The canvas is now `width` x `height`: its surface follows, and the new size is published only
/// once the backend resized it (a failed resize is retried on the next one). A size the device
/// cannot make drops the surface until a valid size comes back.
pub(crate) fn resize_canvas_context_inner(
    state: &mut WebGpuHostState,
    ctx_id: u64,
    width: u32,
    height: u32,
) -> Result<(), GpuError> {
    let Some(ctx) = state.canvas_contexts.get_mut(&ctx_id) else {
        return Ok(());
    };
    if ctx.width == width && ctx.height == height {
        return Ok(());
    }
    ctx.current_texture_obj = None;
    if let (Some(dev_id), Some(surf_id)) = (ctx.device_id, ctx.surface_id) {
        if let Some(dev) = state.devices.get_mut(&dev_id) {
            if canvas_size_ok(width, height, &dev.limits).is_ok() {
                dev.backend.resize_canvas_surface(surf_id, width, height)?;
            } else {
                dev.backend.destroy_canvas_surface(surf_id);
                ctx.surface_id = None;
            }
        }
    }
    (ctx.width, ctx.height) = (width, height);
    Ok(())
}

/// The surface of a configured canvas whose size the device can make: the existing one, or one
/// made now. `Err` is why the current texture is invalid.
fn ensure_surface(state: &mut WebGpuHostState, ctx_id: u64) -> Result<GpuSurfaceId, GpuError> {
    let Some(ctx) = state.canvas_contexts.get_mut(&ctx_id) else { return Err(GpuError::Validation("unknown GPUCanvasContext".into())) };
    if let Some(surf) = ctx.surface_id {
        return Ok(surf);
    }
    let Some(dev) = ctx.device_id.and_then(|d| state.devices.get_mut(&d)) else {
        return Err(GpuError::ContextLost("GPUDevice not found".into()));
    };
    canvas_size_ok(ctx.width, ctx.height, &dev.limits).map_err(GpuError::Validation)?;
    let premultiplied = ctx.alpha_mode == "premultiplied";
    let surf = dev.backend.create_canvas_surface(CanvasSurfaceDesc {
        width: ctx.width,
        height: ctx.height,
        format: ctx.format,
        alpha: premultiplied,
        depth: false,
        stencil: false,
        antialias: false,
        premultiplied_alpha: premultiplied,
        preserve_drawing_buffer: false,
    })?;
    ctx.surface_id = Some(surf);
    Ok(surf)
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
        if let Some(dev) = state.devices.get_mut(&dev_id) {
            match dev.backend.present_canvas(surf_id) {
                Ok(surface) => out.push(PresentedCanvas { ctx_id, canvas_obj, surface }),
                Err(GpuError::QuotaExceeded(_)) => ctx.dirty = true,
                Err(_) => {}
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
    let (ctx_id, cfg) = HostClass::GpuCanvasContext
        .required_descriptor(cx, this, args, "GPUCanvasContext.configure requires a configuration object")?;
    let dev_val = prop(cx, cfg, "device")?;
    let dev_id = HostClass::GpuDevice.receiver(cx, dev_val)?;
    let format_str = opt_str(cx, cfg, "format")?
        .ok_or_else(|| cx.vm.type_error("GPUCanvasConfiguration.format is required"))?;
    let format = GpuTextureFormat::checked(cx, &format_str, "canvas texture format")?;
    check_format_feature(cx, dev_id, format)?;
    if !matches!(format, GpuTextureFormat::Bgra8Unorm | GpuTextureFormat::Rgba8Unorm | GpuTextureFormat::Rgba16Float) {
        return Err(cx.vm.type_error(&format!("{format_str} is not a canvas context format")));
    }
    let usage_bits = opt_u32(cx, cfg, "usage", TEXTURE_USAGE_RENDER_ATTACHMENT)?;
    if usage_bits == 0 || (usage_bits & !TEXTURE_USAGE_ALL_KNOWN) != 0 {
        return Err(cx.vm.type_error("Invalid GPUTextureUsage flags"));
    }
    let alpha_mode = opt_str(cx, cfg, "alphaMode")?.unwrap_or_else(|| "opaque".to_string());
    if alpha_mode != "opaque" && alpha_mode != "premultiplied" {
        return Err(cx.vm.type_error(&format!("Invalid alphaMode: {alpha_mode}")));
    }
    let color_space = opt_str(cx, cfg, "colorSpace")?.unwrap_or_else(|| "srgb".to_string());
    let tone_mapping_v = prop(cx, cfg, "toneMapping")?;
    let tone_mapping = match tone_mapping_v.is_nullish() {
        true => None,
        false => opt_str(cx, tone_mapping_v, "mode")?,
    }
    .unwrap_or_else(|| "standard".to_string());
    if tone_mapping != "standard" && tone_mapping != "extended" {
        return Err(cx.vm.type_error(&format!("Invalid GPUCanvasToneMappingMode: {tone_mapping}")));
    }
    let view_formats = read_view_formats(cx, dev_id, cfg)?;

    let canvas_obj = with_state(cx, |_, s| {
        Ok(s.canvas_contexts.get(&ctx_id).map_or(JsValue::UNDEFINED, |c| c.canvas_obj))
    })?;
    let (cw, ch) = read_canvas_dims(cx, canvas_obj)?;

    // The configuration replaces the old one (and its surface) even when invalid: its errors
    // report now and on each getCurrentTexture, and its surface waits for a size the device can make.
    let err = with_state(cx, |_, s| {
        let Some(ctx) = s.canvas_contexts.get_mut(&ctx_id) else { return Ok(None) };
        if let (Some(old_dev), Some(old_surf)) = (ctx.device_id.take(), ctx.surface_id.take()) {
            if let Some(d) = s.devices.get_mut(&old_dev) {
                d.backend.destroy_canvas_surface(old_surf);
            }
        }
        if let Some(w) = cw { ctx.width = w; }
        if let Some(h) = ch { ctx.height = h; }
        ctx.device_id = Some(dev_id);
        ctx.device_obj = dev_val.as_obj();
        ctx.format = format;
        ctx.view_formats = view_formats;
        ctx.usage = GpuTextureUsage(usage_bits);
        ctx.alpha_mode = alpha_mode;
        ctx.color_space = color_space;
        ctx.tone_mapping = tone_mapping;
        ctx.current_texture_obj = None;
        ctx.dirty = false;
        let config_err = s.canvas_contexts.get(&ctx_id).and_then(|ctx| configuration_error(s, ctx));
        Ok(config_err.or_else(|| ensure_surface(s, ctx_id).err()))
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
        let views: Vec<JsValue> = ctx.view_formats.iter().map(|&f| vm.new_string(texture_format_name(f))).collect();
        let views = vm.new_array(views);
        define_readonly_field(vm, obj, "viewFormats", JsValue::from_obj(views));
        let tone_mapping = vm.new_object();
        let mode = vm.new_string(&ctx.tone_mapping);
        define_readonly_field(vm, tone_mapping, "mode", mode);
        define_readonly_field(vm, obj, "toneMapping", JsValue::from_obj(tone_mapping));
        Ok(JsValue::from_obj(obj))
    })
}

fn canvas_ctx_get_current_texture(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let ctx_id = HostClass::GpuCanvasContext.receiver(cx, this)?;
    let canvas_obj = with_state(cx, |_, s| {
        Ok(s.canvas_contexts.get(&ctx_id).map_or(JsValue::UNDEFINED, |c| c.canvas_obj))
    })?;
    let (cw, ch) = read_canvas_dims(cx, canvas_obj)?;

    let (tex, err) = with_state(cx, |vm, s| {
        let configured = s.canvas_contexts.get(&ctx_id).is_some_and(|c| c.device_id.is_some() && c.device_obj.is_some());
        if !configured {
            return Err(throw_dom_exception(vm, "InvalidStateError", "GPUCanvasContext is not configured"));
        }
        let resized = match (cw, ch) {
            (Some(w), Some(h)) => resize_canvas_context_inner(s, ctx_id, w, h).err(),
            _ => None,
        };
        let config_err = s.canvas_contexts.get(&ctx_id).and_then(|ctx| configuration_error(s, ctx));
        let surface = match resized.or(config_err) {
            Some(e) => Err(e),
            None => ensure_surface(s, ctx_id),
        };
        let Some(ctx) = s.canvas_contexts.get_mut(&ctx_id) else { return Ok((JsValue::UNDEFINED, None)) };
        let (Some(dev_id), Some(dev_obj)) = (ctx.device_id, ctx.device_obj) else { return Ok((JsValue::UNDEFINED, None)) };
        if let Some(tex_obj) = ctx.current_texture_obj.filter(|_| surface.is_ok()) {
            ctx.dirty = true;
            return Ok((JsValue::from_obj(tex_obj), None));
        }
        // A texture the device could not make is an invalid one of the canvas size.
        let (width, height) = (cw.unwrap_or(ctx.width), ch.unwrap_or(ctx.height));
        let (format, usage, view_formats) = (ctx.format, ctx.usage, ctx.view_formats.clone());
        ctx.dirty = surface.is_ok();
        let surf_id = surface.as_ref().map_or(GpuSurfaceId(0), |&id| id);
        let size_err = surface.err();
        let (tex_id, tex_obj) = s.fresh_host(vm, HostClass::GpuTexture, vec![JsValue::from_obj(dev_obj)]);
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
                view_formats,
                usage,
                label: String::new(),
                destroyed: size_err.is_some(),
                valid: size_err.is_none(),
            },
        );
        if let Some(ctx) = s.canvas_contexts.get_mut(&ctx_id).filter(|_| size_err.is_none()) {
            ctx.current_texture_obj = Some(tex_obj);
        }
        Ok((JsValue::from_obj(tex_obj), size_err.map(|m| (dev_id, m))))
    })?;
    // An invalid configuration or a canvas size the device cannot make (zero or over the limit)
    // makes the current texture an invalid texture (WebGPU `getCurrentTexture` allocates it with
    // `createTexture`); a failed resize or surface reports its own error.
    if let Some((dev_id, e)) = err {
        record_gpu_error(cx, dev_id, e)?;
    }
    Ok(tex)
}

/// What makes a configuration invalid apart from the canvas size: a view format that differs
/// from the format in more than sRGB-ness, or a storage usage the format has only with a feature
/// the device lacks (`bgra8unorm-storage`).
fn configuration_error(s: &WebGpuHostState, ctx: &CanvasContextState) -> Option<GpuError> {
    if let Some(f) = ctx.view_formats.iter().find(|&&f| !format_caps::view_compatible(ctx.format, f)) {
        return Some(GpuError::Validation(format!("View format {f:?} is not compatible with canvas format {:?}", ctx.format)));
    }
    let feat = format_caps::FormatFeatures::of(ctx.device_id.and_then(|d| s.devices.get(&d)).map_or(&[], |d| &d.features[..]));
    if ctx.usage.contains(GpuTextureUsage::STORAGE_BINDING) && !format_caps::storage(ctx.format, feat) {
        return Some(GpuError::Validation(format!("Canvas format {:?} cannot have STORAGE_BINDING usage on this device", ctx.format)));
    }
    None
}

/// A canvas's texture is a 2D texture of the canvas size, so both sides are non-zero and within
/// the device's `maxTextureDimension2D`.
fn canvas_size_ok(width: u32, height: u32, lim: &ResolvedLimits) -> Result<(), String> {
    if width == 0 || height == 0 {
        return Err(format!("A {width}x{height} canvas has no texture"));
    }
    check_texture_size(GpuTextureDimension::D2, [width, height, 1], lim)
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
