#![forbid(unsafe_code)]

//! Texture metadata, format & usage translation, mipmap sizing, pixel unpacking
//! (`bytes_per_row`, `rows_per_image`, `flip_y`, `premultiply_alpha`), and
//! mandatory zero-initialization tracking per `(mip, array_layer)`.

use std::collections::HashMap;

use makepad_hal::types::{
    format as hal_fmt, pass_load, pass_stencil_load, target, usage as hal_usage,
    FrameMeta, Id as HalId, Pass, TextureCopyParams,
};
use makepad_web_types::{
    GpuColorAttachment, GpuDepthStencilAttachment, GpuError, GpuLimits, GpuLoadOp, GpuRenderTarget,
    GpuStoreOp, GpuSurfaceId, GpuTexDataLayout, GpuTextureDesc, GpuTextureDimension, GpuTextureFormat,
    GpuTextureId, GpuTextureUsage,
};

use crate::hal_session::HalSession;
use crate::swapchain::CanvasSwapchain;

/// Translates `GpuTextureFormat` to the closest native `makepad_hal::types::format::*`.
pub fn map_texture_format(fmt: GpuTextureFormat) -> Result<u32, GpuError> {
    use GpuTextureFormat::*;
    Ok(match fmt {
        R8Unorm | R8Snorm | R8Uint | R8Sint | Stencil8 => hal_fmt::R8,
        Rg8Unorm | Rg8Snorm | Rg8Uint | Rg8Sint => hal_fmt::RG8,
        R16Float | R16Uint | R16Sint => hal_fmt::R16F,
        Rg16Float | Rg16Uint | Rg16Sint => hal_fmt::RG16F,
        R32Float => hal_fmt::R32F,
        R32Uint => hal_fmt::R32UINT,
        R32Sint => hal_fmt::R32SINT,
        Rg32Float | Rg32Uint | Rg32Sint => hal_fmt::RG32F,
        Rgba8Unorm => hal_fmt::RGBA8,
        Rgba8UnormSrgb => hal_fmt::RGBA8_SRGB,
        Rgba8Snorm => hal_fmt::RGBA8_SNORM,
        Rgba8Uint | Rgba8Sint => hal_fmt::RGBA8,
        Bgra8Unorm | Bgra8UnormSrgb => hal_fmt::BGRA8,
        Rgb10a2Unorm => hal_fmt::RGB10A2UNORM,
        Rg11b10Ufloat => hal_fmt::RG11B10F,
        Rgba16Float | Rgba16Uint | Rgba16Sint => hal_fmt::RGBA16F,
        Rgba32Float => hal_fmt::RGBA32F,
        Rgba32Uint => hal_fmt::RGBA32UINT,
        Rgba32Sint => hal_fmt::RGBA32SINT,
        Depth16Unorm => hal_fmt::DEPTH16,
        Depth24Plus | Depth32Float => hal_fmt::DEPTH32F,
        Depth24PlusStencil8 | Depth32FloatStencil8 => hal_fmt::DEPTH24_STENCIL8,
        Bc5RgUnorm => hal_fmt::BC5,
        Bc7RgbaUnorm | Bc7RgbaUnormSrgb => hal_fmt::BC7,
        Astc4x4Unorm | Astc4x4UnormSrgb => hal_fmt::ASTC4X4,
        Bc1RgbaUnorm | Bc1RgbaUnormSrgb | Bc3RgbaUnorm | Bc3RgbaUnormSrgb => {
            return Err(GpuError::Unsupported(format!(
                "compressed texture format {fmt:?} unsupported by HAL"
            )));
        }
    })
}

pub fn map_texture_usage(desc: &GpuTextureDesc) -> u16 {
    let mut u: u16 = hal_usage::SAMPLED;
    if desc.usage.contains(GpuTextureUsage::RENDER_ATTACHMENT) || desc.format.is_depth_stencil() {
        u |= hal_usage::RENDER_TARGET;
    }
    if desc.usage.contains(GpuTextureUsage::STORAGE_BINDING) {
        u |= hal_usage::STORAGE;
    }
    // HAL treats 6 square colour layers without `ARRAY` as a cubemap (`TextureObj::is_cube`).
    if desc.dimension == GpuTextureDimension::D3 {
        u |= hal_usage::VOLUME;
    } else if !desc.is_cubemap && desc.depth_or_array_layers > 1 {
        u |= hal_usage::ARRAY;
    }
    u
}

