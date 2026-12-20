#![forbid(unsafe_code)]

//! `GPUTexture`, `GPUTextureView`, `GPUSampler`, `GPUShaderModule`, and `GPUQuerySet` (occlusion only).

use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue, ObjId};
use makepad_web_types::{
    GpuBufferDesc, GpuBufferId, GpuBufferUsage, GpuCompilationMessage, GpuCompilationMessageKind,
    GpuCompareFunction, GpuError, GpuFilterMode, GpuSamplerDesc, GpuShaderId,
    GpuSurfaceId, GpuTextureAspect, GpuTextureDesc, GpuTextureDimension, GpuTextureFormat,
    GpuTextureId, GpuTextureUsage, GpuTextureViewDimension, WgslModuleReflection,
};

use crate::constants::{TEXTURE_USAGE_ALL_KNOWN, TEXTURE_USAGE_RENDER_ATTACHMENT, TEXTURE_USAGE_TRANSIENT_ATTACHMENT};
use crate::helpers::{
    accessor, getters, label_accessor, arg, collect_sequence, define_readonly_field, method, opt_f32, opt_f64, opt_label, opt_str, opt_u32,
    opt_u32_opt, prop, req_u32, resolved_promise, with_state,
};
use crate::layout_compat::{refine_reflection, ModuleAccess};
use crate::format_caps::{self, check_texture_format, FormatFeatures};
use crate::limit_checks::check_texture_size;
use crate::limits::ResolvedLimits;
use crate::parse::{parse_extent_3d, texture_dimension_name, texture_format_name, DescriptorEnum};
use crate::wgsl_reflect::fallback_reflect_wgsl;
use crate::{creation_result, HostClass, WebGpuHostState};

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
    /// The other formats its views may have (`viewFormats`).
    pub view_formats: Vec<GpuTextureFormat>,
    pub usage: GpuTextureUsage,
    pub label: String,
    pub destroyed: bool,
    /// Whether creation succeeded (an invalid texture stays an object that every use rejects).
    pub valid: bool,
}

#[derive(Clone)]
pub(crate) struct TextureViewState {
    pub extent: (u32, u32),
    pub depth: u32,
    pub device_id: u64,
    pub backing: TextureBacking,
    pub format: GpuTextureFormat,
    pub aspect: GpuTextureAspect,
    /// Whether creation succeeded.
    pub valid: bool,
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
    /// Created from a valid descriptor (an invalid sampler binds nowhere).
    pub valid: bool,
    pub label: String,
}

pub(crate) struct ShaderModuleState {
    pub device_id: u64,
    pub backend_id: Option<GpuShaderId>,
    pub reflection: WgslModuleReflection,
    pub texture_access: ModuleAccess,
    pub label: String,
}

pub(crate) struct QuerySetState {
    pub device_id: u64,
    pub count: u32,
    pub label: String,
    pub destroyed: bool,
    pub valid: bool,
    /// The device buffer the queries count into, a u64 each. `destroy()` frees it: a command
    /// buffer still naming it fails at submit, as a destroyed query set does.
    pub buffer: Option<GpuBufferId>,
}

pub(crate) fn install(vm: &mut Vm, state: &mut WebGpuHostState) {
    let tp = state.proto(HostClass::GpuTexture);
    getters!(vm, tp, GpuTexture, optional textures, |vm, t| {
        "width" => JsValue::number(t.map_or(0, |t| t.width) as f64),
        "height" => JsValue::number(t.map_or(0, |t| t.height) as f64),
        "depthOrArrayLayers" => JsValue::number(t.map_or(0, |t| t.depth_or_array_layers) as f64),
        "mipLevelCount" => JsValue::number(t.map_or(0, |t| t.mip_level_count) as f64),
        "sampleCount" => JsValue::number(t.map_or(0, |t| t.sample_count) as f64),
        "usage" => JsValue::number(t.map_or(0, |t| t.usage.0) as f64),
        "dimension" => vm.new_string(texture_dimension_name(t.map_or(GpuTextureDimension::D2, |t| t.dimension))),
        "format" => vm.new_string(texture_format_name(t.map_or(GpuTextureFormat::Rgba8Unorm, |t| t.format))),
    });
    label_accessor!(vm, state, GpuTexture, textures.label);
    method(vm, tp, "createView", 0, texture_create_view);
    method(vm, tp, "destroy", 0, texture_destroy);

    label_accessor!(vm, state, GpuTextureView, texture_views.label);

    label_accessor!(vm, state, GpuSampler, samplers.label);

    let smp = state.proto(HostClass::GpuShaderModule);
    label_accessor!(vm, state, GpuShaderModule, shader_modules.label);
    method(vm, smp, "getCompilationInfo", 0, shader_get_compilation_info);

    let qp = state.proto(HostClass::GpuQuerySet);
    accessor(vm, qp, "type", Some(|cx, this, _| {
        HostClass::GpuQuerySet.receiver(cx, this)?;
        Ok(cx.vm.new_string("occlusion"))
    }), None);
    getters!(vm, qp, GpuQuerySet, optional query_sets, |vm, q| {
        "count" => JsValue::number(q.map_or(0, |q| q.count) as f64),
    });
    label_accessor!(vm, state, GpuQuerySet, query_sets.label);
    method(vm, qp, "destroy", 0, queryset_destroy);
}

