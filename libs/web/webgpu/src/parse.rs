#![forbid(unsafe_code)]

//! WebGPU descriptor and enum parsers translating JS values into `makepad_web_types` structs.

use makepad_js::error::JsResult;
use makepad_js::{JsContext, JsValue};
use makepad_web_types::{
    GpuAddressMode, GpuBlendComponent, GpuBlendFactor, GpuBlendOperation, GpuBlendState,
    GpuCompareFunction, GpuCullMode, GpuFilterMode, GpuFrontFace, GpuIndexFormat,
    GpuPrimitiveTopology, GpuStencilFaceState, GpuStencilOperation, GpuStoreOp, GpuTextureAspect,
    GpuTextureDimension, GpuTextureFormat, GpuTextureViewDimension, GpuVertexFormat,
    GpuVertexStepMode,
};

use crate::helpers::{collect_sequence, opt_f64, opt_str, opt_u32, prop};

pub(crate) fn parse_texture_format(s: &str) -> Option<GpuTextureFormat> {
    use GpuTextureFormat::*;
    Some(match s {
        "r8unorm" => R8Unorm,
        "r8snorm" => R8Snorm,
        "r8uint" => R8Uint,
        "r8sint" => R8Sint,
        "r16uint" => R16Uint,
        "r16sint" => R16Sint,
        "r16float" => R16Float,
        "rg8unorm" => Rg8Unorm,
        "rg8snorm" => Rg8Snorm,
        "rg8uint" => Rg8Uint,
        "rg8sint" => Rg8Sint,
        "r32uint" => R32Uint,
        "r32sint" => R32Sint,
        "r32float" => R32Float,
        "rg16uint" => Rg16Uint,
        "rg16sint" => Rg16Sint,
        "rg16float" => Rg16Float,
        "rgba8unorm" => Rgba8Unorm,
        "rgba8unorm-srgb" => Rgba8UnormSrgb,
        "rgba8snorm" => Rgba8Snorm,
        "rgba8uint" => Rgba8Uint,
        "rgba8sint" => Rgba8Sint,
        "bgra8unorm" => Bgra8Unorm,
        "bgra8unorm-srgb" => Bgra8UnormSrgb,
        "rgb10a2unorm" => Rgb10a2Unorm,
        "rg11b10ufloat" => Rg11b10Ufloat,
        "rg32uint" => Rg32Uint,
        "rg32sint" => Rg32Sint,
        "rg32float" => Rg32Float,
        "rgba16uint" => Rgba16Uint,
        "rgba16sint" => Rgba16Sint,
        "rgba16float" => Rgba16Float,
        "rgba32uint" => Rgba32Uint,
        "rgba32sint" => Rgba32Sint,
        "rgba32float" => Rgba32Float,
        "depth16unorm" => Depth16Unorm,
        "depth24plus" => Depth24Plus,
        "depth24plus-stencil8" => Depth24PlusStencil8,
        "depth32float" => Depth32Float,
        "depth32float-stencil8" => Depth32FloatStencil8,
        "stencil8" => Stencil8,
        "bc1-rgba-unorm" => Bc1RgbaUnorm,
        "bc1-rgba-unorm-srgb" => Bc1RgbaUnormSrgb,
        "bc3-rgba-unorm" => Bc3RgbaUnorm,
        "bc3-rgba-unorm-srgb" => Bc3RgbaUnormSrgb,
        "bc5-rg-unorm" => Bc5RgUnorm,
        "bc7-rgba-unorm" => Bc7RgbaUnorm,
        "bc7-rgba-unorm-srgb" => Bc7RgbaUnormSrgb,
        "astc-4x4-unorm" => Astc4x4Unorm,
        "astc-4x4-unorm-srgb" => Astc4x4UnormSrgb,
        _ => return None,
    })
}

