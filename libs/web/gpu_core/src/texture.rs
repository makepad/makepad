#![forbid(unsafe_code)]

//! Texture metadata, format & usage translation, mipmap sizing, pixel unpacking
//! (`bytes_per_row`, `rows_per_image`, `flip_y`, `premultiply_alpha`), and
//! mandatory zero-initialization tracking per `(mip, array_layer)`.

use std::collections::HashMap;

use makepad_hal::types::{
    format as hal_fmt, pass_load, pass_stencil_load, target, usage as hal_usage,
    ColorSlot, FrameMeta, Id as HalId, Pass, TextureCopyParams, MAX_COLOR_ATTACHMENTS,
};
use makepad_web_types::{
    GpuColorAttachment, GpuDepthStencilAttachment, GpuError, GpuLimits, GpuLoadOp, GpuRenderTarget,
    GpuStoreOp, GpuSurfaceId, GpuTexDataLayout, GpuTextureDesc, GpuTextureDimension, GpuTextureFormat,
    GpuTextureId, GpuTextureUsage,
};

use crate::hal_session::HalSession;
use crate::swapchain::CanvasSwapchain;

/// Translates `GpuTextureFormat` to its native `makepad_hal::types::format::*`. Stencil8 and
/// Depth24PlusStencil8 share the HAL's 24-bit depth-stencil format; Depth32FloatStencil8 has
/// its own (see [`texture_hal_format`] for a backend without it).
pub fn map_texture_format(fmt: GpuTextureFormat) -> Result<u32, GpuError> {
    use GpuTextureFormat::*;
    Ok(match fmt {
        R8Unorm => hal_fmt::R8,
        R8Snorm => hal_fmt::R8_SNORM,
        R8Uint => hal_fmt::R8_UINT,
        R8Sint => hal_fmt::R8_SINT,
        Rg8Unorm => hal_fmt::RG8,
        Rg8Snorm => hal_fmt::RG8_SNORM,
        Rg8Uint => hal_fmt::RG8_UINT,
        Rg8Sint => hal_fmt::RG8_SINT,
        R16Float => hal_fmt::R16F,
        R16Uint => hal_fmt::R16_UINT,
        R16Sint => hal_fmt::R16_SINT,
        Rg16Float => hal_fmt::RG16F,
        Rg16Uint => hal_fmt::RG16_UINT,
        Rg16Sint => hal_fmt::RG16_SINT,
        R32Float => hal_fmt::R32F,
        R32Uint => hal_fmt::R32UINT,
        R32Sint => hal_fmt::R32SINT,
        Rg32Float => hal_fmt::RG32F,
        Rg32Uint => hal_fmt::RG32_UINT,
        Rg32Sint => hal_fmt::RG32_SINT,
        Rgba8Unorm => hal_fmt::RGBA8,
        Rgba8UnormSrgb => hal_fmt::RGBA8_SRGB,
        Rgba8Snorm => hal_fmt::RGBA8_SNORM,
        Rgba8Uint => hal_fmt::RGBA8_UINT,
        Rgba8Sint => hal_fmt::RGBA8_SINT,
        Bgra8Unorm => hal_fmt::BGRA8,
        Bgra8UnormSrgb => hal_fmt::BGRA8_SRGB,
        Rgb10a2Unorm => hal_fmt::RGB10A2UNORM,
        Rgb10a2Uint => hal_fmt::RGB10A2_UINT,
        Rg11b10Ufloat => hal_fmt::RG11B10F,
        Rgb9e5Ufloat => hal_fmt::RGB9E5_FLOAT,
        Rgba16Float => hal_fmt::RGBA16F,
        Rgba16Uint => hal_fmt::RGBA16_UINT,
        Rgba16Sint => hal_fmt::RGBA16_SINT,
        Rgba32Float => hal_fmt::RGBA32F,
        Rgba32Uint => hal_fmt::RGBA32UINT,
        Rgba32Sint => hal_fmt::RGBA32SINT,
        Depth16Unorm => hal_fmt::DEPTH16,
        Depth24Plus | Depth32Float => hal_fmt::DEPTH32F,
        Stencil8 | Depth24PlusStencil8 => hal_fmt::DEPTH24_STENCIL8,
        Depth32FloatStencil8 => hal_fmt::DEPTH32F_STENCIL8,
        Bc5RgUnorm => hal_fmt::BC5,
        Bc7RgbaUnorm | Bc7RgbaUnormSrgb => hal_fmt::BC7,
        Astc4x4Unorm | Astc4x4UnormSrgb => hal_fmt::ASTC4X4,
        Bc1RgbaUnorm | Bc1RgbaUnormSrgb | Bc3RgbaUnorm | Bc3RgbaUnormSrgb => {
            return Err(GpuError::Unsupported(format!(
                "compressed texture format {fmt:?} is not supported"
            )));
        }
    })
}

/// The HAL format a texture of `fmt` is made in on a backend with `formats` (`HalInfo::formats`):
/// Depth32FloatStencil8 falls back to the 24-bit depth-stencil format where the backend lacks it.
pub fn texture_hal_format(fmt: GpuTextureFormat, formats: u64) -> Result<u32, GpuError> {
    match map_texture_format(fmt)? {
        hal_fmt::DEPTH32F_STENCIL8 if formats & (1u64 << hal_fmt::DEPTH32F_STENCIL8) == 0 => Ok(hal_fmt::DEPTH24_STENCIL8),
        f => Ok(f),
    }
}

/// A Web3D texture's levels are its own: a pass into level 0 never rebuilds them.
pub fn map_texture_usage(desc: &GpuTextureDesc) -> u16 {
    let mut u: u16 = hal_usage::SAMPLED | hal_usage::NO_AUTO_MIPS;
    if desc.usage.contains(GpuTextureUsage::RENDER_ATTACHMENT) || desc.format.is_depth_stencil() {
        u |= hal_usage::RENDER_TARGET;
    }
    if desc.usage.contains(GpuTextureUsage::STORAGE_BINDING) {
        u |= hal_usage::STORAGE;
    }
    // HAL treats 6 square colour layers without `ARRAY` as a cubemap (`TextureObj::is_cube`).
    if desc.dimension == GpuTextureDimension::D3 {
        u |= hal_usage::VOLUME;
    } else if !desc.is_cubemap && (desc.is_array || desc.depth_or_array_layers > 1) {
        u |= hal_usage::ARRAY;
    }
    u
}

