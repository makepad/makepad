#![forbid(unsafe_code)]

//! `GPUTexture`, `GPUTextureView`, `GPUSampler`, `GPUShaderModule`, and `GPUQuerySet` (occlusion only).

use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue, ObjId, ObjectKind};
use makepad_web_types::{
    GpuCompilationMessage, GpuCompilationMessageKind, GpuError, GpuSamplerDesc, GpuShaderId,
    GpuSurfaceId, GpuTextureAspect, GpuTextureDesc, GpuTextureDimension, GpuTextureFormat,
    GpuTextureId, GpuTextureUsage, GpuTextureViewDimension, WgslModuleReflection,
};

use crate::adapter_device::{record_device_error, record_gpu_error};
use crate::constants::TEXTURE_USAGE_ALL_KNOWN;
use crate::helpers::{
    accessor, arg, define_readonly_field, method, opt_f32, opt_label, opt_str, opt_u32,
    opt_u32_opt, prop, resolved_promise, with_state,
};
use crate::parse::{
    parse_address_mode, parse_compare_function, parse_extent_3d, parse_filter_mode,
    parse_texture_aspect, parse_texture_dimension, parse_texture_format,
    parse_texture_view_dimension, texture_dimension_name, texture_format_name,
};
use crate::wgsl_reflect::fallback_reflect_wgsl;
use crate::{GpuErrorKind, HostClass, WebGpuHostState};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TextureBacking {
    DeviceTexture(GpuTextureId),
    CanvasSurface(GpuSurfaceId),
}

pub(crate) struct TextureState {
    pub device_id: u64,
    pub device_obj: ObjId,
    pub backing: TextureBacking,
    pub width: u32,
    pub height: u32,
    pub depth_or_array_layers: u32,
    pub mip_level_count: u32,
    pub sample_count: u32,
    pub dimension: GpuTextureDimension,
    pub format: GpuTextureFormat,
    pub usage: GpuTextureUsage,
    pub label: String,
    pub destroyed: bool,
}

pub(crate) struct TextureViewState {
    pub device_id: u64,
    pub backing: TextureBacking,
    pub format: GpuTextureFormat,
    pub dimension: GpuTextureViewDimension,
    pub base_mip_level: u32,
    pub mip_level_count: u32,
    pub base_array_layer: u32,
    pub array_layer_count: u32,
    pub sample_count: u32,
    pub texture_usage: GpuTextureUsage,
    pub label: String,
}

pub(crate) struct SamplerState {
    pub device_id: u64,
    pub desc: GpuSamplerDesc,
    pub label: String,
}

pub(crate) struct ShaderModuleState {
    pub device_id: u64,
    pub backend_id: Option<GpuShaderId>,
    pub reflection: WgslModuleReflection,
    pub label: String,
}

pub(crate) struct QuerySetState {
    pub count: u32,
    pub label: String,
    pub destroyed: bool,
    pub valid: bool,
}

pub(crate) fn install(vm: &mut Vm, state: &mut WebGpuHostState) {
    let tp = state.proto(HostClass::GpuTexture);
    accessor(vm, tp, "width", Some(|cx, t, _| texture_num(cx, t, 0)), None);
    accessor(vm, tp, "height", Some(|cx, t, _| texture_num(cx, t, 1)), None);
    accessor(vm, tp, "depthOrArrayLayers", Some(|cx, t, _| texture_num(cx, t, 2)), None);
    accessor(vm, tp, "mipLevelCount", Some(|cx, t, _| texture_num(cx, t, 3)), None);
    accessor(vm, tp, "sampleCount", Some(|cx, t, _| texture_num(cx, t, 4)), None);
    accessor(vm, tp, "usage", Some(|cx, t, _| texture_num(cx, t, 5)), None);
    accessor(vm, tp, "dimension", Some(texture_get_dimension), None);
    accessor(vm, tp, "format", Some(texture_get_format), None);
    accessor(vm, tp, "label", Some(texture_get_label), Some(texture_set_label));
    method(vm, tp, "createView", 0, texture_create_view);
    method(vm, tp, "destroy", 0, texture_destroy);

    let tvp = state.proto(HostClass::GpuTextureView);
    accessor(vm, tvp, "label", Some(tex_view_get_label), Some(tex_view_set_label));

    let sp = state.proto(HostClass::GpuSampler);
    accessor(vm, sp, "label", Some(sampler_get_label), Some(sampler_set_label));

    let smp = state.proto(HostClass::GpuShaderModule);
    accessor(vm, smp, "label", Some(shader_get_label), Some(shader_set_label));
    method(vm, smp, "getCompilationInfo", 0, shader_get_compilation_info);

    let qp = state.proto(HostClass::GpuQuerySet);
    accessor(vm, qp, "type", Some(queryset_get_type), None);
    accessor(vm, qp, "count", Some(queryset_get_count), None);
    accessor(vm, qp, "label", Some(queryset_get_label), Some(queryset_set_label));
    method(vm, qp, "destroy", 0, queryset_destroy);
}

