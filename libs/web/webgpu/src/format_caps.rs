#![forbid(unsafe_code)]

//! WebGPU's texture format capabilities for a device without `texture-formats-tier1/2`: which
//! formats may be render attachments, multisampled, or bound as (read-write) storage textures,
//! which sample types a view binds as, with the optional `rg11b10ufloat-renderable`,
//! `bgra8unorm-storage` and `float32-filterable` features when enabled.

use makepad_web_types::{GpuTextureAspect, GpuTextureFormat, GpuTextureSampleType, GpuTextureUsage};

/// The device features that widen the core format capabilities.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct FormatFeatures {
    pub rg11b10ufloat_renderable: bool,
    pub bgra8unorm_storage: bool,
    pub float32_filterable: bool,
}

impl FormatFeatures {
    pub(crate) fn of(enabled: &[&str]) -> Self {
        let has = |name: &str| enabled.contains(&name);
        Self {
            rg11b10ufloat_renderable: has("rg11b10ufloat-renderable"),
            bgra8unorm_storage: has("bgra8unorm-storage"),
            float32_filterable: has("float32-filterable"),
        }
    }
}

/// A color format that may be a render attachment (and a render pipeline color target).
pub(crate) fn color_renderable(f: GpuTextureFormat, feat: FormatFeatures) -> bool {
    use GpuTextureFormat::*;
    match f {
        R8Unorm | R8Uint | R8Sint | Rg8Unorm | Rg8Uint | Rg8Sint | Rgba8Unorm | Rgba8UnormSrgb | Rgba8Uint
        | Rgba8Sint | Bgra8Unorm | Bgra8UnormSrgb | R16Uint | R16Sint | R16Float | Rg16Uint | Rg16Sint
        | Rg16Float | Rgba16Uint | Rgba16Sint | Rgba16Float | R32Uint | R32Sint | R32Float | Rg32Uint
        | Rg32Sint | Rg32Float | Rgba32Uint | Rgba32Sint | Rgba32Float | Rgb10a2Unorm | Rgb10a2Uint => true,
        Rg11b10Ufloat => feat.rg11b10ufloat_renderable,
        _ => false,
    }
}

fn depth_or_stencil(f: GpuTextureFormat) -> bool {
    f.has_depth() || f == GpuTextureFormat::Stencil8
}

/// Any format that may be a render attachment: renderable color formats and every depth/stencil
/// format.
pub(crate) fn renderable(f: GpuTextureFormat, feat: FormatFeatures) -> bool {
    color_renderable(f, feat) || depth_or_stencil(f)
}

/// A format that supports multisampling: the renderable ones except 32-bit integer formats and
/// the two- and four-component 32-bit formats.
pub(crate) fn multisample(f: GpuTextureFormat, feat: FormatFeatures) -> bool {
    use GpuTextureFormat::*;
    renderable(f, feat) && !matches!(f, R32Uint | R32Sint | Rg32Uint | Rg32Sint | Rg32Float | Rgba32Uint | Rgba32Sint | Rgba32Float)
}

/// Resolve support is narrower than multisampling. Integer and 32-bit float
/// colour samples cannot be averaged into a single texel.
pub(crate) fn resolvable(f: GpuTextureFormat) -> bool {
    use GpuTextureFormat::*;
    matches!(f, R8Unorm | Rg8Unorm | Rgba8Unorm | Rgba8UnormSrgb | Bgra8Unorm | Bgra8UnormSrgb
        | R16Float | Rg16Float | Rgba16Float | Rgb10a2Unorm | Rg11b10Ufloat)
}

/// A format that may be a read-only or write-only storage texture.
pub(crate) fn storage(f: GpuTextureFormat, feat: FormatFeatures) -> bool {
    use GpuTextureFormat::*;
    match f {
        Rgba8Unorm | Rgba8Snorm | Rgba8Uint | Rgba8Sint | Rgba16Uint | Rgba16Sint | Rgba16Float | R32Uint
        | R32Sint | R32Float | Rg32Uint | Rg32Sint | Rg32Float | Rgba32Uint | Rgba32Sint | Rgba32Float => true,
        Bgra8Unorm => feat.bgra8unorm_storage,
        _ => false,
    }
}

/// A format that may be a read-write storage texture.
pub(crate) fn read_write_storage(f: GpuTextureFormat) -> bool {
    matches!(f, GpuTextureFormat::R32Uint | GpuTextureFormat::R32Sint | GpuTextureFormat::R32Float)
}