pub use makepad_web_types::gpu_types::{check_texture_region, mip_extent, mip_slices};

pub fn max_mip_levels(w: u32, h: u32) -> u32 {
    let m = w.max(h).max(1);
    32 - m.leading_zeros()
}

/// `createTexture`'s size checks per dimension: a 1D texture is one row of one level, a 2D
/// texture's layers count against the array limit, a 3D texture's depth against the 3D limit
/// and its mips halve all three sides.
pub fn validate_texture_size(desc: &GpuTextureDesc, limits: &GpuLimits) -> Result<(), GpuError> {
    let (w, h, d) = (desc.width, desc.height, desc.depth_or_array_layers);
    let mips = desc.mip_level_count.max(1);
    let (fits, max_mips) = match desc.dimension {
        GpuTextureDimension::D1 => (w <= limits.max_texture_dim_2d && h == 1 && d == 1, 1),
        GpuTextureDimension::D2 => (
            w <= limits.max_texture_dim_2d && h <= limits.max_texture_dim_2d && d <= limits.max_texture_array_layers,
            max_mip_levels(w, h),
        ),
        GpuTextureDimension::D3 => {
            let max = limits.max_texture_dim_3d;
            (w <= max && h <= max && d <= max, max_mip_levels(w.max(h), d))
        }
    };
    if w == 0 || h == 0 || d == 0 || !fits {
        return Err(GpuError::Validation(format!("{:?} texture {w}x{h}x{d} exceeds device limits", desc.dimension)));
    }
    if mips > max_mips {
        return Err(GpuError::Validation(format!("mip_level_count {mips} exceeds the {max_mips} levels of a {w}x{h}x{d} texture")));
    }
    Ok(())
}

pub fn estimate_texture_bytes(hal_format: u32, desc: &GpuTextureDesc) -> u64 {
    let depth = desc.depth_or_array_layers.max(1);
    let mips = desc.mip_level_count.max(1);
    let mut total = 0u64;
    for mip in 0..mips {
        let (mw, mh) = mip_extent(desc.width, desc.height, mip);
        // A 3D texture's depth halves with its mips; an array keeps its layers.
        let slices = if desc.dimension == GpuTextureDimension::D3 { (depth >> mip).max(1) } else { depth };
        total = total.saturating_add(hal_fmt::level_bytes(hal_format, mw, mh).saturating_mul(u64::from(slices)));
    }
    total.saturating_mul(desc.sample_count.max(1) as u64)
}

/// Aspect bits of a subresource's initialised contents: a colour texture uses `ASPECT_DEPTH`
/// for its one aspect.
pub const ASPECT_DEPTH: u8 = 1;
pub const ASPECT_STENCIL: u8 = 2;

/// Live texture state tracked per `HalGpuDevice`.
pub struct TextureEntry {
    pub hal_id: HalId,
    pub hal_format: u32,
    pub desc: GpuTextureDesc,
    pub bytes: u64,
    /// Per `(layer * mips + mip)`: the aspects (`ASPECT_*`) holding defined contents.
    initialized: Vec<u8>,
    slices: Option<Box<SliceArrays>>,
    pub(crate) samples: Option<std::sync::Arc<crate::texture_copy::SampleSource>>,
}

/// Without native volume images each mip has its own arrays, so that depth
/// still shrinks, even beyond the last level of the width and height.
struct SliceArrays {
    layers: u32,
    levels: Vec<Vec<HalId>>,
}

#[derive(Clone, Copy)]
pub(crate) struct HalSlice {
    pub id: HalId,
    pub mip: u32,
    pub slice: u32,
    pub volume: bool,
}

impl HalSlice {
    pub fn layer_z(self) -> (u32, u32) {
        if self.volume { (0, self.slice) } else { (self.slice, 0) }
    }
}

impl TextureEntry {
    pub fn new(hal_id: HalId, hal_format: u32, desc: GpuTextureDesc, bytes: u64) -> Self {
        let count = (desc.mip_level_count.max(1) as usize)
            .saturating_mul(desc.depth_or_array_layers.max(1) as usize);
        Self {
            hal_id,
            hal_format,
            desc,
            bytes,
            initialized: vec![0; count],
            slices: None,
            samples: None,
        }
    }

    pub(crate) fn allocate(session: &mut HalSession, format: u32, desc: GpuTextureDesc, bytes: u64, limits: &GpuLimits) -> Self {
        let usage = map_texture_usage(&desc);
        let mips = desc.mip_level_count.max(1);
        if desc.dimension != GpuTextureDimension::D3 || session.is_headless() || session.info().sampled_volume_support().is_ok() {
            let id = session.create_texture(usage, format, desc.width, desc.height, desc.depth_or_array_layers, mips);
            return Self::new(id, format, desc, bytes);
        }
        // Slice storage supports copies, uploads, readback and attachment views.
        // Leave the native sampled image unbound: an array cannot sample as a volume.
        let mut t = Self::new(HalId::NONE, format, desc, bytes);
        let usage = (usage & !hal_usage::VOLUME) | hal_usage::ARRAY;
        let layers = limits.max_texture_array_layers.max(1);
        let mut levels = Vec::new();
        for mip in 0..mips {
            let (w, h) = mip_extent(t.desc.width, t.desc.height, mip);
            let d = t.mip_slices(mip);
            levels.push((0..d).step_by(layers as usize).map(|z| {
                session.create_texture(usage, format, w, h, (d - z).min(layers), 1)
            }).collect());
        }
        t.slices = Some(Box::new(SliceArrays { layers, levels }));
        t
    }

    pub(crate) fn hal_slice(&self, mip: u32, slice: u32) -> Result<HalSlice, GpuError> {
        if self.subresource_index(mip, slice).is_none() {
            return Err(GpuError::Validation(format!("texture subresource (mip {mip}, slice {slice}) out of range")));
        }
        Ok(if let Some(arrays) = &self.slices {
            let id = arrays.levels[mip as usize][(slice / arrays.layers) as usize];
            HalSlice { id, mip: 0, slice: slice % arrays.layers, volume: false }
        } else {
            HalSlice { id: self.hal_id, mip, slice, volume: self.desc.dimension == GpuTextureDimension::D3 }
        })
    }

    /// A volume the HAL has as one image, not as slices in arrays.
    pub(crate) fn is_native_volume(&self) -> bool {
        self.desc.dimension == GpuTextureDimension::D3 && self.slices.is_none()
    }