// --- GPUTexture & GPUTextureView ---

/// A format whose optional feature the device did not enable is a TypeError (WebGPU).
pub(crate) fn check_format_feature(cx: &mut JsContext<'_>, dev_id: u64, f: GpuTextureFormat) -> JsResult<()> {
    let Some(feature) = format_caps::required_feature(f) else { return Ok(()) };
    let on = with_state(cx, |_, s| Ok(s.devices.get(&dev_id).is_some_and(|d| d.features.contains(&feature))))?;
    if on { Ok(()) } else { Err(cx.vm.type_error(&format!("Texture format {f:?} needs the {feature} feature"))) }
}

pub(crate) fn read_view_formats(
    cx: &mut JsContext<'_>,
    dev_id: u64,
    desc: JsValue,
) -> JsResult<Vec<GpuTextureFormat>> {
    let list = prop(cx, desc, "viewFormats")?;
    let mut formats = Vec::new();
    for value in collect_sequence(cx, list)? {
        let name = cx.to_string(value)?;
        let format = GpuTextureFormat::checked(cx, &name, "view format")?;
        check_format_feature(cx, dev_id, format)?;
        formats.push(format);
    }
    Ok(formats)
}

pub(crate) fn device_create_texture(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (dev_id, desc) = HostClass::GpuDevice
        .required_descriptor(cx, this, args, "createTexture requires a GPUTextureDescriptor")?;
    let size_v = prop(cx, desc, "size")?;
    let [width, height, depth_or_array_layers] = parse_extent_3d(cx, size_v)?;
    let mip_level_count = opt_u32(cx, desc, "mipLevelCount", 1)?;
    let sample_count = opt_u32(cx, desc, "sampleCount", 1)?;
    let dimension = GpuTextureDimension::named_member(cx, desc, "dimension", "texture dimension")?
        .unwrap_or(GpuTextureDimension::D2);
    let format = GpuTextureFormat::named_member(cx, desc, "format", "texture format")?
        .ok_or_else(|| cx.vm.type_error("GPUTextureDescriptor.format is required"))?;
    check_format_feature(cx, dev_id, format)?;
    let view_formats = read_view_formats(cx, dev_id, desc)?;
    let usage_bits = req_u32(cx, desc, "usage")?;
    let label = opt_label(cx, desc)?;

    let validation_err: Option<String> = if width == 0 || height == 0 || depth_or_array_layers == 0 || mip_level_count == 0 {
        Some("Texture dimensions and mipLevelCount must be > 0".into())
    } else if usage_bits == 0
        || ((usage_bits & !TEXTURE_USAGE_ALL_KNOWN) != 0
            && usage_bits != (TEXTURE_USAGE_TRANSIENT_ATTACHMENT | TEXTURE_USAGE_RENDER_ATTACHMENT))
    {
        Some(format!("Invalid GPUTextureUsage flags: {usage_bits:#x}"))
    } else if sample_count != 1 && sample_count != 4 {
        Some(format!("Unsupported sampleCount: {sample_count}"))
    } else if sample_count > 1 && (dimension != GpuTextureDimension::D2 || depth_or_array_layers != 1) {
        Some("A multisampled texture is 2D with one array layer".into())
    } else if dimension != GpuTextureDimension::D2 && format.is_depth_stencil() {
        Some("Depth and stencil textures must be 2D".into())
    } else if dimension == GpuTextureDimension::D1 && usage_bits & TEXTURE_USAGE_RENDER_ATTACHMENT != 0 {
        Some("A 1D texture cannot be a render attachment".into())
    } else if usage_bits & TEXTURE_USAGE_TRANSIENT_ATTACHMENT != 0
        && (dimension != GpuTextureDimension::D2 || depth_or_array_layers != 1 || mip_level_count != 1) {
        Some("A transient attachment is 2D with one array layer and one mip level".into())
    } else if usage_bits & TEXTURE_USAGE_TRANSIENT_ATTACHMENT != 0 && !view_formats.is_empty() {
        Some("A transient attachment cannot specify view formats".into())
    } else if let Some(f) = view_formats.iter().find(|&&f| !format_caps::view_compatible(format, f)) {
        Some(format!("View format {f:?} is not compatible with texture format {format:?}"))
    } else {
        let (lim, feat) = with_state(cx, |_, s| {
            Ok(s.devices.get(&dev_id).map_or((ResolvedLimits::SPEC_DEFAULT, FormatFeatures::default()), |d| {
                (d.limits, FormatFeatures::of(&d.features))
            }))
        })?;
        check_texture_size(dimension, [width, height, depth_or_array_layers], &lim)
            .and_then(|()| check_texture_format(format, GpuTextureUsage(usage_bits), sample_count, mip_level_count, feat))
            .err()
    };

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
                    is_array: false,
                    label: if label.is_empty() { None } else { Some(label.clone()) },
                }) {
                    Ok(tid) => backend_id = tid,
                    Err(e) => gpu_err = Some(e),
                }
            }
        }
        let (id, obj) = s.fresh_host(vm, HostClass::GpuTexture, vec![this]);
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
                view_formats,
                usage,
                label,
                destroyed: backend_id.0 == 0 && (validation_err.is_some() || gpu_err.is_some()),
                valid: validation_err.is_none() && gpu_err.is_none(),
            },
        );
        Ok((JsValue::from_obj(obj), gpu_err))
    })?;

    creation_result(cx, dev_id, tex_val, validation_err.map(GpuError::Validation).or(gpu_err))
}