// --- GPUTexture & GPUTextureView ---

pub(crate) fn device_create_texture(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let dev_id = with_state(cx, |vm, s| s.receiver_id(vm, this, HostClass::GpuDevice))?;
    let desc = arg(args, 0);
    if desc.is_nullish() {
        return Err(cx.vm.type_error("createTexture requires a GPUTextureDescriptor"));
    }
    let size_v = prop(cx, desc, "size")?;
    let [width, height, depth_or_array_layers] = parse_extent_3d(cx, size_v)?;
    let mip_level_count = opt_u32(cx, desc, "mipLevelCount", 1)?;
    let sample_count = opt_u32(cx, desc, "sampleCount", 1)?;
    let dim_str = opt_str(cx, desc, "dimension")?.unwrap_or_else(|| "2d".to_string());
    let dimension = parse_texture_dimension(&dim_str)
        .ok_or_else(|| cx.vm.type_error(&format!("Invalid texture dimension: {dim_str}")))?;
    let fmt_str = opt_str(cx, desc, "format")?
        .ok_or_else(|| cx.vm.type_error("GPUTextureDescriptor.format is required"))?;
    let format = parse_texture_format(&fmt_str)
        .ok_or_else(|| cx.vm.type_error(&format!("Invalid texture format: {fmt_str}")))?;
    let usage_v = prop(cx, desc, "usage")?;
    if usage_v.is_undefined() {
        return Err(cx.vm.type_error("GPUTextureDescriptor.usage is required"));
    }
    let usage_bits = cx.to_uint32(usage_v)?;
    let label = opt_label(cx, desc)?;

    let mut validation_err = None;
    if width == 0 || height == 0 || depth_or_array_layers == 0 || mip_level_count == 0 {
        validation_err = Some("Texture dimensions and mipLevelCount must be > 0".into());
    } else if usage_bits == 0 || (usage_bits & !TEXTURE_USAGE_ALL_KNOWN) != 0 {
        validation_err = Some(format!("Invalid GPUTextureUsage flags: {usage_bits:#x}"));
    } else if sample_count != 1 && sample_count != 4 {
        validation_err = Some(format!("Unsupported sampleCount: {sample_count}"));
    }

    let usage = GpuTextureUsage(usage_bits);
    let dev_obj = this.as_obj().unwrap();
    let (tex_val, gpu_err) = with_state(cx, |vm, s| {
        let mut backend_id = GpuTextureId(0);
        let mut gpu_err = None;
        if validation_err.is_none() {
            if let Some(dev) = s.devices.get_mut(&dev_id) {
                match dev.backend.create_texture(GpuTextureDesc {
                    width,
                    height,
                    depth_or_array_layers,
                    mip_level_count,
                    sample_count,
                    dimension,
                    format,
                    usage,
                    is_cubemap: dimension == GpuTextureDimension::D2 && depth_or_array_layers == 6,
                    label: if label.is_empty() { None } else { Some(label.clone()) },
                }) {
                    Ok(tid) => backend_id = tid,
                    Err(e) => gpu_err = Some(e),
                }
            }
        }
        let id = s.fresh_id();
        let obj = s.alloc_host(vm, HostClass::GpuTexture, id, vec![this]);
        s.textures.insert(
            id,
            TextureState {
                device_id: dev_id,
                device_obj: dev_obj,
                backing: TextureBacking::DeviceTexture(backend_id),
                width,
                height,
                depth_or_array_layers,
                mip_level_count,
                sample_count,
                dimension,
                format,
                usage,
                label,
                destroyed: backend_id.0 == 0 && (validation_err.is_some() || gpu_err.is_some()),
            },
        );
        Ok((JsValue::from_obj(obj), gpu_err))
    })?;

    if let Some(msg) = validation_err {
        record_device_error(cx, dev_id, GpuErrorKind::Validation, &msg)?;
    } else if let Some(e) = gpu_err {
        record_gpu_error(cx, dev_id, e)?;
    }
    Ok(tex_val)
}