pub(crate) fn texture_format_name(f: GpuTextureFormat) -> &'static str {
    use GpuTextureFormat::*;
    match f {
        R8Unorm => "r8unorm",
        R8Snorm => "r8snorm",
        R8Uint => "r8uint",
        R8Sint => "r8sint",
        R16Uint => "r16uint",
        R16Sint => "r16sint",
        R16Float => "r16float",
        Rg8Unorm => "rg8unorm",
        Rg8Snorm => "rg8snorm",
        Rg8Uint => "rg8uint",
        Rg8Sint => "rg8sint",
        R32Uint => "r32uint",
        R32Sint => "r32sint",
        R32Float => "r32float",
        Rg16Uint => "rg16uint",
        Rg16Sint => "rg16sint",
        Rg16Float => "rg16float",
        Rgba8Unorm => "rgba8unorm",
        Rgba8UnormSrgb => "rgba8unorm-srgb",
        Rgba8Snorm => "rgba8snorm",
        Rgba8Uint => "rgba8uint",
        Rgba8Sint => "rgba8sint",
        Bgra8Unorm => "bgra8unorm",
        Bgra8UnormSrgb => "bgra8unorm-srgb",
        Rgb10a2Unorm => "rgb10a2unorm",
        Rg11b10Ufloat => "rg11b10ufloat",
        Rg32Uint => "rg32uint",
        Rg32Sint => "rg32sint",
        Rg32Float => "rg32float",
        Rgba16Uint => "rgba16uint",
        Rgba16Sint => "rgba16sint",
        Rgba16Float => "rgba16float",
        Rgba32Uint => "rgba32uint",
        Rgba32Sint => "rgba32sint",
        Rgba32Float => "rgba32float",
        Depth16Unorm => "depth16unorm",
        Depth24Plus => "depth24plus",
        Depth24PlusStencil8 => "depth24plus-stencil8",
        Depth32Float => "depth32float",
        Depth32FloatStencil8 => "depth32float-stencil8",
        Stencil8 => "stencil8",
        Bc1RgbaUnorm => "bc1-rgba-unorm",
        Bc1RgbaUnormSrgb => "bc1-rgba-unorm-srgb",
        Bc3RgbaUnorm => "bc3-rgba-unorm",
        Bc3RgbaUnormSrgb => "bc3-rgba-unorm-srgb",
        Bc5RgUnorm => "bc5-rg-unorm",
        Bc7RgbaUnorm => "bc7-rgba-unorm",
        Bc7RgbaUnormSrgb => "bc7-rgba-unorm-srgb",
        Astc4x4Unorm => "astc-4x4-unorm",
        Astc4x4UnormSrgb => "astc-4x4-unorm-srgb",
    }
}

pub(crate) fn parse_texture_dimension(s: &str) -> Option<GpuTextureDimension> {
    Some(match s {
        "1d" => GpuTextureDimension::D1,
        "2d" => GpuTextureDimension::D2,
        "3d" => GpuTextureDimension::D3,
        _ => return None,
    })
}

pub(crate) fn texture_dimension_name(d: GpuTextureDimension) -> &'static str {
    match d {
        GpuTextureDimension::D1 => "1d",
        GpuTextureDimension::D2 => "2d",
        GpuTextureDimension::D3 => "3d",
    }
}

pub(crate) fn parse_texture_view_dimension(s: &str) -> Option<GpuTextureViewDimension> {
    Some(match s {
        "1d" => GpuTextureViewDimension::D1,
        "2d" => GpuTextureViewDimension::D2,
        "2d-array" => GpuTextureViewDimension::D2Array,
        "cube" => GpuTextureViewDimension::Cube,
        "cube-array" => GpuTextureViewDimension::CubeArray,
        "3d" => GpuTextureViewDimension::D3,
        _ => return None,
    })
}

pub(crate) fn parse_texture_aspect(s: &str) -> Option<GpuTextureAspect> {
    Some(match s {
        "all" => GpuTextureAspect::All,
        "stencil-only" => GpuTextureAspect::StencilOnly,
        "depth-only" => GpuTextureAspect::DepthOnly,
        _ => return None,
    })
}

pub(crate) fn parse_address_mode(s: &str) -> Option<GpuAddressMode> {
    Some(match s {
        "clamp-to-edge" => GpuAddressMode::ClampToEdge,
        "repeat" => GpuAddressMode::Repeat,
        "mirror-repeat" => GpuAddressMode::MirrorRepeat,
        _ => return None,
    })
}

pub(crate) fn parse_filter_mode(s: &str) -> Option<GpuFilterMode> {
    Some(match s {
        "nearest" => GpuFilterMode::Nearest,
        "linear" => GpuFilterMode::Linear,
        _ => return None,
    })
}

