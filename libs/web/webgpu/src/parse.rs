#![forbid(unsafe_code)]

//! WebGPU descriptor and enum parsers translating JS values into `makepad_web_types` structs.

use makepad_js::error::JsResult;
use makepad_js::{JsContext, JsValue};
use makepad_web_types::{
    GpuAddressMode, GpuBlendComponent, GpuBlendFactor, GpuBlendOperation, GpuBlendState,
    GpuCompareFunction, GpuCullMode, GpuFilterMode, GpuFrontFace, GpuIndexFormat,
    GpuPrimitiveTopology, GpuStencilFaceState, GpuStencilOperation, GpuStoreOp, GpuTextureAspect,
    GpuTextureDimension, GpuTextureFormat, GpuTextureSampleType, GpuTextureViewDimension, GpuVertexFormat,
    GpuVertexStepMode,
};

use crate::helpers::{collect_sequence, opt_f64, opt_u32, optional_member, prop};
use crate::layout_compat::TextureAccess;

/// A WebIDL enum converted at the point its dictionary member is read.
pub(crate) trait DescriptorEnum: Sized {
    fn parse(name: &str) -> Option<Self>;

    fn checked(cx: &mut JsContext<'_>, name: &str, label: &str) -> JsResult<Self> {
        Self::parse(name).ok_or_else(|| cx.vm.type_error(&format!("Invalid {label}: {name}")))
    }

    fn member(cx: &mut JsContext<'_>, obj: JsValue, key: &str) -> JsResult<Option<Self>> {
        Self::named_member(cx, obj, key, key)
    }

    fn named_member(cx: &mut JsContext<'_>, obj: JsValue, key: &str, label: &str) -> JsResult<Option<Self>> {
        optional_member(cx, obj, key, |cx, v| {
            let name = cx.to_string(v)?;
            Self::checked(cx, &name, label)
        })
    }

    // Some descriptors report only the key, omitting the invalid value.
    fn key_only_member(cx: &mut JsContext<'_>, obj: JsValue, key: &str) -> JsResult<Option<Self>> {
        optional_member(cx, obj, key, |cx, v| {
            Self::parse(&cx.to_string(v)?).ok_or_else(|| cx.vm.type_error(&format!("Invalid {key}")))
        })
    }

    fn update(&mut self, cx: &mut JsContext<'_>, obj: JsValue, key: &str) -> JsResult<()> {
        if let Some(value) = Self::key_only_member(cx, obj, key)? {
            *self = value;
        }
        Ok(())
    }
}

macro_rules! descriptor_enum {
    ($ty:ident; $($key:literal => $variant:ident,)*) => {
        impl DescriptorEnum for $ty {
            fn parse(name: &str) -> Option<Self> {
                match name {
                    $($key => Some(Self::$variant),)*
                    _ => None,
                }
            }
        }
    };
    // GPUTexture reflects the same spelling back to JS.
    ($ty:ident, $name:ident; $($key:literal => $variant:ident,)*) => {
        descriptor_enum!($ty; $($key => $variant,)*);

        pub(crate) fn $name(value: $ty) -> &'static str {
            match value {
                $($ty::$variant => $key,)*
            }
        }
    };
}

descriptor_enum! {
    GpuTextureFormat, texture_format_name;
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
    "rgb10a2uint" => Rgb10a2Uint,
    "rg11b10ufloat" => Rg11b10Ufloat,
    "rgb9e5ufloat" => Rgb9e5Ufloat,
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
}

descriptor_enum! {
    GpuTextureDimension, texture_dimension_name;
    "1d" => D1,
    "2d" => D2,
    "3d" => D3,
}

descriptor_enum! {
    GpuTextureViewDimension;
    "1d" => D1,
    "2d" => D2,
    "2d-array" => D2Array,
    "cube" => Cube,
    "cube-array" => CubeArray,
    "3d" => D3,
}

descriptor_enum! {
    GpuTextureAspect;
    "all" => All,
    "stencil-only" => StencilOnly,
    "depth-only" => DepthOnly,
}

descriptor_enum! {
    GpuAddressMode;
    "clamp-to-edge" => ClampToEdge,
    "repeat" => Repeat,
    "mirror-repeat" => MirrorRepeat,
}

descriptor_enum! {
    GpuFilterMode;
    "nearest" => Nearest,
    "linear" => Linear,
}

descriptor_enum! {
    GpuCompareFunction;
    "never" => Never,
    "less" => Less,
    "equal" => Equal,
    "less-equal" => LessEqual,
    "greater" => Greater,
    "not-equal" => NotEqual,
    "greater-equal" => GreaterEqual,
    "always" => Always,
}

descriptor_enum! {
    GpuPrimitiveTopology;
    "point-list" => PointList,
    "line-list" => LineList,
    "line-strip" => LineStrip,
    "triangle-list" => TriangleList,
    "triangle-strip" => TriangleStrip,
}

descriptor_enum! {
    GpuFrontFace;
    "ccw" => Ccw,
    "cw" => Cw,
}