    pub(crate) fn sampled_slices(&self, base: u32) -> Result<Option<HalId>, GpuError> {
        let Some(arrays) = &self.slices else { return Ok(None) };
        let Some(level) = arrays.levels.get(base as usize) else {
            return Err(GpuError::Validation("invalid volume base level".into()));
        };
        let &[id] = level.as_slice() else {
            return Err(GpuError::Unsupported("volume exceeds the number of layers in one array".into()));
        };
        Ok(Some(id))
    }

    pub(crate) fn destroy(self, session: &mut HalSession) {
        if let Some(arrays) = self.slices {
            for id in arrays.levels.into_iter().flatten() { session.destroy_texture(id); }
        } else {
            session.destroy_texture(self.hal_id);
        }
    }

    /// The aspects the texture's format has.
    pub fn aspects(&self) -> u8 {
        let f = self.desc.format;
        if !f.is_depth_stencil() {
            return ASPECT_DEPTH;
        }
        (if f.has_depth() { ASPECT_DEPTH } else { 0 }) | (if f.has_stencil() { ASPECT_STENCIL } else { 0 })
    }

    /// The aspects of `(mip, layer)` with defined contents.
    pub fn initialized_aspects(&self, mip: u32, layer: u32) -> u8 {
        self.subresource_index(mip, layer).and_then(|i| self.initialized.get(i).copied()).unwrap_or(0)
    }

    fn subresource_index(&self, mip: u32, layer: u32) -> Option<usize> {
        let mips = self.desc.mip_level_count.max(1);
        if mip >= mips || layer >= self.mip_slices(mip) {
            return None;
        }
        Some((layer as usize) * (mips as usize) + (mip as usize))
    }

    /// The slices of mip `mip`: a 3D texture's depth shrinks with its mips, an array keeps its
    /// layers.
    pub fn mip_slices(&self, mip: u32) -> u32 {
        mip_slices(self.desc.dimension, self.desc.depth_or_array_layers, mip)
    }

    /// [`check_texture_region`] of this texture.
    pub fn check_region(&self, mip: u32, origin: [u32; 3], extent: [u32; 3]) -> Result<(), GpuError> {
        let d = &self.desc;
        let block = if hal_fmt::is_block(self.hal_format) { 4 } else { 1 };
        check_texture_region([d.width, d.height, d.depth_or_array_layers], d.dimension, (d.mip_level_count, block), mip, origin, extent)
    }

    pub fn is_initialized(&self, mip: u32, layer: u32) -> bool {
        let all = self.aspects();
        self.initialized_aspects(mip, layer) & all == all
    }

    pub fn mark_initialized(&mut self, mip: u32, layer: u32) {
        self.mark_aspects(mip, layer, self.aspects(), true);
    }

    /// Forgets `(mip, layer)`'s contents (a discarded attachment): it reads as zeros again.
    pub fn mark_uninitialized(&mut self, mip: u32, layer: u32) {
        self.mark_aspects(mip, layer, self.aspects(), false);
    }

    /// Records `aspects` of `(mip, layer)` as defined (`true`) or discarded.
    pub fn mark_aspects(&mut self, mip: u32, layer: u32, aspects: u8, defined: bool) {
        if let Some(slot) = self.subresource_index(mip, layer).and_then(|i| self.initialized.get_mut(i)) {
            self.samples = None;
            *slot = if defined { *slot | aspects } else { *slot & !aspects };
        }
    }

    pub fn mark_all_initialized(&mut self) {
        let all = self.aspects();
        self.samples = None;
        self.initialized.fill(all);
    }

    /// Returns all `(mip, layer)` pairs not yet initialized.
    pub fn uninitialized_subresources(&self) -> Vec<(u32, u32)> {
        let mut out = Vec::new();
        for mip in 0..self.desc.mip_level_count.max(1) {
            for layer in 0..self.mip_slices(mip) {
                if !self.is_initialized(mip, layer) {
                    out.push((mip, layer));
                }
            }
        }
        out
    }
}

/// Validates that `data` holds every slice of `0..layout.depth_or_array_layers` before writing.
pub fn validate_write_footprint(
    data: &[u8],
    layout: &GpuTexDataLayout,
    hal_format: u32,
) -> Result<(), GpuError> {
    if layout.width == 0 || layout.height == 0 || layout.depth_or_array_layers == 0 {
        return Ok(());
    }
    let offset = usize::try_from(layout.offset)
        .map_err(|_| GpuError::Validation("texture upload offset overflow".into()))?;
    if offset > data.len() {
        return Err(GpuError::Validation("texture upload offset exceeds source byte slice".into()));
    }
    let src_len = data.len() - offset;
    let layers = layout.depth_or_array_layers as usize;
    if hal_fmt::is_block(hal_format) {
        let slice_bytes = usize::try_from(hal_fmt::level_bytes(hal_format, layout.width, layout.height))
            .map_err(|_| GpuError::Validation("compressed slice overflow".into()))?;
        let need = layers.checked_mul(slice_bytes)
            .ok_or_else(|| GpuError::Validation("compressed upload size overflow".into()))?;
        if need > src_len {
            return Err(GpuError::Validation("compressed texture upload truncated".into()));
        }
        return Ok(());
    }
    let bpp = hal_fmt::texel_bytes(hal_format) as usize;
    let tight_row = (layout.width as usize).checked_mul(bpp)
        .ok_or_else(|| GpuError::Validation("texture row bytes overflow".into()))?;
    let src_row_stride = layout.bytes_per_row.map_or(tight_row, |r| r as usize);
    if src_row_stride < tight_row {
        return Err(GpuError::Validation(format!("bytes_per_row ({src_row_stride}) is smaller than row byte width ({tight_row})")));
    }
    let rows_per_img = layout.rows_per_image.unwrap_or(layout.height) as usize;
    if rows_per_img < layout.height as usize {
        return Err(GpuError::Validation("rows_per_image is smaller than upload height".into()));
    }
    let img_stride = src_row_stride.checked_mul(rows_per_img)
        .ok_or_else(|| GpuError::Validation("texture image stride overflow".into()))?;
    let last_base = (layers - 1).checked_mul(img_stride)
        .ok_or_else(|| GpuError::Validation("texture layer offset overflow".into()))?;
    let last_rows = ((layout.height - 1) as usize).checked_mul(src_row_stride)
        .and_then(|r| r.checked_add(tight_row))
        .ok_or_else(|| GpuError::Validation("texture row end overflow".into()))?;
    let need = last_base.checked_add(last_rows)
        .ok_or_else(|| GpuError::Validation("texture upload end overflow".into()))?;
    if need > src_len {
        return Err(GpuError::Validation(format!("texture upload source truncated (needed byte {need}, len {src_len})")));
    }
    Ok(())
}