fn texture_num(cx: &mut JsContext<'_>, this: JsValue, slot: u8) -> JsResult<JsValue> {
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuTexture)?;
        let Some(t) = s.textures.get(&id) else { return Ok(JsValue::from_i32(0)); };
        let n = match slot {
            0 => t.width,
            1 => t.height,
            2 => t.depth_or_array_layers,
            3 => t.mip_level_count,
            4 => t.sample_count,
            _ => t.usage.0,
        };
        Ok(JsValue::number(n as f64))
    })
}

fn texture_get_dimension(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuTexture)?;
        let d = s.textures.get(&id).map_or(GpuTextureDimension::D2, |t| t.dimension);
        Ok(vm.new_string(texture_dimension_name(d)))
    })
}

fn texture_get_format(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuTexture)?;
        let f = s.textures.get(&id).map_or(GpuTextureFormat::Rgba8Unorm, |t| t.format);
        Ok(vm.new_string(texture_format_name(f)))
    })
}

fn texture_get_label(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuTexture)?;
        let l = s.textures.get(&id).map_or("", |t| t.label.as_str()).to_string();
        Ok(vm.new_string(&l))
    })
}

fn texture_set_label(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let text = cx.to_string(arg(args, 0))?.to_string();
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuTexture)?;
        if let Some(t) = s.textures.get_mut(&id) { t.label = text; }
        Ok(JsValue::UNDEFINED)
    })
}

fn texture_create_view(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let tex_id = with_state(cx, |vm, s| s.receiver_id(vm, this, HostClass::GpuTexture))?;
    let desc = arg(args, 0);
    let fmt_opt = opt_str(cx, desc, "format")?;
    let dim_opt = opt_str(cx, desc, "dimension")?;
    let aspect_opt = opt_str(cx, desc, "aspect")?;
    let base_mip = opt_u32(cx, desc, "baseMipLevel", 0)?;
    let mip_count_opt = opt_u32_opt(cx, desc, "mipLevelCount")?;
    let base_layer = opt_u32(cx, desc, "baseArrayLayer", 0)?;
    let layer_count_opt = opt_u32_opt(cx, desc, "arrayLayerCount")?;
    let label = opt_label(cx, desc)?;

    let format_override = match fmt_opt {
        Some(s) => Some(parse_texture_format(&s).ok_or_else(|| cx.vm.type_error(&format!("Invalid view format: {s}")))?),
        None => None,
    };
    let dim_override = match dim_opt {
        Some(s) => Some(parse_texture_view_dimension(&s).ok_or_else(|| cx.vm.type_error(&format!("Invalid view dimension: {s}")))?),
        None => None,
    };
    let _aspect = match aspect_opt {
        Some(s) => parse_texture_aspect(&s).ok_or_else(|| cx.vm.type_error(&format!("Invalid texture aspect: {s}")))?,
        None => GpuTextureAspect::All,
    };

    with_state(cx, |vm, s| {
        let t = s.textures.get(&tex_id).ok_or_else(|| vm.type_error("Invalid GPUTexture"))?;
        let format = format_override.unwrap_or(t.format);
        let dimension = dim_override.unwrap_or(match t.dimension {
            GpuTextureDimension::D1 => GpuTextureViewDimension::D1,
            GpuTextureDimension::D2 => {
                if t.depth_or_array_layers > 1 { GpuTextureViewDimension::D2Array } else { GpuTextureViewDimension::D2 }
            }
            GpuTextureDimension::D3 => GpuTextureViewDimension::D3,
        });
        let mip_level_count = mip_count_opt.unwrap_or_else(|| t.mip_level_count.saturating_sub(base_mip).max(1));
        let array_layer_count = layer_count_opt.unwrap_or_else(|| match dimension {
            GpuTextureViewDimension::Cube => 6,
            GpuTextureViewDimension::D2 | GpuTextureViewDimension::D1 | GpuTextureViewDimension::D3 => 1,
            _ => t.depth_or_array_layers.saturating_sub(base_layer).max(1),
        });
        let (dev_id, dev_obj, backing, sample_count, texture_usage) =
            (t.device_id, t.device_obj, t.backing, t.sample_count, t.usage);

        let vid = s.fresh_id();
        let obj = s.alloc_host(vm, HostClass::GpuTextureView, vid, vec![this, JsValue::from_obj(dev_obj)]);
        s.texture_views.insert(
            vid,
            TextureViewState {
                device_id: dev_id,
                backing,
                format,
                dimension,
                base_mip_level: base_mip,
                mip_level_count,
                base_array_layer: base_layer,
                array_layer_count,
                sample_count,
                texture_usage,
                label,
            },
        );
        Ok(JsValue::from_obj(obj))
    })
}