descriptor_enum! {
    GpuCullMode;
    "none" => None,
    "front" => Front,
    "back" => Back,
}

descriptor_enum! {
    GpuIndexFormat;
    "uint16" => Uint16,
    "uint32" => Uint32,
}

descriptor_enum! {
    GpuBlendFactor;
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
}

descriptor_enum! {
    GpuBlendOperation;
    "add" => Add,
    "subtract" => Subtract,
    "reverse-subtract" => ReverseSubtract,
    "min" => Min,
    "max" => Max,
}

descriptor_enum! {
    GpuStencilOperation;
    "keep" => Keep,
    "zero" => Zero,
    "replace" => Replace,
    "invert" => Invert,
    "increment-clamp" => IncrementClamp,
    "decrement-clamp" => DecrementClamp,
    "increment-wrap" => IncrementWrap,
    "decrement-wrap" => DecrementWrap,
}

descriptor_enum! {
    GpuVertexFormat;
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
    "snorm10-10-10-2" => Snorm10_10_10_2,
    "unorm8x4-bgra" => Unorm8x4Bgra,
}

impl DescriptorEnum for GpuVertexStepMode {
    fn parse(name: &str) -> Option<Self> {
        match name {
            "vertex" => Some(Self::Vertex),
            "instance" => Some(Self::Instance { divisor: 1 }),
            _ => None,
        }
    }
}

descriptor_enum! {
    GpuStoreOp;
    "store" => Store,
    "discard" => Discard,
}

// GPUStorageTextureAccess has no spelling for the internal External variant.
descriptor_enum! {
    TextureAccess;
    "read-only" => ReadOnly,
    "write-only" => WriteOnly,
    "read-write" => ReadWrite,
}

descriptor_enum! {
    GpuTextureSampleType;
    "float" => Float,
    "unfilterable-float" => UnfilterableFloat,
    "depth" => Depth,
    "sint" => Sint,
    "uint" => Uint,
}

pub(crate) fn parse_blend_component(cx: &mut JsContext<'_>, val: JsValue) -> JsResult<GpuBlendComponent> {
    if val.is_nullish() {
        return Ok(GpuBlendComponent::default());
    }
    let src_factor = GpuBlendFactor::named_member(cx, val, "srcFactor", "blend srcFactor")?
        .unwrap_or(GpuBlendFactor::One);
    let dst_factor = GpuBlendFactor::named_member(cx, val, "dstFactor", "blend dstFactor")?
        .unwrap_or(GpuBlendFactor::Zero);
    let operation = GpuBlendOperation::named_member(cx, val, "operation", "blend operation")?
        .unwrap_or(GpuBlendOperation::Add);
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
    let compare = GpuCompareFunction::named_member(cx, val, "compare", "stencil compare")?
        .unwrap_or(GpuCompareFunction::Always);
    let fail_op = GpuStencilOperation::member(cx, val, "failOp")?
        .unwrap_or(GpuStencilOperation::Keep);
    let depth_fail_op = GpuStencilOperation::member(cx, val, "depthFailOp")?
        .unwrap_or(GpuStencilOperation::Keep);
    let pass_op = GpuStencilOperation::member(cx, val, "passOp")?
        .unwrap_or(GpuStencilOperation::Keep);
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

pub(crate) fn parse_origin<const N: usize>(cx: &mut JsContext<'_>, val: JsValue) -> JsResult<[u32; N]> {
    let mut origin = [0; N];
    if val.is_nullish() {
        return Ok(origin);
    }
    if cx.vm.is_array(val) {
        let items = collect_sequence(cx, val)?;
        if items.len() > N {
            return Err(cx.vm.type_error(&format!("GPUOrigin{N}D sequence must have at most {N} elements")));
        }
        for (axis, item) in origin.iter_mut().zip(items) {
            *axis = cx.to_uint32(item)?;
        }
    } else {
        for (axis, name) in origin.iter_mut().zip(["x", "y", "z"]) {
            *axis = opt_u32(cx, val, name, 0)?;
        }
    }
    Ok(origin)
}

/// GPUTexelCopyTextureInfo. Encoders retain the wrapper, queue writes use the id immediately.
pub(crate) struct TextureCopy {
    pub texture: JsValue,
    pub tex_id: u64,
    pub mip_level: u32,
    pub origin: [u32; 3],
    pub aspect: GpuTextureAspect,
}

pub(crate) fn parse_texture_copy(cx: &mut JsContext<'_>, val: JsValue) -> JsResult<TextureCopy> {
    let texture = prop(cx, val, "texture")?;
    let tex_id = crate::HostClass::GpuTexture.receiver(cx, texture)?;
    let mip_level = opt_u32(cx, val, "mipLevel", 0)?;
    let origin_v = prop(cx, val, "origin")?;
    let origin = parse_origin::<3>(cx, origin_v)?;
    let aspect = GpuTextureAspect::key_only_member(cx, val, "aspect")?
        .unwrap_or(GpuTextureAspect::All);
    Ok(TextureCopy { texture, tex_id, mip_level, origin, aspect })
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