fn texture_create_view(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let tex_id = HostClass::GpuTexture.receiver(cx, this)?;
    let desc = arg(args, 0);
    let fmt_opt = opt_str(cx, desc, "format")?;
    let dim_opt = opt_str(cx, desc, "dimension")?;
    let aspect_opt = opt_str(cx, desc, "aspect")?;
    let base_mip = opt_u32(cx, desc, "baseMipLevel", 0)?;
    let mip_count_opt = opt_u32_opt(cx, desc, "mipLevelCount")?;
    let base_layer = opt_u32(cx, desc, "baseArrayLayer", 0)?;
    let layer_count_opt = opt_u32_opt(cx, desc, "arrayLayerCount")?;
    let usage = opt_u32(cx, desc, "usage", 0)?;
    let label = opt_label(cx, desc)?;
    // `swizzle` is four of "rgba01"; anything but the identity needs `texture-component-swizzle`,
    // which no device enables.
    let swizzle = opt_str(cx, desc, "swizzle")?;
    if let Some(sw) = swizzle.as_deref().filter(|sw| sw.len() != 4 || !sw.bytes().all(|b| b"rgba01".contains(&b))) {
        return Err(cx.vm.type_error(&format!("Invalid GPUTextureComponentSwizzle: {sw}")));
    }
    let swizzle_err = swizzle.is_some_and(|sw| sw != "rgba").then(|| "A non-identity swizzle needs the texture-component-swizzle feature".to_string());

    let format_override = fmt_opt.map(|s| GpuTextureFormat::checked(cx, &s, "view format")).transpose()?;
    if let Some(f) = format_override {
        let tex_dev = with_state(cx, |_, s| Ok(s.textures.get(&tex_id).map_or(0, |t| t.device_id)))?;
        check_format_feature(cx, tex_dev, f)?;
    }
    let dim_override = dim_opt.map(|s| GpuTextureViewDimension::checked(cx, &s, "view dimension")).transpose()?;
    let aspect = aspect_opt.map(|s| GpuTextureAspect::checked(cx, &s, "texture aspect"))
        .transpose()?.unwrap_or(GpuTextureAspect::All);

    let desc = ViewDesc {
        format: format_override,
        dimension: dim_override,
        aspect,
        base_mip,
        mip_count: mip_count_opt,
        base_layer,
        layer_count: layer_count_opt,
        usage,
    };
    let (view, dev_id, err) = with_state(cx, |vm, s| {
        let t = s.textures.get(&tex_id).ok_or_else(|| vm.type_error("Invalid GPUTexture"))?;
        let (state, err) = texture_view(t, &desc, label);
        let err = swizzle_err.or(err).or_else(|| {
            if state.format == t.format {
                return None;
            }
            let feat = s.devices.get(&t.device_id).map(|d| FormatFeatures::of(&d.features)).unwrap_or_default();
            format_caps::check_format_usage(state.format, state.texture_usage, feat).err()
        });
        let (dev_id, dev_obj) = (t.device_id, t.device_obj);
        let (vid, obj) = s.fresh_host(vm, HostClass::GpuTextureView, vec![this, JsValue::from_obj(dev_obj)]);
        s.texture_views.insert(vid, TextureViewState { valid: err.is_none(), ..state });
        Ok((JsValue::from_obj(obj), dev_id, err))
    })?;
    creation_result(cx, dev_id, view, err.map(GpuError::Validation))
}