fn texture_destroy(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuTexture)?;
        if let Some(t) = s.textures.get_mut(&id) {
            if !t.destroyed {
                t.destroyed = true;
                if let TextureBacking::DeviceTexture(tid) = t.backing {
                    if tid.0 != 0 {
                        if let Some(dev) = s.devices.get_mut(&t.device_id) {
                            dev.backend.destroy_texture(tid);
                        }
                    }
                }
            }
        }
        Ok(JsValue::UNDEFINED)
    })
}

fn tex_view_get_label(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuTextureView)?;
        let l = s.texture_views.get(&id).map_or("", |v| v.label.as_str()).to_string();
        Ok(vm.new_string(&l))
    })
}

fn tex_view_set_label(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let text = cx.to_string(arg(args, 0))?.to_string();
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuTextureView)?;
        if let Some(v) = s.texture_views.get_mut(&id) { v.label = text; }
        Ok(JsValue::UNDEFINED)
    })
}

// --- GPUSampler ---

pub(crate) fn device_create_sampler(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let dev_id = with_state(cx, |vm, s| s.receiver_id(vm, this, HostClass::GpuDevice))?;
    let desc = arg(args, 0);
    let mut sdesc = GpuSamplerDesc::default();
    if !desc.is_nullish() {
        if let Some(s) = opt_str(cx, desc, "addressModeU")? {
            sdesc.address_mode_u = parse_address_mode(&s).ok_or_else(|| cx.vm.type_error("Invalid addressModeU"))?;
        }
        if let Some(s) = opt_str(cx, desc, "addressModeV")? {
            sdesc.address_mode_v = parse_address_mode(&s).ok_or_else(|| cx.vm.type_error("Invalid addressModeV"))?;
        }
        if let Some(s) = opt_str(cx, desc, "addressModeW")? {
            sdesc.address_mode_w = parse_address_mode(&s).ok_or_else(|| cx.vm.type_error("Invalid addressModeW"))?;
        }
        if let Some(s) = opt_str(cx, desc, "magFilter")? {
            sdesc.mag_filter = parse_filter_mode(&s).ok_or_else(|| cx.vm.type_error("Invalid magFilter"))?;
        }
        if let Some(s) = opt_str(cx, desc, "minFilter")? {
            sdesc.min_filter = parse_filter_mode(&s).ok_or_else(|| cx.vm.type_error("Invalid minFilter"))?;
        }
        if let Some(s) = opt_str(cx, desc, "mipmapFilter")? {
            sdesc.mipmap_filter = parse_filter_mode(&s).ok_or_else(|| cx.vm.type_error("Invalid mipmapFilter"))?;
        }
        sdesc.lod_min_clamp = opt_f32(cx, desc, "lodMinClamp", 0.0)?;
        sdesc.lod_max_clamp = opt_f32(cx, desc, "lodMaxClamp", 32.0)?;
        if let Some(s) = opt_str(cx, desc, "compare")? {
            sdesc.compare = Some(parse_compare_function(&s).ok_or_else(|| cx.vm.type_error("Invalid compare"))?);
        }
        sdesc.max_anisotropy = opt_u32(cx, desc, "maxAnisotropy", 1)?.clamp(1, 16) as u16;
    }
    let label = opt_label(cx, desc)?;
    with_state(cx, |vm, s| {
        let id = s.fresh_id();
        let obj = s.alloc_host(vm, HostClass::GpuSampler, id, vec![this]);
        s.samplers.insert(id, SamplerState { device_id: dev_id, desc: sdesc, label });
        Ok(JsValue::from_obj(obj))
    })
}