/// Allocates tightly-packed zero bytes for one 2D mip slice.
pub fn zero_subresource_bytes(hal_format: u32, w: u32, h: u32) -> Result<Vec<u8>, GpuError> {
    let bytes = usize::try_from(hal_fmt::level_bytes(hal_format, w, h))
        .map_err(|_| GpuError::OutOfMemory("texture zero-init size overflow".into()))?;
    let mut out = Vec::new();
    out.try_reserve_exact(bytes)
        .map_err(|_| GpuError::OutOfMemory("texture zero-init allocation failed".into()))?;
    out.resize(bytes, 0u8);
    Ok(out)
}

/// Unpacks one 2D slice (`layer_idx` in `0..layout.depth_or_array_layers`) from `data` into
/// tightly-packed HAL upload bytes, applying `bytes_per_row`, `rows_per_image`, `flip_y`, and
/// `premultiply_alpha`.
pub fn unpack_texture_slice(
    data: &[u8],
    layout: &GpuTexDataLayout,
    hal_format: u32,
    layer_idx: u32,
) -> Result<Vec<u8>, GpuError> {
    let w = layout.width;
    let h = layout.height;
    if w == 0 || h == 0 {
        return Ok(Vec::new());
    }
    let offset = usize::try_from(layout.offset)
        .map_err(|_| GpuError::Validation("texture upload offset overflow".into()))?;
    if offset > data.len() {
        return Err(GpuError::Validation(
            "texture upload offset exceeds source byte slice".into(),
        ));
    }
    let src = &data[offset..];

    if hal_fmt::is_block(hal_format) {
        let slice_bytes = usize::try_from(hal_fmt::level_bytes(hal_format, w, h))
            .map_err(|_| GpuError::Validation("compressed slice overflow".into()))?;
        let start = (layer_idx as usize)
            .checked_mul(slice_bytes)
            .ok_or_else(|| GpuError::Validation("compressed layer offset overflow".into()))?;
        let end = start
            .checked_add(slice_bytes)
            .ok_or_else(|| GpuError::Validation("compressed layer end overflow".into()))?;
        let bytes = src.get(start..end).ok_or_else(|| {
            GpuError::Validation("compressed texture upload truncated".into())
        })?;
        return Ok(bytes.to_vec());
    }

    let bpp = hal_fmt::texel_bytes(hal_format) as usize;
    let tight_row = (w as usize)
        .checked_mul(bpp)
        .ok_or_else(|| GpuError::Validation("texture row bytes overflow".into()))?;
    let src_row_stride = layout.bytes_per_row.map_or(tight_row, |r| r as usize);
    if src_row_stride < tight_row {
        return Err(GpuError::Validation(format!(
            "bytes_per_row ({src_row_stride}) is smaller than row byte width ({tight_row})"
        )));
    }
    let rows_per_img = layout.rows_per_image.unwrap_or(h) as usize;
    if rows_per_img < h as usize {
        return Err(GpuError::Validation(
            "rows_per_image is smaller than upload height".into(),
        ));
    }
    let img_stride = src_row_stride
        .checked_mul(rows_per_img)
        .ok_or_else(|| GpuError::Validation("texture image stride overflow".into()))?;
    let layer_base = (layer_idx as usize)
        .checked_mul(img_stride)
        .ok_or_else(|| GpuError::Validation("texture layer offset overflow".into()))?;

    let total_out = tight_row
        .checked_mul(h as usize)
        .ok_or_else(|| GpuError::Validation("texture upload size overflow".into()))?;
    let mut out = Vec::with_capacity(total_out);
    for dst_y in 0..h as usize {
        let src_y = if layout.flip_y {
            (h as usize - 1) - dst_y
        } else {
            dst_y
        };
        let row_start = layer_base
            .checked_add(src_y.checked_mul(src_row_stride).ok_or_else(|| {
                GpuError::Validation("texture row offset overflow".into())
            })?)
            .ok_or_else(|| GpuError::Validation("texture row offset overflow".into()))?;
        let row_end = row_start
            .checked_add(tight_row)
            .ok_or_else(|| GpuError::Validation("texture row end overflow".into()))?;
        let row = src.get(row_start..row_end).ok_or_else(|| {
            GpuError::Validation(format!(
                "texture upload source truncated (needed byte {row_end}, len {})",
                src.len()
            ))
        })?;
        out.extend_from_slice(row);
    }

    if layout.premultiply_alpha
        && matches!(
            hal_format,
            hal_fmt::RGBA8 | hal_fmt::RGBA8_SRGB | hal_fmt::BGRA8
        )
    {
        for px in out.chunks_exact_mut(4) {
            let a = px[3] as u16;
            px[0] = ((px[0] as u16 * a + 127) / 255) as u8;
            px[1] = ((px[1] as u16 * a + 127) / 255) as u8;
            px[2] = ((px[2] as u16 * a + 127) / 255) as u8;
        }
    }

    Ok(out)
}

