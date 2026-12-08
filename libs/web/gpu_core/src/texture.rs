#![forbid(unsafe_code)]

//! Texture metadata, format & usage translation, mipmap sizing, pixel unpacking
//! (`bytes_per_row`, `rows_per_image`, `flip_y`, `premultiply_alpha`), and
//! mandatory zero-initialization tracking per `(mip, array_layer)`.

use std::collections::HashMap;

use makepad_hal::types::{
    format as hal_fmt, pass_load, pass_stencil_load, target, usage as hal_usage, FrameMeta,
    Id as HalId, Pass, TextureCopyParams,
};
use makepad_web_types::{
    GpuColorAttachment, GpuDepthStencilAttachment, GpuError, GpuLimits, GpuLoadOp, GpuRenderTarget,
    GpuSurfaceId, GpuTexDataLayout, GpuTextureDesc, GpuTextureDimension, GpuTextureFormat,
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

pub fn estimate_texture_bytes(hal_format: u32, desc: &GpuTextureDesc) -> u64 {
    let layers = desc.depth_or_array_layers.max(1) as u64;
    let mips = desc.mip_level_count.max(1);
    let mut total = 0u64;
    for mip in 0..mips {
        let (mw, mh) = mip_extent(desc.width, desc.height, mip);
        total = total.saturating_add(hal_fmt::level_bytes(hal_format, mw, mh).saturating_mul(layers));
    }
    total.saturating_mul(desc.sample_count.max(1) as u64)
}

/// Live texture state tracked per `HalGpuDevice`.
pub struct TextureEntry {
    pub hal_id: HalId,
    pub hal_format: u32,
    pub desc: GpuTextureDesc,
    pub bytes: u64,
    /// Per `(layer * mips + mip)` zero-initialization tracking bitset.
    initialized: Vec<bool>,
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
            initialized: vec![false; count],
        }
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
        self.subresource_index(mip, layer)
            .and_then(|i| self.initialized.get(i).copied())
            .unwrap_or(false)
    }

    pub fn mark_initialized(&mut self, mip: u32, layer: u32) {
        if let Some(idx) = self.subresource_index(mip, layer) {
            if let Some(slot) = self.initialized.get_mut(idx) {
                *slot = true;
            }
        }
    }

    pub fn mark_all_initialized(&mut self) {
        self.initialized.fill(true);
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
    let (hal_id, hal_format, w, h, is_depth, is_rt) = {
        let entry = textures
            .get(&tex_id)
            .ok_or_else(|| GpuError::Validation("unknown texture id".into()))?;
        if entry.is_initialized(mip, layer) {
            return Ok(());
        }
        let (mw, mh) = mip_extent(entry.desc.width, entry.desc.height, mip);
        (
            entry.hal_id,
            entry.hal_format,
            mw,
            mh,
            entry.desc.format.is_depth_stencil(),
            entry.desc.usage.contains(GpuTextureUsage::RENDER_ATTACHMENT),
        )
    };
    if is_depth {
        if is_rt {
            let frame_id = session.next_frame_id();
            session.writer.frame_begin(frame_id, FrameMeta::default());
            session.writer.pass(Pass {
                depth: hal_id,
                load: [
                    pass_load::DONT_CARE,
                    pass_load::DONT_CARE,
                    pass_load::DONT_CARE,
                    pass_load::DONT_CARE,
                    pass_load::CLEAR,
                ],
                stencil_load: pass_stencil_load::CLEAR,
                clear_depth: 1.0,
                clear_stencil: 0,
                viewport: [0.0, 0.0, w as f32, h as f32],
                dpi: 1.0,
                ..Default::default()
            });
            session.writer.frame_end(hal_id, target::TEXTURE);
            session.wait_frame(frame_id)?;
        }
    } else {
        let zeros = zero_subresource_bytes(hal_format, w, h)?;
        session.update_texture(hal_id, mip as u16, [0, 0, w, h], layer, &zeros);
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
    pub tex_to_mark: Vec<(GpuTextureId, u32, u32)>,
    pub canvases_used: Vec<GpuSurfaceId>,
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
    if color_attachments.len() > limits.max_color_attachments as usize {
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
    let (mut tex_to_mark, mut canvases_used) = (Vec::new(), Vec::new());

    for (i, att) in color_attachments.iter().enumerate() {
        let (hal_id, mip, layer, w, h) = resolve_render_target(surfaces, textures, att.target)?;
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
            GpuRenderTarget::Texture { texture, mip_level, array_layer } => {
                tex_to_mark.push((texture, mip_level, array_layer));
            }
            GpuRenderTarget::Canvas(sid) => canvases_used.push(sid),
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
                tex_to_mark.push((texture, mip_level, array_layer));
                (id, w, h)
            }
        };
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
    pass.viewport = [0.0, 0.0, target_w as f32, target_h as f32];

    Ok(PreparedPassDesc {
        pass,
        primary_target,
        tex_to_mark,
        canvases_used,
    })
}