pub(crate) fn parse_compare_function(s: &str) -> Option<GpuCompareFunction> {
    Some(match s {
        "never" => GpuCompareFunction::Never,
        "less" => GpuCompareFunction::Less,
        "equal" => GpuCompareFunction::Equal,
        "less-equal" => GpuCompareFunction::LessEqual,
        "greater" => GpuCompareFunction::Greater,
        "not-equal" => GpuCompareFunction::NotEqual,
        "greater-equal" => GpuCompareFunction::GreaterEqual,
        "always" => GpuCompareFunction::Always,
        _ => return None,
    })
}

pub(crate) fn parse_primitive_topology(s: &str) -> Option<GpuPrimitiveTopology> {
    Some(match s {
        "point-list" => GpuPrimitiveTopology::PointList,
        "line-list" => GpuPrimitiveTopology::LineList,
        "line-strip" => GpuPrimitiveTopology::LineStrip,
        "triangle-list" => GpuPrimitiveTopology::TriangleList,
        "triangle-strip" => GpuPrimitiveTopology::TriangleStrip,
        _ => return None,
    })
}

pub(crate) fn parse_front_face(s: &str) -> Option<GpuFrontFace> {
    Some(match s {
        "ccw" => GpuFrontFace::Ccw,
        "cw" => GpuFrontFace::Cw,
        _ => return None,
    })
}

pub(crate) fn parse_cull_mode(s: &str) -> Option<GpuCullMode> {
    Some(match s {
        "none" => GpuCullMode::None,
        "front" => GpuCullMode::Front,
        "back" => GpuCullMode::Back,
        _ => return None,
    })
}

pub(crate) fn parse_index_format(s: &str) -> Option<GpuIndexFormat> {
    Some(match s {
        "uint16" => GpuIndexFormat::Uint16,
        "uint32" => GpuIndexFormat::Uint32,
        _ => return None,
    })
}

pub(crate) fn parse_blend_factor(s: &str) -> Option<GpuBlendFactor> {
    use GpuBlendFactor::*;
    Some(match s {
        "zero" => Zero,
        "one" => One,
        "src" => Src,
        "one-minus-src" => OneMinusSrc,
        "src-alpha" => SrcAlpha,
        "one-minus-src-alpha" => OneMinusSrcAlpha,
        "dst" => Dst,
        "one-minus-dst" => OneMinusDst,
        "dst-alpha" => DstAlpha,
        "one-minus-dst-alpha" => OneMinusDstAlpha,
        "src-alpha-saturated" => SrcAlphaSaturated,
        "constant" => Constant,
        "one-minus-constant" => OneMinusConstant,
        _ => return None,
    })
}

pub(crate) fn parse_blend_operation(s: &str) -> Option<GpuBlendOperation> {
    Some(match s {
        "add" => GpuBlendOperation::Add,
        "subtract" => GpuBlendOperation::Subtract,
        "reverse-subtract" => GpuBlendOperation::ReverseSubtract,
        "min" => GpuBlendOperation::Min,
        "max" => GpuBlendOperation::Max,
        _ => return None,
    })
}

pub(crate) fn parse_stencil_operation(s: &str) -> Option<GpuStencilOperation> {
    use GpuStencilOperation::*;
    Some(match s {
        "keep" => Keep,
        "zero" => Zero,
        "replace" => Replace,
        "invert" => Invert,
        "increment-clamp" => IncrementClamp,
        "decrement-clamp" => DecrementClamp,
        "increment-wrap" => IncrementWrap,
        "decrement-wrap" => DecrementWrap,
        _ => return None,
    })
}