fn sampler_get_label(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuSampler)?;
        let l = s.samplers.get(&id).map_or("", |x| x.label.as_str()).to_string();
        Ok(vm.new_string(&l))
    })
}

fn sampler_set_label(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let text = cx.to_string(arg(args, 0))?.to_string();
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuSampler)?;
        if let Some(x) = s.samplers.get_mut(&id) { x.label = text; }
        Ok(JsValue::UNDEFINED)
    })
}

// --- GPUShaderModule ---

pub(crate) fn device_create_shader_module(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let dev_id = with_state(cx, |vm, s| s.receiver_id(vm, this, HostClass::GpuDevice))?;
    let desc = arg(args, 0);
    if desc.is_nullish() {
        return Err(cx.vm.type_error("createShaderModule requires a GPUShaderModuleDescriptor"));
    }
    let code = opt_str(cx, desc, "code")?
        .ok_or_else(|| cx.vm.type_error("GPUShaderModuleDescriptor.code is required"))?;
    let label = opt_label(cx, desc)?;

    let (sm_val, compile_err) = with_state(cx, |vm, s| {
        let res = match s.devices.get_mut(&dev_id) {
            Some(dev) => dev.backend.compile_wgsl_module(&code),
            None => Err(GpuError::ContextLost("GPUDevice destroyed".into())),
        };
        let (backend_id, mut reflection, valid, compile_err) = match res {
            Ok((sid, refl)) => (Some(sid), refl, true, None),
            Err(e) => {
                let mut refl = WgslModuleReflection::default();
                refl.messages.push(GpuCompilationMessage {
                    message: e.to_string(),
                    kind: GpuCompilationMessageKind::Error,
                    line_num: 1,
                    line_pos: 1,
                    offset: 0,
                    length: 0,
                });
                (None, refl, false, Some(e))
            }
        };
        if valid && reflection.entry_points.is_empty() {
            reflection.entry_points = fallback_reflect_wgsl(&code).entry_points;
        }
        let id = s.fresh_id();
        let obj = s.alloc_host(vm, HostClass::GpuShaderModule, id, vec![this]);
        s.shader_modules.insert(id, ShaderModuleState { device_id: dev_id, backend_id, reflection, label });
        Ok((JsValue::from_obj(obj), compile_err))
    })?;

    if let Some(e) = compile_err {
        record_gpu_error(cx, dev_id, e)?;
    }
    Ok(sm_val)
}

fn shader_get_label(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuShaderModule)?;
        let l = s.shader_modules.get(&id).map_or("", |x| x.label.as_str()).to_string();
        Ok(vm.new_string(&l))
    })
}

fn shader_set_label(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let text = cx.to_string(arg(args, 0))?.to_string();
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuShaderModule)?;
        if let Some(x) = s.shader_modules.get_mut(&id) { x.label = text; }
        Ok(JsValue::UNDEFINED)
    })
}