pub fn mip_extent(base_w: u32, base_h: u32, mip: u32) -> (u32, u32) {
    ((base_w >> mip).max(1), (base_h >> mip).max(1))
}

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
        let layers = self.desc.depth_or_array_layers.max(1);
        if mip >= mips || layer >= layers {
            return None;
        }
        Some((layer as usize) * (mips as usize) + (mip as usize))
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
            *slot = if defined { *slot | aspects } else { *slot & !aspects };
        }
    }

    pub fn mark_all_initialized(&mut self) {
        let all = self.aspects();
        self.initialized.fill(all);
    }

    /// Returns all `(mip, layer)` pairs not yet initialized.
    pub fn uninitialized_subresources(&self) -> Vec<(u32, u32)> {
        let mips = self.desc.mip_level_count.max(1);
        let layers = self.desc.depth_or_array_layers.max(1);
        let mut out = Vec::new();
        for layer in 0..layers {
            for mip in 0..mips {
                if !self.is_initialized(mip, layer) {
                    out.push((mip, layer));
                }
            }
        }
        out
    }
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
    let (hal_id, hal_format, w, h, is_depth, missing, volume) = {
        let entry = textures
            .get(&tex_id)
            .ok_or_else(|| GpuError::Validation("unknown texture id".into()))?;
        let missing = entry.aspects() & !entry.initialized_aspects(mip, layer);
        if missing == 0 {
            return Ok(());
        }
        let (mw, mh) = mip_extent(entry.desc.width, entry.desc.height, mip);
        let volume = entry.desc.dimension == GpuTextureDimension::D3;
        (entry.hal_id, entry.hal_format, mw, mh, entry.desc.format.is_depth_stencil(), missing, volume)
    };
    if is_depth {
        // WebGPU's lazy clear: depth 0.0, stencil 0, each aspect only where it is undefined
        // (a stored aspect beside a discarded one loads).
        // HAL runs a texture pass only with a colour target: an untouched (don't-care) scratch
        // one makes this a depth-only pass.
        let clear = |aspect: u8| missing & aspect != 0;
        let scratch = session.create_texture(hal_usage::RENDER_TARGET, hal_fmt::RGBA8, w, h, 1, 1);
        let frame_id = session.next_frame_id();
        session.writer.frame_begin(frame_id, FrameMeta::default());
        session.writer.pass(Pass {
            color: [scratch, HalId::NONE, HalId::NONE, HalId::NONE],
            depth: hal_id,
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
        session.writer.frame_end(scratch, target::TEXTURE);
        let done = session.wait_frame(frame_id);
        session.destroy_texture(scratch);
        done?;
    } else {
        let zeros = zero_subresource_bytes(hal_format, w, h)?;
        session.update_subresource(hal_id, volume, mip, [0, 0, w, h], layer, &zeros);
    }
    if let Some(entry) = textures.get_mut(&tex_id) {
        entry.mark_initialized(mip, layer);
    }
    Ok(())
}

/// Ensures every `(mip, layer)` of `tex_id` is initialized before sampling or mipmap generation.
pub fn ensure_all_texture_mips_initialized(
    textures: &mut HashMap<GpuTextureId, TextureEntry>,
    session: &mut HalSession,
    tex_id: GpuTextureId,
) -> Result<(), GpuError> {
    let uninit = textures
        .get(&tex_id)
        .ok_or_else(|| GpuError::Validation("unknown texture id".into()))?
        .uninitialized_subresources();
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
            Ok((entry.hal_id, mip_level, array_layer, mw, mh))
        }
    }
}

/// Executes a GPU texture-to-texture or canvas-to-texture copy after ensuring initialization.
#[allow(clippy::too_many_arguments)]
pub fn copy_texture_to_texture(
    textures: &mut HashMap<GpuTextureId, TextureEntry>,
    session: &mut HalSession,
    src_tex: GpuTextureId,
    src_mip: u32,
    src_origin: [u32; 3],
    dst_tex: GpuTextureId,
    dst_mip: u32,
    dst_origin: [u32; 3],
    extent: [u32; 3],
) -> Result<(), GpuError> {
    let [ew, eh, ed] = extent;
    let slices = ed.max(1);
    for d in 0..slices {
        ensure_texture_subresource_initialized(textures, session, src_tex, src_mip, src_origin[2] + d)?;
        ensure_texture_subresource_initialized(textures, session, dst_tex, dst_mip, dst_origin[2] + d)?;
    }
    let src_hal = textures
        .get(&src_tex)
        .ok_or_else(|| GpuError::Validation("unknown src texture".into()))?
        .hal_id;
    let dst_hal = textures
        .get(&dst_tex)
        .ok_or_else(|| GpuError::Validation("unknown dst texture".into()))?
        .hal_id;
    for d in 0..slices {
        session.copy_texture(
            src_hal,
            dst_hal,
            TextureCopyParams {
                src_mip,
                src_layer: src_origin[2] + d,
                src_origin: [src_origin[0], src_origin[1], 0],
                dst_mip,
                dst_layer: dst_origin[2] + d,
                dst_origin: [dst_origin[0], dst_origin[1], 0],
                extent: [ew, eh, 1],
            },
        );
    }
    Ok(())
}