/// Ensures `(mip, layer)` of `tex_id` has been explicitly zero-initialized on the GPU before
/// any read, partial write, `LOAD` attachment use, copy, or readback.
pub fn ensure_texture_subresource_initialized(
    textures: &mut HashMap<GpuTextureId, TextureEntry>,
    session: &mut HalSession,
    tex_id: GpuTextureId,
    mip: u32,
    layer: u32,
) -> Result<(), GpuError> {
    let (sub, hal_format, w, h, is_depth, missing, samples) = {
        let entry = textures
            .get(&tex_id)
            .ok_or_else(|| GpuError::Validation("unknown texture id".into()))?;
        let missing = entry.aspects() & !entry.initialized_aspects(mip, layer);
        if missing == 0 {
            return Ok(());
        }
        let (mw, mh) = mip_extent(entry.desc.width, entry.desc.height, mip);
        (entry.hal_slice(mip, layer)?, entry.hal_format, mw, mh, entry.desc.format.is_depth_stencil(), missing, entry.desc.sample_count.max(1))
    };
    if session.is_agx() {
        if is_depth {
            // The HAL has no pass without a colour attachment. `build_render_pass_desc` clears
            // what is undefined in the next pass that has one.
            return Err(GpuError::Unsupported("this GPU clears depth and stencil only in a pass that draws".into()));
        }
        if mip > 0 { return Err(crate::agx::no_levels()); }
    }
    if is_depth {
        // WebGPU's lazy clear: depth 0.0, stencil 0, each aspect only where it is undefined
        // (a stored aspect beside a discarded one loads).
        let clear = |aspect: u8| missing & aspect != 0;
        let frame_id = session.next_frame_id();
        session.writer.frame_begin(frame_id, FrameMeta::default());
        session.writer.pass(Pass {
            samples, store_samples: u8::from(samples > 1),
            depth: sub.id,
            depth_mip: sub.mip as u16,
            depth_layer: sub.slice,
            load: [
                pass_load::DONT_CARE,
                pass_load::DONT_CARE,
                pass_load::DONT_CARE,
                pass_load::DONT_CARE,
                if clear(ASPECT_DEPTH) { pass_load::CLEAR } else { pass_load::LOAD },
            ],
            stencil_load: if clear(ASPECT_STENCIL) { pass_stencil_load::CLEAR } else { pass_stencil_load::LOAD },
            clear_depth: 0.0,
            clear_stencil: 0,
            viewport: [0.0, 0.0, w as f32, h as f32],
            dpi: 1.0,
            ..Default::default()
        });
        session.writer.frame_end(sub.id, target::TEXTURE);
        session.submit_frame(frame_id);
    } else {
        let zeros = zero_subresource_bytes(hal_format, w, h)?;
        session.update_subresource(sub.id, sub.volume, sub.mip, [0, 0, w, h], sub.slice, &zeros);
    }
    if let Some(entry) = textures.get_mut(&tex_id) {
        entry.mark_initialized(mip, layer);
    }
    Ok(())
}

/// Ensures every `(mip, layer)` of `tex_id` is initialized before sampling or mipmap generation.
/// On AGX that is the one level a colour texture has: it samples no other, and no depth.
pub fn ensure_all_texture_mips_initialized(
    textures: &mut HashMap<GpuTextureId, TextureEntry>,
    session: &mut HalSession,
    tex_id: GpuTextureId,
) -> Result<(), GpuError> {
    let entry = textures
        .get(&tex_id)
        .ok_or_else(|| GpuError::Validation("unknown texture id".into()))?;
    let mut uninit = entry.uninitialized_subresources();
    if session.is_agx() {
        let depth = entry.desc.format.is_depth_stencil();
        uninit.retain(|&(mip, _)| mip == 0 && !depth);
    }
    for (mip, layer) in uninit {
        ensure_texture_subresource_initialized(textures, session, tex_id, mip, layer)?;
    }
    Ok(())
}

/// Resolves a render target into `(hal_id, mip_level, array_layer, width, height)`.
pub fn resolve_render_target(
    surfaces: &HashMap<GpuSurfaceId, CanvasSwapchain>,
    textures: &HashMap<GpuTextureId, TextureEntry>,
    rt: GpuRenderTarget,
) -> Result<(HalId, u32, u32, u32, u32), GpuError> {
    match rt {
        GpuRenderTarget::None => Ok((HalId::NONE, 0, 0, 0, 0)),
        GpuRenderTarget::Canvas(sid) => {
            let sw = surfaces
                .get(&sid)
                .ok_or_else(|| GpuError::Validation("unknown canvas surface".into()))?;
            Ok((sw.active_color_tex(), 0, 0, sw.desc.width, sw.desc.height))
        }
        GpuRenderTarget::Texture {
            texture,
            mip_level,
            array_layer,
        } => {
            let entry = textures
                .get(&texture)
                .ok_or_else(|| GpuError::Validation("unknown render target texture".into()))?;
            if !entry.desc.usage.contains(GpuTextureUsage::RENDER_ATTACHMENT)
                && !entry.desc.format.is_depth_stencil()
            {
                return Err(GpuError::Validation(
                    "texture lacks RENDER_ATTACHMENT usage".into(),
                ));
            }
            let (mw, mh) = mip_extent(entry.desc.width, entry.desc.height, mip_level);
            let sub = entry.hal_slice(mip_level, array_layer)?;
            Ok((sub.id, sub.mip, sub.slice, mw, mh))
        }
    }
}

/// One end of a texture copy: `(texture, mip, origin)`, the origin's z a layer of an array or
/// a slice of a 3D texture.
pub type CopySide = (GpuTextureId, u32, [u32; 3]);

/// A texture-to-texture copy's validation, before either end is initialised: both regions lie
/// in their textures, the sample counts match, the formats are copy-compatible, and a copy
/// within one texture leaves its source and destination apart.
pub(crate) fn check_texture_copy(
    textures: &HashMap<GpuTextureId, TextureEntry>,
    (src_tex, src_mip, src_origin): CopySide,
    (dst_tex, dst_mip, dst_origin): CopySide,
    extent: [u32; 3],
    allow_msaa_src: bool,
) -> Result<(), GpuError> {
    let err = |m: String| Err(GpuError::Validation(m));
    let (Some(s), Some(d)) = (textures.get(&src_tex), textures.get(&dst_tex)) else {
        return err("unknown copy source or destination texture".into());
    };
    s.check_region(src_mip, src_origin, extent)?;
    d.check_region(dst_mip, dst_origin, extent)?;
    let (sf, df) = (s.desc.format, d.desc.format);
    let (ss, ds) = (s.desc.sample_count.max(1), d.desc.sample_count.max(1));
    if allow_msaa_src {
        if ds != 1 {
            return err("resolve destination must be single-sampled".into());
        }
        if ss > 1 && src_tex == dst_tex {
            return err("resolve source and destination must differ".into());
        }
    } else if ss != ds {
        return err("copy source and destination have different sample counts".into());
    }
    if sf.linear() != df.linear() {
        return err(format!("copy formats {sf:?} and {df:?} are not copy-compatible"));
    }
    let volume = s.desc.dimension == GpuTextureDimension::D3;
    let apart = u64::from(src_origin[2]) + u64::from(extent[2]) <= u64::from(dst_origin[2])
        || u64::from(dst_origin[2]) + u64::from(extent[2]) <= u64::from(src_origin[2]);
    if src_tex == dst_tex && src_mip == dst_mip && (volume || !apart) {
        return err("a copy within one texture overlaps its source and destination subresources".into());
    }
    Ok(())
}