fn shader_get_compilation_info(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let info_val = with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuShaderModule)?;
        let messages = s.shader_modules.get(&id).map(|m| m.reflection.messages.clone()).unwrap_or_default();
        let msg_proto = s.proto(HostClass::GpuCompilationMessage);
        let mut js_msgs = Vec::with_capacity(messages.len());
        for m in messages {
            let obj = vm.alloc_object(Some(msg_proto), ObjectKind::Ordinary);
            let msg_s = vm.new_string(&m.message);
            let kind_s = vm.new_string(match m.kind {
                GpuCompilationMessageKind::Error => "error",
                GpuCompilationMessageKind::Warning => "warning",
                GpuCompilationMessageKind::Info => "info",
            });
            define_readonly_field(vm, obj, "message", msg_s);
            define_readonly_field(vm, obj, "type", kind_s);
            define_readonly_field(vm, obj, "lineNum", JsValue::number(m.line_num as f64));
            define_readonly_field(vm, obj, "linePos", JsValue::number(m.line_pos as f64));
            define_readonly_field(vm, obj, "offset", JsValue::number(m.offset as f64));
            define_readonly_field(vm, obj, "length", JsValue::number(m.length as f64));
            js_msgs.push(JsValue::from_obj(obj));
        }
        let arr = vm.new_array(js_msgs);
        let info = vm.alloc_object(Some(s.proto(HostClass::GpuCompilationInfo)), ObjectKind::Ordinary);
        define_readonly_field(vm, info, "messages", JsValue::from_obj(arr));
        Ok(JsValue::from_obj(info))
    })?;
    resolved_promise(cx, info_val)
}

// --- GPUQuerySet (occlusion only) ---

pub(crate) fn device_create_query_set(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let dev_id = with_state(cx, |vm, s| s.receiver_id(vm, this, HostClass::GpuDevice))?;
    let desc = arg(args, 0);
    if desc.is_nullish() {
        return Err(cx.vm.type_error("createQuerySet requires a GPUQuerySetDescriptor"));
    }
    let ty = opt_str(cx, desc, "type")?.ok_or_else(|| cx.vm.type_error("GPUQuerySetDescriptor.type is required"))?;
    let count = opt_u32(cx, desc, "count", 0)?;
    let label = opt_label(cx, desc)?;

    let err = if ty == "timestamp" {
        Some("timestamp-query feature is disabled for privacy/security".to_string())
    } else if ty != "occlusion" {
        return Err(cx.vm.type_error(&format!("Invalid GPUQueryType: {ty}")));
    } else if count > 4096 {
        Some(format!("GPUQuerySet count {count} exceeds maximum 4096"))
    } else {
        None
    };

    let qs_val = with_state(cx, |vm, s| {
        let id = s.fresh_id();
        let obj = s.alloc_host(vm, HostClass::GpuQuerySet, id, vec![this]);
        s.query_sets.insert(id, QuerySetState { count, label, destroyed: false, valid: err.is_none() });
        Ok(JsValue::from_obj(obj))
    })?;

    if let Some(msg) = err {
        record_device_error(cx, dev_id, GpuErrorKind::Validation, &msg)?;
    }
    Ok(qs_val)
}

fn queryset_get_type(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_state(cx, |vm, s| { s.receiver_id(vm, this, HostClass::GpuQuerySet)?; Ok(vm.new_string("occlusion")) })
}

fn queryset_get_count(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuQuerySet)?;
        Ok(JsValue::number(s.query_sets.get(&id).map_or(0, |q| q.count) as f64))
    })
}

fn queryset_get_label(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuQuerySet)?;
        let l = s.query_sets.get(&id).map_or("", |q| q.label.as_str()).to_string();
        Ok(vm.new_string(&l))
    })
}

fn queryset_set_label(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let text = cx.to_string(arg(args, 0))?.to_string();
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuQuerySet)?;
        if let Some(q) = s.query_sets.get_mut(&id) { q.label = text; }
        Ok(JsValue::UNDEFINED)
    })
}

fn queryset_destroy(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuQuerySet)?;
        if let Some(q) = s.query_sets.get_mut(&id) { q.destroyed = true; }
        Ok(JsValue::UNDEFINED)
    })
}