/// A `GPUTextureViewDescriptor`; `None` members take the texture's defaults.
#[derive(Default)]
pub(crate) struct ViewDesc {
    pub format: Option<GpuTextureFormat>,
    pub dimension: Option<GpuTextureViewDimension>,
    pub aspect: GpuTextureAspect,
    pub base_mip: u32,
    pub mip_count: Option<u32>,
    pub base_layer: u32,
    pub layer_count: Option<u32>,
    /// The view's usage: a subset of the texture's, or 0 for all of it.
    pub usage: u32,
}

/// A binding or attachment's view: a `GPUTextureView`, or a `GPUTexture` standing for its default view.
pub(crate) fn resource_view(vm: &Vm, s: &WebGpuHostState, resource: JsValue) -> Option<TextureViewState> {
    if let Some(vid) = s.try_id(vm, resource, HostClass::GpuTextureView) {
        return s.texture_views.get(&vid).map(|v| TextureViewState { label: String::new(), ..*v });
    }
    let tid = s.try_id(vm, resource, HostClass::GpuTexture)?;
    s.textures.get(&tid).map(|t| texture_view(t, &ViewDesc::default(), String::new()).0)
}

/// The view `desc` makes of `t`, with its `createView` validation error.
pub(crate) fn texture_view(t: &TextureState, desc: &ViewDesc, label: String) -> (TextureViewState, Option<String>) {
    let aspect = desc.aspect;
    let format = desc.format.unwrap_or_else(|| format_caps::aspect_format(t.format, aspect));
    let dimension = desc.dimension.unwrap_or(match t.dimension {
        GpuTextureDimension::D1 => GpuTextureViewDimension::D1,
        GpuTextureDimension::D2 => {
            if t.depth_or_array_layers > 1 { GpuTextureViewDimension::D2Array } else { GpuTextureViewDimension::D2 }
        }
        GpuTextureDimension::D3 => GpuTextureViewDimension::D3,
    });
    // Missing counts cover the rest of the texture (and may be 0, which is invalid).
    let layers = if t.dimension == GpuTextureDimension::D2 { t.depth_or_array_layers } else { 1 };
    let mip_level_count = desc.mip_count.unwrap_or_else(|| t.mip_level_count.saturating_sub(desc.base_mip));
    let array_layer_count = desc.layer_count.unwrap_or_else(|| match dimension {
        GpuTextureViewDimension::Cube => 6,
        GpuTextureViewDimension::D2 | GpuTextureViewDimension::D1 | GpuTextureViewDimension::D3 => 1,
        _ => layers.saturating_sub(desc.base_layer),
    });
    let usage = if desc.usage == 0 { t.usage } else { GpuTextureUsage(desc.usage) };
    let err = if usage.0 & !t.usage.0 != 0 {
        Some(format!("View usage {:#x} is not a subset of its texture's usage {:#x}", usage.0, t.usage.0))
    } else if t.usage.contains(GpuTextureUsage::TRANSIENT_ATTACHMENT) && usage != t.usage {
        Some("A transient attachment view must retain all texture usages".into())
    } else {
        check_view(t, format, aspect, dimension, [desc.base_mip, mip_level_count], [desc.base_layer, array_layer_count]).err()
    };
    let state = TextureViewState {
        extent: makepad_web_types::gpu_types::mip_extent(t.width, t.height, desc.base_mip),
        depth: makepad_web_types::gpu_types::mip_slices(t.dimension, t.depth_or_array_layers, desc.base_mip),
        device_id: t.device_id,
        backing: t.backing,
        format,
        // A depth-only view of a depth-only texture still covers the entire
        // format. Preserve the selection when viewing one plane of a pair.
        aspect: if format == t.format { GpuTextureAspect::All } else { aspect },
        valid: err.is_none(),
        dimension,
        base_mip_level: desc.base_mip,
        mip_level_count,
        base_array_layer: desc.base_layer,
        array_layer_count,
        sample_count: t.sample_count,
        texture_usage: usage,
        label,
    };
    (state, err)
}