/// A texture-to-texture copy (or MSAA resolve when `allow_msaa_src` is true): validated whole,
/// then both ends initialised, then copied slice by slice.
pub fn copy_texture_to_texture_checked(
    textures: &mut HashMap<GpuTextureId, TextureEntry>,
    session: &mut HalSession,
    src: CopySide,
    dst: CopySide,
    extent: [u32; 3],
    allow_msaa_src: bool,
) -> Result<(), GpuError> {
    check_texture_copy(textures, src, dst, extent, allow_msaa_src)?;
    let [ew, eh, ed] = extent;
    if ew == 0 || eh == 0 || ed == 0 {
        return Ok(());
    }
    let ((src_tex, src_mip, so), (dst_tex, dst_mip, do_)) = (src, dst);
    for d in 0..ed {
        ensure_texture_subresource_initialized(textures, session, src_tex, src_mip, so[2] + d)?;
        ensure_texture_subresource_initialized(textures, session, dst_tex, dst_mip, do_[2] + d)?;
    }
    if let Some(t) = textures.get_mut(&dst_tex) { t.samples = None; }
    for d in 0..ed {
        let src = textures[&src_tex].hal_slice(src_mip, so[2] + d)?;
        let dst = textures[&dst_tex].hal_slice(dst_mip, do_[2] + d)?;
        let (src_layer, src_z) = src.layer_z();
        let (dst_layer, dst_z) = dst.layer_z();
        session.copy_texture(src.id, dst.id, TextureCopyParams {
            src_mip: src.mip,
            src_layer,
            src_origin: [so[0], so[1], src_z],
            dst_mip: dst.mip,
            dst_layer,
            dst_origin: [do_[0], do_[1], dst_z],
            extent: [ew, eh, 1],
        });
    }
    Ok(())
}

/// WebGPU `copyTextureToTexture` (rejecting mismatched sample counts).
pub fn copy_texture_to_texture(
    textures: &mut HashMap<GpuTextureId, TextureEntry>,
    session: &mut HalSession,
    src: CopySide,
    dst: CopySide,
    extent: [u32; 3],
) -> Result<(), GpuError> {
    copy_texture_to_texture_checked(textures, session, src, dst, extent, false)
}

/// Output of validating and assembling a HAL `Pass` descriptor from Web3D attachments.
pub struct PreparedPassDesc {
    /// The pass with everything but its colour attachments, which are `colors`.
    pub pass: Pass,
    pub colors: Vec<ColorSlot>,
    pub primary_target: HalId,
    /// `(texture, mip, layer, aspects)` the pass stores.
    pub tex_to_mark: Vec<(GpuTextureId, u32, u32, u8)>,
    /// `(texture, mip, layer, aspects)` with store op Discard: those contents are dropped.
    pub tex_to_discard: Vec<(GpuTextureId, u32, u32, u8)>,
    /// The canvases the pass renders into, and whether it stores them.
    pub canvases_used: Vec<(GpuSurfaceId, bool)>,
    /// Per colour attachment: multisampled and resolved into its resolve target.
    pub resolved: Vec<bool>,
    /// Post-pass copies into the backing colour and resolve targets.
    pub store_copies: Vec<(HalId, HalId, TextureCopyParams)>,
}

/// The format and sample count of a render target.
pub(crate) fn target_format_samples(
    surfaces: &HashMap<GpuSurfaceId, CanvasSwapchain>,
    textures: &HashMap<GpuTextureId, TextureEntry>,
    rt: GpuRenderTarget,
) -> Result<(GpuTextureFormat, u32), GpuError> {
    match rt {
        GpuRenderTarget::None => None,
        GpuRenderTarget::Canvas(sid) => surfaces.get(&sid).map(|s| (s.desc.format, if s.desc.antialias { 4 } else { 1 })),
        GpuRenderTarget::Texture { texture, .. } => {
            textures.get(&texture).map(|t| (t.desc.format, t.desc.sample_count.max(1)))
        }
    }
    .ok_or_else(|| GpuError::Validation("unknown render target".into()))
}

/// Sample count all attachments of a pass share.
fn same_samples(samples: &mut u32, n: u32) -> Result<(), GpuError> {
    if *samples != 0 && *samples != n {
        return Err(GpuError::Validation(format!(
            "render pass attachments have different sample counts ({} and {n})",
            *samples
        )));
    }
    *samples = n;
    Ok(())
}

/// A colour attachment's resolve target, checked against the multisampled attachment
/// (`format`, `samples`, `w` x `h`): returns `(hal_id, mip, layer)` to render into.
fn check_resolve_target(
    surfaces: &HashMap<GpuSurfaceId, CanvasSwapchain>,
    textures: &HashMap<GpuTextureId, TextureEntry>,
    rt: GpuRenderTarget,
    (format, samples, w, h): (GpuTextureFormat, u32, u32, u32),
    view_format: Option<GpuTextureFormat>,
) -> Result<(HalId, u32, u32), GpuError> {
    let (r_id, r_mip, r_layer, rw, rh) = resolve_render_target(surfaces, textures, rt)?;
    let (r_format, r_samples) = target_format_samples(surfaces, textures, rt)?;
    let err = |m: String| Err(GpuError::Validation(m));
    if samples <= 1 {
        return err("resolveTarget requires a multisampled color attachment".into());
    }
    if r_samples != 1 {
        return err(format!("resolveTarget must be single-sampled, not {r_samples} samples"));
    }
    if r_format != format && !(view_format.is_some() && r_format.linear() == format.linear()) {
        return err(format!("resolveTarget format {r_format:?} does not match its attachment format {format:?}"));
    }
    if (rw, rh) != (w, h) {
        return err(format!("resolveTarget size {rw}x{rh} does not match its attachment size {w}x{h}"));
    }
    Ok((r_id, r_mip, r_layer))
}

/// A colour clear as the HAL takes it: integer formats carry their exact values' bits.
pub(crate) fn clear_slot_value(hal_format: u32, c: [f64; 4]) -> [f32; 4] {
    if hal_fmt::is_sint(hal_format) {
        c.map(|v| f32::from_bits(v as i32 as u32))
    } else if hal_fmt::is_integer(hal_format) {
        c.map(|v| f32::from_bits(v as u32))
    } else {
        c.map(|v| v as f32)
    }
}