/// A texture and each of its views must support their respective usages.
pub(crate) fn check_format_usage(
    f: GpuTextureFormat,
    usage: GpuTextureUsage,
    feat: FormatFeatures,
) -> Result<(), String> {
    if usage.contains(GpuTextureUsage::RENDER_ATTACHMENT) && !renderable(f, feat) {
        return Err(format!("Format {f:?} cannot be a render attachment"));
    }
    if usage.contains(GpuTextureUsage::STORAGE_BINDING) && !storage(f, feat) {
        return Err(format!("Format {f:?} cannot be a storage texture"));
    }
    Ok(())
}

pub(crate) fn check_texture_format(
    f: GpuTextureFormat,
    usage: GpuTextureUsage,
    sample_count: u32,
    mip_level_count: u32,
    feat: FormatFeatures,
) -> Result<(), String> {
    check_format_usage(f, usage, feat)?;
    if sample_count > 1 {
        if !multisample(f, feat) {
            return Err(format!("Format {f:?} does not support multisampling"));
        }
        if mip_level_count != 1 || usage.contains(GpuTextureUsage::STORAGE_BINDING) || !usage.contains(GpuTextureUsage::RENDER_ATTACHMENT) {
            return Err("A multisampled texture has one mip level and RENDER_ATTACHMENT without STORAGE_BINDING usage".into());
        }
    }
    Ok(())
}

/// Whether a view of `f` through `aspect` binds as a texture of `sample_type`: a depth aspect as
/// "depth" or "unfilterable-float", a stencil aspect and unsigned integer formats as "uint",
/// signed integer formats as "sint", and float formats as "unfilterable-float" or, unless 32-bit
/// (without `float32-filterable`), "float".
pub(crate) fn binds_as(f: GpuTextureFormat, aspect: GpuTextureAspect, sample_type: GpuTextureSampleType, feat: FormatFeatures) -> bool {
    use GpuTextureFormat::*;
    use GpuTextureSampleType as S;
    let stencil = f == Stencil8 || f.has_stencil() && aspect == GpuTextureAspect::StencilOnly;
    let depth = f.has_depth() && !stencil;
    let uint = matches!(f, R8Uint | R16Uint | Rg8Uint | R32Uint | Rg16Uint | Rgba8Uint | Rg32Uint | Rgba16Uint | Rgba32Uint | Rgb10a2Uint);
    let sint = matches!(f, R8Sint | R16Sint | Rg8Sint | R32Sint | Rg16Sint | Rgba8Sint | Rg32Sint | Rgba16Sint | Rgba32Sint);
    let float = !(uint || sint || depth_or_stencil(f));
    match sample_type {
        S::Depth => depth,
        S::Uint => stencil || uint,
        S::Sint => sint,
        S::UnfilterableFloat => depth || float,
        S::Float => float && (feat.float32_filterable || !matches!(f, R32Float | Rg32Float | Rgba32Float)),
    }
}

/// Whether a texture of `f` may have views of `view` (WebGPU "texture view format compatible"):
/// the same format, or the two differ only in sRGB-ness.
pub(crate) fn view_compatible(f: GpuTextureFormat, view: GpuTextureFormat) -> bool {
    f.linear() == view.linear()
}

/// The format of the aspect `aspect` selects of `f`: one aspect of a depth-stencil format is its
/// depth or stencil format; otherwise `f`.
pub(crate) fn aspect_format(f: GpuTextureFormat, aspect: GpuTextureAspect) -> GpuTextureFormat {
    use GpuTextureFormat::*;
    match (f, aspect) {
        (Depth24PlusStencil8, GpuTextureAspect::DepthOnly) => Depth24Plus,
        (Depth32FloatStencil8, GpuTextureAspect::DepthOnly) => Depth32Float,
        (Depth24PlusStencil8 | Depth32FloatStencil8, GpuTextureAspect::StencilOnly) => Stencil8,
        _ => f,
    }
}

/// The aspects `aspect` selects of `f`: "depth-only" needs a depth format and "stencil-only" a
/// stencil format.
pub(crate) fn has_aspect(f: GpuTextureFormat, aspect: GpuTextureAspect) -> bool {
    match aspect {
        GpuTextureAspect::All => true,
        GpuTextureAspect::DepthOnly => f.has_depth(),
        GpuTextureAspect::StencilOnly => f.has_stencil(),
    }
}

/// The optional feature a format needs; using the format without it is a TypeError (WebGPU).
pub(crate) fn required_feature(f: GpuTextureFormat) -> Option<&'static str> {
    use GpuTextureFormat::*;
    match f {
        Depth32FloatStencil8 => Some("depth32float-stencil8"),
        Bc1RgbaUnorm | Bc1RgbaUnormSrgb | Bc3RgbaUnorm | Bc3RgbaUnormSrgb | Bc5RgUnorm | Bc7RgbaUnorm
        | Bc7RgbaUnormSrgb => Some("texture-compression-bc"),
        Astc4x4Unorm | Astc4x4UnormSrgb => Some("texture-compression-astc"),
        _ => None,
    }
}