pub(crate) fn parse_vertex_format(s: &str) -> Option<GpuVertexFormat> {
    use GpuVertexFormat::*;
    Some(match s {
        "uint8" => Uint8,
        "uint8x2" => Uint8x2,
        "uint8x3" => Uint8x3,
        "uint8x4" => Uint8x4,
        "sint8" => Sint8,
        "sint8x2" => Sint8x2,
        "sint8x3" => Sint8x3,
        "sint8x4" => Sint8x4,
        "unorm8" => Unorm8,
        "unorm8x2" => Unorm8x2,
        "unorm8x3" => Unorm8x3,
        "unorm8x4" => Unorm8x4,
        "snorm8" => Snorm8,
        "snorm8x2" => Snorm8x2,
        "snorm8x3" => Snorm8x3,
        "snorm8x4" => Snorm8x4,
        "uint16" => Uint16,
        "uint16x2" => Uint16x2,
        "uint16x3" => Uint16x3,
        "uint16x4" => Uint16x4,
        "sint16" => Sint16,
        "sint16x2" => Sint16x2,
        "sint16x3" => Sint16x3,
        "sint16x4" => Sint16x4,
        "unorm16" => Unorm16,
        "unorm16x2" => Unorm16x2,
        "unorm16x3" => Unorm16x3,
        "unorm16x4" => Unorm16x4,
        "snorm16" => Snorm16,
        "snorm16x2" => Snorm16x2,
        "snorm16x3" => Snorm16x3,
        "snorm16x4" => Snorm16x4,
        "float16" => Float16,
        "float16x2" => Float16x2,
        "float16x3" => Float16x3,
        "float16x4" => Float16x4,
        "float32" => Float32,
        "float32x2" => Float32x2,
        "float32x3" => Float32x3,
        "float32x4" => Float32x4,
        "uint32" => Uint32,
        "uint32x2" => Uint32x2,
        "uint32x3" => Uint32x3,
        "uint32x4" => Uint32x4,
        "sint32" => Sint32,
        "sint32x2" => Sint32x2,
        "sint32x3" => Sint32x3,
        "sint32x4" => Sint32x4,
        "unorm10-10-10-2" => Unorm10_10_10_2,
        _ => return None,
    })
}

pub(crate) fn parse_vertex_step_mode(s: &str) -> Option<GpuVertexStepMode> {
    Some(match s {
        "vertex" => GpuVertexStepMode::Vertex,
        "instance" => GpuVertexStepMode::Instance { divisor: 1 },
        _ => return None,
    })
}

pub(crate) fn parse_store_op(s: &str) -> Option<GpuStoreOp> {
    Some(match s {
        "store" => GpuStoreOp::Store,
        "discard" => GpuStoreOp::Discard,
        _ => return None,
    })
}

pub(crate) fn parse_blend_component(cx: &mut JsContext<'_>, val: JsValue) -> JsResult<GpuBlendComponent> {
    if val.is_nullish() {
        return Ok(GpuBlendComponent::default());
    }
    let src_factor = match opt_str(cx, val, "srcFactor")? {
        Some(s) => parse_blend_factor(&s).ok_or_else(|| cx.vm.type_error(&format!("Invalid blend srcFactor: {s}")))?,
        None => GpuBlendFactor::One,
    };
    let dst_factor = match opt_str(cx, val, "dstFactor")? {
        Some(s) => parse_blend_factor(&s).ok_or_else(|| cx.vm.type_error(&format!("Invalid blend dstFactor: {s}")))?,
        None => GpuBlendFactor::Zero,
    };
    let operation = match opt_str(cx, val, "operation")? {
        Some(s) => parse_blend_operation(&s).ok_or_else(|| cx.vm.type_error(&format!("Invalid blend operation: {s}")))?,
        None => GpuBlendOperation::Add,
    };
    Ok(GpuBlendComponent { src_factor, dst_factor, operation })
}

pub(crate) fn parse_blend_state(cx: &mut JsContext<'_>, val: JsValue) -> JsResult<Option<GpuBlendState>> {
    if val.is_nullish() {
        return Ok(None);
    }
    let color_v = prop(cx, val, "color")?;
    let alpha_v = prop(cx, val, "alpha")?;
    Ok(Some(GpuBlendState {
        color: parse_blend_component(cx, color_v)?,
        alpha: parse_blend_component(cx, alpha_v)?,
    }))
}

pub(crate) fn parse_stencil_face(cx: &mut JsContext<'_>, val: JsValue) -> JsResult<GpuStencilFaceState> {
    if val.is_nullish() {
        return Ok(GpuStencilFaceState::default());
    }
    let compare = match opt_str(cx, val, "compare")? {
        Some(s) => parse_compare_function(&s).ok_or_else(|| cx.vm.type_error(&format!("Invalid stencil compare: {s}")))?,
        None => GpuCompareFunction::Always,
    };
    let fail_op = match opt_str(cx, val, "failOp")? {
        Some(s) => parse_stencil_operation(&s).ok_or_else(|| cx.vm.type_error(&format!("Invalid failOp: {s}")))?,
        None => GpuStencilOperation::Keep,
    };
    let depth_fail_op = match opt_str(cx, val, "depthFailOp")? {
        Some(s) => parse_stencil_operation(&s).ok_or_else(|| cx.vm.type_error(&format!("Invalid depthFailOp: {s}")))?,
        None => GpuStencilOperation::Keep,
    };
    let pass_op = match opt_str(cx, val, "passOp")? {
        Some(s) => parse_stencil_operation(&s).ok_or_else(|| cx.vm.type_error(&format!("Invalid passOp: {s}")))?,
        None => GpuStencilOperation::Keep,
    };
    Ok(GpuStencilFaceState { compare, fail_op, depth_fail_op, pass_op })
}