/// WebGPU `createView` validation of a view of `t`: a valid texture; an aspect the format has; the
/// texture's format (or that aspect's) or one of its view formats; a non-empty mip and layer
/// range (`[base, count]`) inside the texture; and a dimension the texture and layer count fit
/// (1d, 2d and 3d one layer, cube 6, cube-array a multiple of 6, a multisampled view 2d).
fn check_view(
    t: &TextureState,
    format: GpuTextureFormat,
    aspect: GpuTextureAspect,
    dimension: GpuTextureViewDimension,
    [base_mip, mips]: [u32; 2],
    [base_layer, layers]: [u32; 2],
) -> Result<(), String> {
    use GpuTextureViewDimension as V;
    if !t.valid {
        return Err("createView on an invalid GPUTexture".into());
    }
    if !format_caps::has_aspect(t.format, aspect) {
        return Err(format!("Texture format {:?} has no {aspect:?} aspect", t.format));
    }
    if format != format_caps::aspect_format(t.format, aspect)
        && !(aspect == GpuTextureAspect::All && t.view_formats.contains(&format)) {
        return Err(format!("View format {format:?} is incompatible with {aspect:?} of {:?}", t.format));
    }
    let texture_layers = if t.dimension == GpuTextureDimension::D2 { t.depth_or_array_layers } else { 1 };
    let inside = |base: u32, count: u32, total: u32| count > 0 && base.checked_add(count).is_some_and(|end| end <= total);
    if !inside(base_mip, mips, t.mip_level_count) {
        return Err(format!("Mip levels {base_mip}+{mips} are not a non-empty range of the texture's {}", t.mip_level_count));
    }
    if !inside(base_layer, layers, texture_layers) {
        return Err(format!("Array layers {base_layer}+{layers} are not a non-empty range of the texture's {texture_layers}"));
    }
    let square = t.width == t.height;
    let fits = match dimension {
        V::D1 => t.dimension == GpuTextureDimension::D1 && layers == 1,
        V::D2 => t.dimension == GpuTextureDimension::D2 && layers == 1,
        V::D2Array => t.dimension == GpuTextureDimension::D2,
        V::Cube => t.dimension == GpuTextureDimension::D2 && layers == 6 && square,
        V::CubeArray => t.dimension == GpuTextureDimension::D2 && layers % 6 == 0 && square,
        V::D3 => t.dimension == GpuTextureDimension::D3 && layers == 1,
    };
    if !fits || t.sample_count > 1 && dimension != V::D2 {
        return Err(format!("A {dimension:?} view with {layers} layers does not fit a {:?} texture of {}x{}", t.dimension, t.width, t.height));
    }
    Ok(())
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

// --- GPUSampler ---

pub(crate) fn device_create_sampler(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let dev_id = HostClass::GpuDevice.receiver(cx, this)?;
    let desc = arg(args, 0);
    let mut sdesc = GpuSamplerDesc::default();
    let mut max_anisotropy = 1u16;
    if !desc.is_nullish() {
        sdesc.address_mode_u.update(cx, desc, "addressModeU")?;
        sdesc.address_mode_v.update(cx, desc, "addressModeV")?;
        sdesc.address_mode_w.update(cx, desc, "addressModeW")?;
        sdesc.mag_filter.update(cx, desc, "magFilter")?;
        sdesc.min_filter.update(cx, desc, "minFilter")?;
        sdesc.mipmap_filter.update(cx, desc, "mipmapFilter")?;
        sdesc.lod_min_clamp = opt_f32(cx, desc, "lodMinClamp", 0.0)?;
        sdesc.lod_max_clamp = opt_f32(cx, desc, "lodMaxClamp", 32.0)?;
        sdesc.compare = GpuCompareFunction::key_only_member(cx, desc, "compare")?;
        // `[Clamp] unsigned short`, not range-enforced like the other integer members; the
        // device clamps the valid (>= 1) count to the 16 it samples.
        let a = opt_f64(cx, desc, "maxAnisotropy", 1.0)?;
        max_anisotropy = if a.is_nan() { 0 } else { a.clamp(0.0, 65535.0).round_ties_even() as u16 };
        sdesc.max_anisotropy = max_anisotropy.clamp(1, 16);
    }
    let label = opt_label(cx, desc)?;
    let linear = [sdesc.mag_filter, sdesc.min_filter, sdesc.mipmap_filter].iter().all(|f| *f == GpuFilterMode::Linear);
    let err = if sdesc.lod_min_clamp < 0.0 || sdesc.lod_max_clamp < sdesc.lod_min_clamp {
        Some(format!("Sampler LOD clamps {}..{} are not 0 <= min <= max", sdesc.lod_min_clamp, sdesc.lod_max_clamp))
    } else if max_anisotropy < 1 {
        Some("A sampler's maxAnisotropy is at least 1".to_string())
    } else if sdesc.max_anisotropy > 1 && !linear {
        Some("A sampler with maxAnisotropy > 1 filters linearly in every filter".to_string())
    } else {
        None
    };
    HostClass::GpuSampler.create_validated(cx, dev_id, vec![this], err, |s, id, valid| {
        s.samplers.insert(id, SamplerState { device_id: dev_id, desc: sdesc, valid, label });
    })
}

// --- GPUShaderModule ---

pub(crate) fn device_create_shader_module(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (dev_id, desc) = HostClass::GpuDevice
        .required_descriptor(cx, this, args, "createShaderModule requires a GPUShaderModuleDescriptor")?;
    let code = opt_str(cx, desc, "code")?
        .ok_or_else(|| cx.vm.type_error("GPUShaderModuleDescriptor.code is required"))?;
    let label = opt_label(cx, desc)?;

    let (sm_val, compile_err) = with_state(cx, |vm, s| {
        let res = s.device_mut(dev_id).and_then(|dev| {
            let shader_f16 = dev.features.contains(&"shader-f16");
            dev.backend.compile_wgsl_module(&code).and_then(|(sid, refl)| {
                if refl.enables_f16 && !shader_f16 {
                    dev.backend.destroy_shader(sid);
                    return Err(GpuError::Validation("'enable f16' needs the shader-f16 feature".into()));
                }
                Ok((sid, refl))
            })
        });
        let (backend_id, mut reflection, valid, compile_err) = match res {
            Ok((sid, refl)) => (Some(sid), refl, true, None),
            Err(e) => {
                let mut refl = WgslModuleReflection::default();
                refl.messages.push(compile_error_message(&code, e.to_string()));
                (None, refl, false, Some(e))
            }
        };
        if valid && reflection.entry_points.is_empty() {
            reflection.entry_points = fallback_reflect_wgsl(&code).entry_points;
        }
        let texture_access = if valid { refine_reflection(&mut reflection, &code) } else { ModuleAccess::new() };
        let (id, obj) = s.fresh_host(vm, HostClass::GpuShaderModule, vec![this]);
        s.shader_modules.insert(id, ShaderModuleState { device_id: dev_id, backend_id, reflection, texture_access, label });
        Ok((JsValue::from_obj(obj), compile_err))
    })?;

    creation_result(cx, dev_id, sm_val, compile_err)
}

/// The `GPUCompilationMessage` of a failed compile. The WGSL front end names a source position as
/// `WGSL line L:C` (1-based line, byte column); WebGPU counts `linePos`, `offset` and `length` in
/// UTF-16 code units. An error without a position reports line and position 0 (unknown).
pub(crate) fn compile_error_message(code: &str, message: String) -> GpuCompilationMessage {
    let mut msg = GpuCompilationMessage {
        message, kind: GpuCompilationMessageKind::Error, line_num: 0, line_pos: 0, offset: 0, length: 0,
    };
    let at = msg.message.find("WGSL line ").map(|i| &msg.message[i + "WGSL line ".len()..]);
    let pos = at.and_then(|rest| {
        let (line, rest) = rest.split_once(':')?;
        let col: String = rest.chars().take_while(char::is_ascii_digit).collect();
        Some((line.parse::<usize>().ok()?, col.parse::<usize>().ok()?))
    });
    let Some((line, col)) = pos.filter(|&(l, c)| l >= 1 && c >= 1) else { return msg };
    let Some(line_start) = (1..line).try_fold(0usize, |at, _| code[at..].find('\n').map(|n| at + n + 1)) else {
        return msg;
    };
    // The column stays on its line: before its `\n` (or `\r\n`), whatever the front end said.
    let line_end = code[line_start..].find('\n').map_or(code.len(), |n| line_start + n);
    let line_end = if code[line_start..line_end].ends_with('\r') { line_end - 1 } else { line_end };
    let mut byte = line_start.saturating_add(col - 1).min(line_end);
    while !code.is_char_boundary(byte) {
        byte -= 1;
    }
    let utf16 = |s: &str| s.encode_utf16().count() as u32;
    msg.line_num = line as u32;
    msg.offset = utf16(&code[..byte]);
    msg.line_pos = msg.offset - utf16(&code[..line_start]) + 1;
    msg.length = code[byte..].chars().next().map_or(0, |c| c.len_utf16() as u32);
    msg
}

fn shader_get_compilation_info(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let info_val = with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuShaderModule)?;
        let messages = s.shader_modules.get(&id).map(|m| m.reflection.messages.clone()).unwrap_or_default();
        let msg_proto = s.proto(HostClass::GpuCompilationMessage);
        let mut js_msgs = Vec::with_capacity(messages.len());
        for m in messages {
            let obj = vm.alloc_ordinary(Some(msg_proto));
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
        // FrozenArray<GPUCompilationMessage>
        let arr = vm.new_array(js_msgs);
        vm.freeze_object(arr);
        let info = vm.alloc_ordinary(Some(s.proto(HostClass::GpuCompilationInfo)));
        define_readonly_field(vm, info, "messages", JsValue::from_obj(arr));
        Ok(JsValue::from_obj(info))
    })?;
    resolved_promise(cx, info_val)
}