/// Output of validating and assembling a HAL `Pass` descriptor from Web3D attachments.
pub struct PreparedPassDesc {
    pub pass: Pass,
    pub primary_target: HalId,
    /// `(texture, mip, layer, aspects)` the pass stores.
    pub tex_to_mark: Vec<(GpuTextureId, u32, u32, u8)>,
    /// `(texture, mip, layer, aspects)` with store op Discard: those contents are dropped.
    pub tex_to_discard: Vec<(GpuTextureId, u32, u32, u8)>,
    /// The canvases the pass renders into, and whether it stores them.
    pub canvases_used: Vec<(GpuSurfaceId, bool)>,
    /// Per colour attachment: multisampled and resolved into its resolve target.
    pub resolved: Vec<bool>,
    /// After the pass: copies of resolved images back into multisampled textures whose store
    /// op is Store, `(resolve target, multisampled texture, region)`.
    pub msaa_copies: Vec<(HalId, HalId, TextureCopyParams)>,
}

/// The format and sample count of a render target.
fn target_format_samples(
    surfaces: &HashMap<GpuSurfaceId, CanvasSwapchain>,
    textures: &HashMap<GpuTextureId, TextureEntry>,
    rt: GpuRenderTarget,
) -> Result<(GpuTextureFormat, u32), GpuError> {
    match rt {
        GpuRenderTarget::Canvas(sid) => surfaces.get(&sid).map(|s| (s.desc.format, 1)),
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
    if r_format != format {
        return err(format!("resolveTarget format {r_format:?} does not match its attachment format {format:?}"));
    }
    if (rw, rh) != (w, h) {
        return err(format!("resolveTarget size {rw}x{rh} does not match its attachment size {w}x{h}"));
    }
    Ok((r_id, r_mip, r_layer))
}

/// Validates render-pass attachments, zero-initializes loaded texture targets, and builds the HAL `Pass`.
pub fn build_render_pass_desc(
    limits: GpuLimits,
    surfaces: &HashMap<GpuSurfaceId, CanvasSwapchain>,
    textures: &mut HashMap<GpuTextureId, TextureEntry>,
    session: &mut HalSession,
    color_attachments: &[GpuColorAttachment],
    depth_stencil_attachment: Option<&GpuDepthStencilAttachment>,
) -> Result<PreparedPassDesc, GpuError> {
    // A HAL pass has four colour slots, whatever the limits advertise.
    if color_attachments.len() > (limits.max_color_attachments as usize).min(4) {
        return Err(GpuError::Validation(
            "render pass exceeds max_color_attachments".into(),
        ));
    }
    if color_attachments.is_empty() && depth_stencil_attachment.is_none() {
        return Err(GpuError::Validation("render pass has no attachments".into()));
    }
    for att in color_attachments {
        if matches!(att.load_op, GpuLoadOp::Load) {
            if let GpuRenderTarget::Texture { texture, mip_level, array_layer } = att.target {
                ensure_texture_subresource_initialized(textures, session, texture, mip_level, array_layer)?;
            }
        }
    }
    if let Some(ds) = depth_stencil_attachment {
        if matches!(ds.depth_load_op, Some(GpuLoadOp::Load))
            || matches!(ds.stencil_load_op, Some(GpuLoadOp::Load))
        {
            if let GpuRenderTarget::Texture { texture, mip_level, array_layer } = ds.target {
                ensure_texture_subresource_initialized(textures, session, texture, mip_level, array_layer)?;
            }
        }
    }

    let mut pass = Pass { dpi: 1.0, ..Default::default() };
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
    let (mut samples, mut resolved, mut msaa_copies) = (0u32, vec![false; color_attachments.len()], Vec::new());
    // Copies issued only once every attachment validated, so a rejected pass changes nothing.
    let mut load_copies = Vec::new();

    for (i, att) in color_attachments.iter().enumerate() {
        let (mut hal_id, mut mip, mut layer, w, h) = resolve_render_target(surfaces, textures, att.target)?;
        let (format, n) = target_format_samples(surfaces, textures, att.target)?;
        same_samples(&mut samples, n)?;
        same_extent(w, h)?;
        // `storeOp: "discard"` leaves the attachment's contents undefined; WebGPU lazily
        // clears such a subresource, so it reads back as zeros (zero-init on next use).
        let discarded = att.store_op == GpuStoreOp::Discard;
        if let Some(rt) = att.resolve_target {
            // The HAL renders multisampled and resolves into the resolve target.
            let (r_id, r_mip, r_layer) = check_resolve_target(surfaces, textures, rt, (format, n, w, h))?;
            if matches!(att.load_op, GpuLoadOp::Load) {
                // The HAL loads the pass from its resolve target: give it what this attachment
                // stored, whichever texture the pass resolves into.
                let params = TextureCopyParams {
                    src_mip: mip, src_layer: layer, src_origin: [0, 0, 0],
                    dst_mip: r_mip, dst_layer: r_layer, dst_origin: [0, 0, 0], extent: [w, h, 1],
                };
                load_copies.push((hal_id, r_id, params));
            }
            if att.store_op == GpuStoreOp::Store {
                let params = TextureCopyParams {
                    src_mip: r_mip, src_layer: r_layer, src_origin: [0, 0, 0],
                    dst_mip: mip, dst_layer: layer, dst_origin: [0, 0, 0], extent: [w, h, 1],
                };
                msaa_copies.push((r_id, hal_id, params));
            }
            match rt {
                GpuRenderTarget::Texture { texture, mip_level, array_layer } => {
                    tex_to_mark.push((texture, mip_level, array_layer, ASPECT_DEPTH));
                }
                GpuRenderTarget::Canvas(sid) => canvases_used.push((sid, true)),
            }
            (hal_id, mip, layer) = (r_id, r_mip, r_layer);
            resolved[i] = true;
        }
        if primary_target.is_none() {
            primary_target = hal_id;
            target_w = w;
            target_h = h;
        }
        pass.color[i] = hal_id;
        pass.color_mip[i] = mip as u16;
        pass.layer[i] = layer;
        let force_clear = matches!(
            att.target,
            GpuRenderTarget::Canvas(sid) if surfaces.get(&sid).is_some_and(|s| s.needs_clear)
        );
        match att.load_op {
            GpuLoadOp::Clear(c) => {
                pass.load[i] = pass_load::CLEAR;
                pass.clear[i] = [c[0] as f32, c[1] as f32, c[2] as f32, c[3] as f32];
            }
            GpuLoadOp::Load if force_clear => {
                pass.load[i] = pass_load::CLEAR;
                pass.clear[i] = [0.0; 4];
            }
            GpuLoadOp::Load => pass.load[i] = pass_load::LOAD,
        }
        match att.target {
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
        let (d_id, w, h) = match ds.target {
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
                let (id, _, _, w, h) = resolve_render_target(surfaces, textures, ds.target)?;
                // Per aspect: a stored one is defined, a discarded one reads as cleared, a
                // read-only or absent one keeps what it had.
                let aspects = textures.get(&texture).map_or(0, TextureEntry::aspects);
                let mut by_op = |op: Option<GpuStoreOp>, aspect: u8| match op {
                    _ if aspects & aspect == 0 => {}
                    Some(GpuStoreOp::Store) => tex_to_mark.push((texture, mip_level, array_layer, aspect)),
                    Some(GpuStoreOp::Discard) => tex_to_discard.push((texture, mip_level, array_layer, aspect)),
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
        match ds.depth_load_op {
            Some(GpuLoadOp::Clear(v)) => { pass.load[4] = pass_load::CLEAR; pass.clear_depth = v; }
            Some(GpuLoadOp::Load) => pass.load[4] = pass_load::LOAD,
            None => pass.load[4] = pass_load::DONT_CARE,
        }
        match ds.stencil_load_op {
            Some(GpuLoadOp::Clear(v)) => {
                pass.stencil_load = pass_stencil_load::CLEAR;
                pass.clear_stencil = v & 0xff;
            }
            Some(GpuLoadOp::Load) => pass.stencil_load = pass_stencil_load::LOAD,
            None => pass.stencil_load = pass_stencil_load::DONT_CARE,
        }
    }
    for (src, dst, params) in load_copies {
        session.copy_texture(src, dst, params);
    }
    pass.viewport = [0.0, 0.0, target_w as f32, target_h as f32];
    if samples > 1 {
        pass.samples = samples;
    }

    Ok(PreparedPassDesc {
        pass,
        primary_target,
        tex_to_mark,
        tex_to_discard,
        canvases_used,
        resolved,
        msaa_copies,
    })
}