pub(crate) fn parse_extent_3d(cx: &mut JsContext<'_>, val: JsValue) -> JsResult<[u32; 3]> {
    if val.is_nullish() {
        return Err(cx.vm.type_error("GPUExtent3D is required"));
    }
    if cx.vm.is_array(val) {
        let items = collect_sequence(cx, val)?;
        if items.is_empty() || items.len() > 3 {
            return Err(cx.vm.type_error("GPUExtent3D sequence must have 1 to 3 elements"));
        }
        let w = cx.to_uint32(items[0])?;
        let h = if items.len() >= 2 { cx.to_uint32(items[1])? } else { 1 };
        let d = if items.len() >= 3 { cx.to_uint32(items[2])? } else { 1 };
        return Ok([w, h, d]);
    }
    let w_v = prop(cx, val, "width")?;
    if w_v.is_undefined() {
        return Err(cx.vm.type_error("GPUExtent3D.width is required"));
    }
    let w = cx.to_uint32(w_v)?;
    let h = opt_u32(cx, val, "height", 1)?;
    let d = opt_u32(cx, val, "depthOrArrayLayers", 1)?;
    Ok([w, h, d])
}

pub(crate) fn parse_origin_3d(cx: &mut JsContext<'_>, val: JsValue) -> JsResult<[u32; 3]> {
    if val.is_nullish() {
        return Ok([0, 0, 0]);
    }
    if cx.vm.is_array(val) {
        let items = collect_sequence(cx, val)?;
        if items.len() > 3 {
            return Err(cx.vm.type_error("GPUOrigin3D sequence must have at most 3 elements"));
        }
        let x = if !items.is_empty() { cx.to_uint32(items[0])? } else { 0 };
        let y = if items.len() >= 2 { cx.to_uint32(items[1])? } else { 0 };
        let z = if items.len() >= 3 { cx.to_uint32(items[2])? } else { 0 };
        return Ok([x, y, z]);
    }
    Ok([
        opt_u32(cx, val, "x", 0)?,
        opt_u32(cx, val, "y", 0)?,
        opt_u32(cx, val, "z", 0)?,
    ])
}

pub(crate) fn parse_origin_2d(cx: &mut JsContext<'_>, val: JsValue) -> JsResult<[u32; 2]> {
    if val.is_nullish() {
        return Ok([0, 0]);
    }
    if cx.vm.is_array(val) {
        let items = collect_sequence(cx, val)?;
        if items.len() > 2 {
            return Err(cx.vm.type_error("GPUOrigin2D sequence must have at most 2 elements"));
        }
        let x = if !items.is_empty() { cx.to_uint32(items[0])? } else { 0 };
        let y = if items.len() >= 2 { cx.to_uint32(items[1])? } else { 0 };
        return Ok([x, y]);
    }
    Ok([opt_u32(cx, val, "x", 0)?, opt_u32(cx, val, "y", 0)?])
}

pub(crate) fn parse_color(cx: &mut JsContext<'_>, val: JsValue) -> JsResult<[f64; 4]> {
    if val.is_nullish() {
        return Ok([0.0, 0.0, 0.0, 0.0]);
    }
    if cx.vm.is_array(val) {
        let items = collect_sequence(cx, val)?;
        if items.len() != 4 {
            return Err(cx.vm.type_error("GPUColor sequence must have 4 elements"));
        }
        return Ok([
            cx.to_number(items[0])?,
            cx.to_number(items[1])?,
            cx.to_number(items[2])?,
            cx.to_number(items[3])?,
        ]);
    }
    Ok([
        opt_f64(cx, val, "r", 0.0)?,
        opt_f64(cx, val, "g", 0.0)?,
        opt_f64(cx, val, "b", 0.0)?,
        opt_f64(cx, val, "a", 0.0)?,
    ])
}