// --- GPUQuerySet (occlusion only) ---

pub(crate) fn device_create_query_set(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (dev_id, desc) = HostClass::GpuDevice
        .required_descriptor(cx, this, args, "createQuerySet requires a GPUQuerySetDescriptor")?;
    let ty = opt_str(cx, desc, "type")?.ok_or_else(|| cx.vm.type_error("GPUQuerySetDescriptor.type is required"))?;
    let count = req_u32(cx, desc, "count")?;
    let label = opt_label(cx, desc)?;

    // "timestamp" needs the `timestamp-query` feature, which no device enables (privacy): a
    // query type the device lacks the feature for is a TypeError (WebGPU createQuerySet).
    if ty == "timestamp" {
        return Err(cx.vm.type_error("GPUQueryType \"timestamp\" requires the timestamp-query feature"));
    }
    let err = if ty != "occlusion" {
        return Err(cx.vm.type_error(&format!("Invalid GPUQueryType: {ty}")));
    } else if count > 4096 {
        Some(format!("GPUQuerySet count {count} exceeds maximum 4096"))
    } else {
        None
    };

    let (qs_val, err) = with_state(cx, |vm, s| {
        // the results: zeros until a pass counts into them, copied out by resolveQuerySet
        let usage = GpuBufferUsage::COPY_SRC.union(GpuBufferUsage::COPY_DST).union(GpuBufferUsage::STORAGE);
        let (buffer, err) = match (err, s.devices.get_mut(&dev_id)) {
            (None, Some(dev)) => match dev.backend.create_buffer(GpuBufferDesc { size: u64::from(count.max(1)) * 8, usage, label: None }) {
                Ok(b) => (Some(b), None),
                Err(e) => (None, Some(format!("GPUQuerySet storage: {e:?}"))),
            },
            (err, _) => (None, err),
        };
        let (id, obj) = s.fresh_host(vm, HostClass::GpuQuerySet, vec![this]);
        s.query_sets.insert(id, QuerySetState { device_id: dev_id, count, label, destroyed: false, valid: err.is_none(), buffer });
        Ok((JsValue::from_obj(obj), err))
    })?;

    creation_result(cx, dev_id, qs_val, err.map(GpuError::Validation))
}

fn queryset_destroy(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuQuerySet)?;
        if let Some(q) = s.query_sets.get_mut(&id).filter(|q| !q.destroyed) {
            q.destroyed = true;
            if let (Some(b), Some(dev)) = (q.buffer, s.devices.get_mut(&q.device_id)) { dev.backend.destroy_buffer(b); }
        }
        Ok(JsValue::UNDEFINED)
    })
}