/// Validates render-pass attachments, zero-initializes loaded texture targets, and builds the HAL `Pass`.
pub fn build_render_pass_desc(
    limits: GpuLimits,
    surfaces: &HashMap<GpuSurfaceId, CanvasSwapchain>,
    textures: &mut HashMap<GpuTextureId, TextureEntry>,
    session: &mut HalSession,
    views: &mut crate::bind_state::PassViews,
    color_attachments: &[GpuColorAttachment],
    depth_stencil_attachment: Option<&GpuDepthStencilAttachment>,
) -> Result<PreparedPassDesc, GpuError> {
    // A HAL pass has its own number of colour slots, whatever the limits advertise.
    if color_attachments.len() > (limits.max_color_attachments as usize).min(MAX_COLOR_ATTACHMENTS) {
        return Err(GpuError::Validation(
            "render pass exceeds max_color_attachments".into(),
        ));
    }
    if !color_attachments.iter().any(|a| !matches!(a.target, GpuRenderTarget::None))
        && depth_stencil_attachment.is_none()
    {
        return Err(GpuError::Validation("render pass has no attachments".into()));
    }
    if let Some(ds) = depth_stencil_attachment.filter(|_| !session.is_agx()) {
        // A loaded or read-only aspect (no load op) keeps what the subresource holds.
        if let GpuRenderTarget::Texture { texture, mip_level, array_layer } = ds.target {
            let format = textures.get(&texture).map(|t| t.desc.format);
            let (depth_kept, stencil_kept) = (
                !matches!(ds.depth_load_op, Some(GpuLoadOp::Clear(_))),
                !matches!(ds.stencil_load_op, Some(GpuLoadOp::Clear(_))),
            );
            if format.is_some_and(|f| depth_kept && f.has_depth() || stencil_kept && f.has_stencil()) {
                ensure_texture_subresource_initialized(textures, session, texture, mip_level, array_layer)?;
            }
        }
    }

    let mut pass = Pass { dpi: 1.0, ..Default::default() };
    let mut colors = Vec::with_capacity(color_attachments.len());
    let (mut target_w, mut target_h, mut primary_target) = (0u32, 0u32, HalId::NONE);
    let (mut tex_to_mark, mut tex_to_discard, mut canvases_used) = (Vec::new(), Vec::new(), Vec::new());
    // Every attachment of a pass covers the same extent.
    let mut extent: Option<(u32, u32)> = None;
    let mut same_extent = |w: u32, h: u32| match extent.replace((w, h)) {
        Some(e) if e != (w, h) => Err(GpuError::Validation(format!(
            "render pass attachments have different sizes ({}x{} and {w}x{h})", e.0, e.1
        ))),
        _ => Ok(()),
    };
    let (mut samples, mut resolved, mut store_copies) = (0u32, vec![false; color_attachments.len()], Vec::new());

    for (i, att) in color_attachments.iter().enumerate() {
        if matches!(att.target, GpuRenderTarget::None) {
            colors.push(ColorSlot { id: HalId::NONE, load: pass_load::LOAD, clear: [0.0; 4], layer: 0, mip: 0 });
            continue;
        }
        let (mut hal_id, mut mip, mut layer, w, h) = resolve_render_target(surfaces, textures, att.target)?;
        let (base_format, n) = target_format_samples(surfaces, textures, att.target)?;
        let format = att.view_format.unwrap_or(base_format);
        if format.linear() != base_format.linear() {
            return Err(GpuError::Validation("incompatible attachment view format".into()));
        }
        same_samples(&mut samples, n)?;
        same_extent(w, h)?;
        // `storeOp: "discard"` leaves the attachment's contents undefined; WebGPU lazily
        // clears such a subresource, so it reads back as zeros (zero-init on next use).
        let discarded = att.store_op == GpuStoreOp::Discard;
        // A zero upload only resets the resolved image. Clear in the pass
        // itself so LOAD after discard also starts with zero in every sample.
        let force_clear = match att.target {
            GpuRenderTarget::Canvas(sid) => surfaces.get(&sid).is_some_and(|s| s.needs_clear),
            GpuRenderTarget::Texture { texture, mip_level, array_layer } => {
                !textures[&texture].is_initialized(mip_level, array_layer)
            }
            GpuRenderTarget::None => false,
        };
        // A compatible sRGB view changes the attachment's blend and write
        // encoding. Keep the backing texels unchanged across load and store.
        if format != base_format {
            let view = views.image(session, map_texture_format(format)?, [w, h, 1], 1, hal_usage::RENDER_TARGET)?;
            if att.load_op == GpuLoadOp::Load && !force_clear {
                session.copy_texture(hal_id, view, TextureCopyParams {
                    src_mip: mip, src_layer: layer, src_origin: [0; 3],
                    dst_mip: 0, dst_layer: 0, dst_origin: [0; 3], extent: [w, h, 1],
                });
            }
            if !discarded {
                store_copies.push((view, hal_id, TextureCopyParams {
                    src_mip: 0, src_layer: 0, src_origin: [0; 3],
                    dst_mip: mip, dst_layer: layer, dst_origin: [0; 3], extent: [w, h, 1],
                }));
            }
            (hal_id, mip, layer) = (view, 0, 0);
        }
        if let Some(rt) = att.resolve_target {
            let (r_id, r_mip, r_layer) = check_resolve_target(surfaces, textures, rt, (format, n, w, h), att.view_format)?;
            // The HAL keys multisample storage by attachment. Loading or keeping
            // samples must use that same storage across changes of resolve target.
            // A clear-and-discard pass can resolve straight into the destination.
            if discarded && matches!(att.load_op, GpuLoadOp::Clear(_)) && target_format_samples(surfaces, textures, rt)?.0 == format {
                (hal_id, mip, layer) = (r_id, r_mip, r_layer);
            } else {
                store_copies.push((hal_id, r_id, TextureCopyParams {
                    src_mip: mip, src_layer: layer, src_origin: [0, 0, 0],
                    dst_mip: r_mip, dst_layer: r_layer, dst_origin: [0, 0, 0], extent: [w, h, 1],
                }));
            }
            match rt {
                GpuRenderTarget::None => {}
                GpuRenderTarget::Texture { texture, mip_level, array_layer } => {
                    tex_to_mark.push((texture, mip_level, array_layer, ASPECT_DEPTH));
                }
                GpuRenderTarget::Canvas(sid) => canvases_used.push((sid, true)),
            }
            resolved[i] = true;
        }
        if primary_target.is_none() {
            primary_target = hal_id;
            target_w = w;
            target_h = h;
        }
        let (load, clear) = match att.load_op {
            GpuLoadOp::Clear(c) => (pass_load::CLEAR, clear_slot_value(map_texture_format(format)?, c)),
            GpuLoadOp::Load if force_clear => (pass_load::CLEAR, [0.0; 4]),
            GpuLoadOp::Load => (pass_load::LOAD, [0.0; 4]),
        };
        colors.push(ColorSlot { id: hal_id, load, clear, layer, mip: mip as u16 });
        match att.target {
            GpuRenderTarget::None => {}
            GpuRenderTarget::Texture { texture, mip_level, array_layer } if discarded => {
                tex_to_discard.push((texture, mip_level, array_layer, ASPECT_DEPTH));
            }
            GpuRenderTarget::Texture { texture, mip_level, array_layer } => {
                tex_to_mark.push((texture, mip_level, array_layer, ASPECT_DEPTH));
            }
            // A discarded canvas reads as cleared from then on.
            GpuRenderTarget::Canvas(sid) => canvases_used.push((sid, !discarded)),
        }
    }

    if let Some(ds) = depth_stencil_attachment {
        // The aspects without defined contents, which this pass clears where it would load them,
        // and the depth they get. A texture's are defined by now except on AGX.
        let (undefined, undefined_depth) = match ds.target {
            GpuRenderTarget::Canvas(sid) => (surfaces.get(&sid).map_or(0, |s| !s.initialized_depth_stencil), 1.0),
            GpuRenderTarget::Texture { texture, mip_level, array_layer } if session.is_agx() => {
                (textures.get(&texture).map_or(0, |t| t.aspects() & !t.initialized_aspects(mip_level, array_layer)), 0.0)
            }
            _ => (0, 0.0),
        };
        let force_clear = |aspect: u8| undefined & aspect != 0;
        let (d_id, w, h) = match ds.target {
            GpuRenderTarget::None => return Err(GpuError::Validation("depthStencilAttachment has no target".into())),
            GpuRenderTarget::Canvas(sid) => {
                let sw = surfaces
                    .get(&sid)
                    .ok_or_else(|| GpuError::Validation("unknown canvas surface".into()))?;
                let dt = sw.depth_tex.ok_or_else(|| {
                    GpuError::Validation("canvas surface created without depth/stencil".into())
                })?;
                (dt, sw.desc.width, sw.desc.height)
            }
            GpuRenderTarget::Texture { texture, mip_level, array_layer } => {
                let (id, mip, layer, w, h) = resolve_render_target(surfaces, textures, ds.target)?;
                (pass.depth_mip, pass.depth_layer) = (mip as u16, layer);
                // Per aspect: a stored one is defined, a discarded one reads as cleared, a
                // read-only or absent one keeps what it had, or the clear it got in its place.
                let aspects = textures.get(&texture).map_or(0, TextureEntry::aspects);
                let mut by_op = |op: Option<GpuStoreOp>, aspect: u8| match op {
                    _ if aspects & aspect == 0 => {}
                    Some(GpuStoreOp::Store) => tex_to_mark.push((texture, mip_level, array_layer, aspect)),
                    Some(GpuStoreOp::Discard) => tex_to_discard.push((texture, mip_level, array_layer, aspect)),
                    None if force_clear(aspect) => tex_to_mark.push((texture, mip_level, array_layer, aspect)),
                    None => {}
                };
                by_op(ds.depth_store_op, ASPECT_DEPTH);
                by_op(ds.stencil_store_op, ASPECT_STENCIL);
                (id, w, h)
            }
        };
        same_samples(&mut samples, target_format_samples(surfaces, textures, ds.target)?.1)?;
        same_extent(w, h)?;
        if primary_target.is_none() {
            primary_target = d_id;
            target_w = w;
            target_h = h;
        }
        pass.depth = d_id;
        // Without a load op an aspect is read-only (it loads) or absent from the format.
        let format = target_format_samples(surfaces, textures, ds.target)?.0;
        match ds.depth_load_op {
            Some(GpuLoadOp::Clear(v)) => { pass.load[4] = pass_load::CLEAR; pass.clear_depth = v; }
            Some(GpuLoadOp::Load) if force_clear(ASPECT_DEPTH) => { pass.load[4] = pass_load::CLEAR; pass.clear_depth = undefined_depth; }
            Some(GpuLoadOp::Load) => pass.load[4] = pass_load::LOAD,
            None if format.has_depth() && force_clear(ASPECT_DEPTH) => { pass.load[4] = pass_load::CLEAR; pass.clear_depth = undefined_depth; }
            None if format.has_depth() => pass.load[4] = pass_load::LOAD,
            None => pass.load[4] = pass_load::DONT_CARE,
        }
        match ds.stencil_load_op {
            Some(GpuLoadOp::Clear(v)) => {
                pass.stencil_load = pass_stencil_load::CLEAR;
                pass.clear_stencil = v & 0xff;
            }
            Some(GpuLoadOp::Load) if force_clear(ASPECT_STENCIL) => {
                pass.stencil_load = pass_stencil_load::CLEAR;
                pass.clear_stencil = 0;
            }
            Some(GpuLoadOp::Load) => pass.stencil_load = pass_stencil_load::LOAD,
            None if format.has_stencil() && force_clear(ASPECT_STENCIL) => {
                pass.stencil_load = pass_stencil_load::CLEAR;
                pass.clear_stencil = 0;
            }
            None if format.has_stencil() => pass.stencil_load = pass_stencil_load::LOAD,
            None => pass.stencil_load = pass_stencil_load::DONT_CARE,
        }
    }
    pass.viewport = [0.0, 0.0, target_w as f32, target_h as f32];
    if samples > 1 {
        pass.samples = samples;
        // A resolve also needs the full sample count on the very first draw.
        // Transient passes may run single-sampled while a variant is compiling.
        pass.store_samples = u8::from(color_attachments.iter().any(|a| a.target != GpuRenderTarget::None
            && (a.store_op == GpuStoreOp::Store || a.resolve_target.is_some()))
            || depth_stencil_attachment.is_some_and(|a| a.depth_store_op == Some(GpuStoreOp::Store) || a.stencil_store_op == Some(GpuStoreOp::Store)));
    }

    Ok(PreparedPassDesc {
        pass,
        colors,
        primary_target,
        tex_to_mark,
        tex_to_discard,
        canvases_used,
        resolved,
        store_copies,
    })
}
