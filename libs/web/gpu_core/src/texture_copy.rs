#![forbid(unsafe_code)]

//! Texture readback and `copyTextureToBuffer`: the WebGPU copy validation (the source
//! subresource and region, the aspect, block alignment, and the buffer's linear layout, in
//! checked arithmetic, before anything is read or allocated), then the read-back rows placed
//! at the layout's pitches.

use makepad_hal::types::{format as hal_fmt, readback, usage as hal_usage, TextureCopyParams};
use makepad_web_types::{
    GpuBufferId, GpuDepthStencilAttachment, GpuDevice, GpuError, GpuLoadOp, GpuRenderPassCmd, GpuRenderTarget, GpuStoreOp,
    GpuTexDataLayout, GpuTextureAspect, GpuTextureCopyEndpoint, GpuTextureCopyOp, GpuTextureFormat,
    GpuTextureId, GpuTextureUsage, GpuTextureWriteDst, ReadbackTarget,
};

use crate::hal_session::HalSession;
use crate::texture::{
    copy_texture_to_texture_checked, ensure_texture_subresource_initialized, mip_extent,
    zero_subresource_bytes, TextureEntry,
};
use crate::HalGpuDevice;

fn invalid<T>(msg: impl Into<String>) -> Result<T, GpuError> {
    Err(GpuError::Validation(msg.into()))
}

/// Checks that `rect` of subresource `(mip, slice)` of `t` exists, before it is initialised
/// or read.
pub fn check_readback(t: &TextureEntry, mip: u32, slice: u32, rect: [u32; 4]) -> Result<(), GpuError> {
    if rect[2] == 0 || rect[3] == 0 {
        return invalid("readback rect is empty");
    }
    t.check_region(mip, [rect[0], rect[1], slice], [rect[2], rect[3], 1])
}

/// Reads `rect` of subresource `(mip, slice)` of `t` back: the HAL reads mip 0 of slice 0, so
/// another subresource is first copied into a temporary single-level texture (a 3D texture's
/// slice is its depth, not an array layer). Returns the HAL readback status and the tightly
/// packed rows, whose texels are the texture's own whether that is `OK` or `NATIVE`.
pub fn readback_subresource(
    session: &mut HalSession,
    t: &TextureEntry,
    mip: u32,
    slice: u32,
    rect: [u32; 4],
) -> Result<(u32, Vec<u8>), GpuError> {
    check_readback(t, mip, slice, rect)?;
    // HAL reads back a 2D texture's first subresource; any other goes through a copy (a
    // volume's slices by their depth).
    let sub = t.hal_slice(mip, slice)?;
    let (status, bytes) = if sub.mip == 0 && sub.slice == 0 && !sub.volume {
        session.readback_texture(sub.id, rect)?
    } else {
        if session.is_agx() { return Err(crate::agx::no_levels()); }
        let (layer, z) = sub.layer_z();
        let usage = hal_usage::SAMPLED | if t.desc.format.is_depth_stencil() { hal_usage::RENDER_TARGET } else { 0 };
        let tmp = session.create_texture(usage, t.hal_format, rect[2], rect[3], 1, 1);
        session.copy_texture(sub.id, tmp, TextureCopyParams {
            src_mip: sub.mip, src_layer: layer, src_origin: [rect[0], rect[1], z],
            dst_mip: 0, dst_layer: 0, dst_origin: [0; 3],
            extent: [rect[2], rect[3], 1],
        });
        let out = session.readback_texture(tmp, [0, 0, rect[2], rect[3]]);
        session.destroy_texture(tmp);
        out?
    };
    Ok((status, own_texels(t.hal_format, status, bytes)))
}

/// A HAL readback's rows in the texels of `format`. `OK` rows are RGBA8, whatever 8-bit colour
/// the texture holds: a BGRA texel takes its own order back, and R8 and RG8, which AGX alone
/// widens, their one or two bytes. `NATIVE` rows are the texture's own already.
fn own_texels(format: u32, status: u32, mut bytes: Vec<u8>) -> Vec<u8> {
    if status != readback::OK { return bytes; }
    match format {
        hal_fmt::BGRA8 | hal_fmt::BGRA8_SRGB => bytes.chunks_exact_mut(4).for_each(|px| px.swap(0, 2)),
        hal_fmt::R8 => extract_plane(&mut bytes, 4, 0, 1),
        hal_fmt::RG8 => extract_plane(&mut bytes, 4, 0, 2),
        _ => {}
    }
    bytes
}

/// The HAL can only generate mips within an image. For a volume stored as
/// separate arrays, box-filter each slice from the preceding level. Partition
/// odd extents without losing the last texel. At most three samples per axis
/// contribute to a sum, with scratch storage proportional to one slice.
pub(crate) fn generate_slice_mips(session: &mut HalSession, t: &TextureEntry) -> Result<(), GpuError> {
    let channels = match t.desc.format {
        GpuTextureFormat::R8Unorm => 1,
        GpuTextureFormat::Rg8Unorm => 2,
        GpuTextureFormat::Rgba8Unorm | GpuTextureFormat::Bgra8Unorm => 4,
        _ => return Err(GpuError::Unsupported("volume mipmap format".into())),
    };
    let span = |i: u32, n: u32, size: u32| i * size / n..(i + 1) * size / n;
    for mip in 1..t.desc.mip_level_count {
        let (w, h) = mip_extent(t.desc.width, t.desc.height, mip - 1);
        let (nw, nh) = mip_extent(w, h, 1);
        let (depth, nd) = (t.mip_slices(mip - 1), t.mip_slices(mip));
        let mut sums = vec![0u16; nw as usize * nh as usize * channels];
        let mut pixels = vec![0; sums.len()];
        for z in 0..nd {
            sums.fill(0);
            let slices = span(z, nd, depth);
            for src in slices.clone() {
                let (status, data) = readback_subresource(session, t, mip - 1, src, [0, 0, w, h])?;
                if !matches!(status, readback::OK | readback::NATIVE) || data.len() != w as usize * h as usize * channels {
                    return invalid("volume mipmap source read failed");
                }
                for y in 0..nh {
                    let rows = span(y, nh, h);
                    for x in 0..nw {
                        let cols = span(x, nw, w);
                        let dst = (y * nw + x) as usize * channels;
                        for sy in rows.clone() {
                            for sx in cols.clone() {
                                let from = (sy * w + sx) as usize * channels;
                                for c in 0..channels { sums[dst + c] += u16::from(data[from + c]); }
                            }
                        }
                        if src + 1 == slices.end {
                            let n = (slices.len() * rows.len() * cols.len()) as u16;
                            for c in 0..channels { pixels[dst + c] = ((sums[dst + c] + n / 2) / n) as u8; }
                        }
                    }
                }
            }
            let sub = t.hal_slice(mip, z)?;
            session.update_subresource(sub.id, false, sub.mip, [0, 0, nw, nh], sub.slice, &pixels);
        }
    }
    Ok(())
}

/// A validated linear layout of `layers` images in a buffer: rows of `row_bytes` (one row of
/// blocks) `bpr` apart, images `image_stride` apart, spanning `span` bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LinearLayout {
    pub row_bytes: u64,
    pub rows: u32,
    pub layers: u32,
    pub bpr: u64,
    pub image_stride: u64,
    pub span: u64,
}

/// WebGPU's linear texture data validation for a copy between a texture and a buffer:
/// `extent` texels of a format with `block` x `block` texel blocks of `block_bytes`. A copied
/// row pitch is a multiple of 256; it is required with more than one row, a rows-per-image
/// with more than one image, and covers a row (an image). The span is checked arithmetic.
pub fn linear_layout(
    extent: [u32; 3],
    block: u32,
    block_bytes: u32,
    bytes_per_row: Option<u32>,
    rows_per_image: Option<u32>,
) -> Result<LinearLayout, GpuError> {
    let [w, h, layers] = extent;
    let rows = h.div_ceil(block);
    let row_bytes = u64::from(w.div_ceil(block)) * u64::from(block_bytes);
    if bytes_per_row.is_some_and(|b| b % 256 != 0) {
        return invalid("bytesPerRow must be a multiple of 256");
    }
    if bytes_per_row.is_none() && (rows > 1 || layers > 1) {
        return invalid("bytesPerRow is required to copy more than one row");
    }
    if rows_per_image.is_none() && layers > 1 {
        return invalid("rowsPerImage is required to copy more than one image");
    }
    let bpr = bytes_per_row.map_or(row_bytes, u64::from);
    if bpr < row_bytes && rows > 0 && layers > 0 {
        return invalid(format!("bytesPerRow {bpr} is less than a row of {row_bytes} bytes"));
    }
    let rpi = rows_per_image.unwrap_or(rows);
    if rpi < rows {
        return invalid(format!("rowsPerImage {rpi} is less than the copy's {rows} rows"));
    }
    let image_stride = bpr.checked_mul(u64::from(rpi));
    let span = if rows == 0 || layers == 0 || w == 0 {
        Some(0)
    } else {
        image_stride
            .and_then(|s| s.checked_mul(u64::from(layers - 1)))
            .and_then(|s| bpr.checked_mul(u64::from(rows - 1)).and_then(|r| s.checked_add(r)))
            .and_then(|s| s.checked_add(row_bytes))
    };
    match (image_stride, span) {
        (Some(image_stride), Some(span)) => Ok(LinearLayout { row_bytes, rows, layers, bpr, image_stride, span }),
        _ => invalid("texture copy layout overflows"),
    }
}

/// Lays the tightly packed `images` out over `base`, the buffer's bytes of the layout's span:
/// the padding between rows and images keeps its bytes.
pub fn place_images(images: &[Vec<u8>], l: &LinearLayout, mut base: Vec<u8>) -> Vec<u8> {
    let (row, bpr, stride) = (l.row_bytes as usize, l.bpr as usize, l.image_stride as usize);
    for (z, img) in images.iter().enumerate() {
        for (y, src) in img.chunks_exact(row.max(1)).take(l.rows as usize).enumerate() {
            let at = z * stride + y * bpr;
            if let Some(dst) = base.get_mut(at..at + row) {
                dst.copy_from_slice(src);
            }
        }
    }
    base
}

/// Which way a buffer copy moves texels.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CopyDir {
    /// From the texture into a buffer (`copyTextureToBuffer`).
    Read,
    /// From a buffer or host bytes into the texture (`copyBufferToTexture`, `writeTexture`).
    Write,
}

/// Texel block side and bytes a buffer copy of `format`'s `aspect` moves, or why it cannot be
/// copied. A depth-stencil copy moves one aspect: the stencil byte, 16-bit depth, or f32 depth.
pub fn copy_block(format: GpuTextureFormat, hal_format: u32, aspect: GpuTextureAspect, dir: CopyDir) -> Result<(u32, u32), GpuError> {
    if format.is_depth_stencil() {
        // Whether the copy moves depth (else stencil), when it moves one aspect.
        let depth = match aspect {
            GpuTextureAspect::DepthOnly => format.has_depth().then_some(true),
            GpuTextureAspect::StencilOnly => format.has_stencil().then_some(false),
            GpuTextureAspect::All => (format.has_depth() != format.has_stencil()).then_some(format.has_depth()),
        };
        let bytes = match (depth, dir) {
            (Some(false), _) => 1,
            (Some(true), _) if format == GpuTextureFormat::Depth16Unorm => 2,
            (Some(true), CopyDir::Read) if matches!(format, GpuTextureFormat::Depth32Float | GpuTextureFormat::Depth32FloatStencil8) => 4,
            // WebGL uploads f32 depth into the HAL's f32 depth texels.
            (Some(true), CopyDir::Write) if hal_format == hal_fmt::DEPTH32F => 4,
            _ => return invalid(format!("the {aspect:?} aspect of {format:?} cannot be copied this way")),
        };
        if depth == Some(true) && hal_format == hal_fmt::DEPTH24_STENCIL8 {
            return Err(GpuError::Unsupported(format!("copying the depth of {format:?}: the GPU keeps it as 24-bit unorm")));
        }
        return Ok((1, bytes));
    }
    if aspect != GpuTextureAspect::All {
        return invalid(format!("{format:?} has no {aspect:?} aspect"));
    }
    if hal_fmt::is_block(hal_format) {
        return match dir {
            CopyDir::Read => Err(GpuError::Unsupported(format!("copying {format:?} to a buffer: block formats have no readback"))),
            CopyDir::Write => Ok((4, 16)),
        };
    }
    match format.bytes_per_pixel() {
        Some(b) => Ok((1, b)),
        None => Err(GpuError::Unsupported(format!("copying {format:?} to or from a buffer"))),
    }
}

/// Checks a buffer copy's texture end: one sample, the region, the aspect, and the buffer
/// offset's alignment (4 bytes for depth or stencil; host bytes pass offset 0). Returns the
/// block side and bytes.
pub fn check_buffer_copy(t: &TextureEntry, mip: u32, origin: [u32; 3], extent: [u32; 3], aspect: GpuTextureAspect, offset: u64, dir: CopyDir) -> Result<(u32, u32), GpuError> {
    if t.desc.sample_count > 1 {
        return invalid("a multisampled texture cannot be copied to or from a buffer");
    }
    t.check_region(mip, origin, extent)?;
    let (block, block_bytes) = copy_block(t.desc.format, t.hal_format, aspect, dir)?;
    let align = if t.desc.format.is_depth_stencil() { 4 } else { u64::from(block_bytes) };
    if offset % align != 0 {
        return invalid(format!("buffer offset {offset} is not a multiple of {align}"));
    }
    Ok((block, block_bytes))
}

/// Compact a readback of `stride`-byte texels to the `bytes` at `at` of each, in place.
pub(crate) fn extract_plane(data: &mut Vec<u8>, stride: usize, at: usize, bytes: usize) {
    let count = data.len() / stride;
    for i in 0..count {
        let start = i * stride + at;
        data.copy_within(start..start + bytes, i * bytes);
    }
    data.truncate(count * bytes);
}

#[test]
fn depth_stencil_readback_preserves_the_selected_plane() {
    for format in [hal_fmt::DEPTH24_STENCIL8, hal_fmt::DEPTH32F_STENCIL8] {
        let (stride, at) = hal_fmt::stencil_byte(format).unwrap();
        let mut data = vec![19; stride * 3];
        merge_stencil(format, &mut data, &[3, 0, 255]).unwrap();
        if stride == 8 {
            let mut depth = data.clone();
            extract_plane(&mut depth, stride, 0, 4);
            assert_eq!(depth, [19; 12]);
        }
        extract_plane(&mut data, stride, at, 1);
        assert_eq!(data, [3, 0, 255]);
    }
}

#[test]
fn a_readback_comes_back_in_the_textures_own_texels() {
    let rgba: Vec<u8> = (1..=8).collect();
    for (format, own) in [(hal_fmt::R8, &[1, 5][..]), (hal_fmt::RG8, &[1, 2, 5, 6]), (hal_fmt::RGBA8, &rgba),
        (hal_fmt::BGRA8, &[3, 2, 1, 4, 7, 6, 5, 8]), (hal_fmt::BGRA8_SRGB, &[3, 2, 1, 4, 7, 6, 5, 8])] {
        assert_eq!(own_texels(format, readback::OK, rgba.clone()), own, "{}", hal_fmt::name(format));
        // Eight bytes are also a whole number of narrow texels: the status alone tells them apart.
        assert_eq!(own_texels(format, readback::NATIVE, rgba.clone()), rgba, "{}", hal_fmt::name(format));
    }
}

/// Writes `stencil` (one byte per texel) into the stencil byte of `texels`, a HAL
/// depth-stencil texel array in its upload layout.
pub fn merge_stencil(hal_format: u32, texels: &mut [u8], stencil: &[u8]) -> Result<(), GpuError> {
    let Some((stride, at)) = hal_fmt::stencil_byte(hal_format) else {
        return Err(GpuError::Unsupported(format!("stencil writes into format {}", hal_fmt::name(hal_format))));
    };
    if texels.len() != stencil.len() * stride {
        return Err(GpuError::Unsupported("stencil write and texel sizes disagree".into()));
    }
    for (px, s) in texels.chunks_exact_mut(stride).zip(stencil) {
        px[at] = *s;
    }
    Ok(())
}

/// The HAL can copy a resolve but not the individual samples kept with an
/// attachment. A depth prepass with no external inputs can reproduce its
/// samples independently on another attachment.
pub(crate) struct SampleSource {
    attachment: GpuDepthStencilAttachment,
    commands: Box<[GpuRenderPassCmd]>,
    quota: crate::QuotaTracker,
    origin: String,
}

impl Drop for SampleSource {
    fn drop(&mut self) {
        self.quota.release_vram_only(&self.origin, std::mem::size_of_val(&*self.commands) as u64);
    }
}

impl HalGpuDevice {
    pub(crate) fn remember_samples(&mut self, attachment: GpuDepthStencilAttachment, commands: &[GpuRenderPassCmd]) {
        use GpuRenderPassCmd as Cmd;
        let GpuRenderTarget::Texture { texture, mip_level: 0, array_layer: 0 } = attachment.target else { return };
        let Some(t) = self.textures.get_mut(&texture) else { return };
        if t.desc.sample_count <= 1 || !t.desc.usage.contains(GpuTextureUsage::COPY_SRC)
            || !matches!(attachment.depth_load_op, Some(GpuLoadOp::Clear(_))) || attachment.depth_store_op != Some(GpuStoreOp::Store)
            || t.desc.format.has_stencil() && (!matches!(attachment.stencil_load_op, Some(GpuLoadOp::Clear(_)))
                || attachment.stencil_store_op != Some(GpuStoreOp::Store))
        {
            return;
        }
        // Never repeat a query, read a mutable buffer or image, or run a shader
        // with storage side effects. Keep the same immutable pipeline objects.
        if !commands.iter().all(|c| match c {
            Cmd::SetPipeline(id) => self.render_pipelines.get(id).is_some_and(|p| !p.desc.is_webgl && p.desc.vertex_buffers.is_empty()
                && p.layout.as_ref().is_some_and(|l| l.storage.is_empty() && l.textures.is_empty() && l.ubos.is_empty())),
            Cmd::SetBindings(b) => b.is_empty(),
            Cmd::Draw { .. } | Cmd::SetViewport { .. } | Cmd::SetScissorRect { .. } | Cmd::SetStencilReference(_) => true,
            _ => false,
        }) { return; }
        let bytes = std::mem::size_of_val(commands) as u64;
        if self.quota.reserve_vram_only(&self.origin, bytes, self.limits).is_ok() {
            t.samples = Some(std::sync::Arc::new(SampleSource {
                attachment, commands: commands.into(), quota: self.quota.clone(), origin: self.origin.clone(),
            }));
        }
    }

    /// Rebuild a complete multisample image only for a validated whole copy.
    /// No aliasing: subsequent writes to either attachment remain independent.
    fn copy_samples(&mut self, src: GpuTextureId, dst: GpuTextureId, extent: [u32; 3]) -> Result<bool, GpuError> {
        let Some(samples) = self.textures[&src].samples.clone() else { return Ok(false) };
        let s = &self.textures[&src].desc;
        let d = &self.textures[&dst].desc;
        crate::texture::check_texture_copy(&self.textures, (src, 0, [0; 3]), (dst, 0, [0; 3]), extent, false)?;
        if extent != [s.width, s.height, 1] || extent != [d.width, d.height, 1]
            || samples.commands.iter().any(|c| matches!(c, GpuRenderPassCmd::SetPipeline(id) if !self.render_pipelines.contains_key(id)))
        {
            return Ok(false);
        }
        let target = GpuRenderTarget::Texture { texture: dst, mip_level: 0, array_layer: 0 };
        let attachment = GpuDepthStencilAttachment { target, ..samples.attachment };
        self.execute_render_pass(&[], Some(&attachment), &samples.commands)?;
        if let Some(t) = self.textures.get_mut(&dst) {
            if t.desc.usage.contains(GpuTextureUsage::COPY_SRC) { t.samples = Some(samples); }
        }
        Ok(true)
    }

    /// `copyTextureToBuffer` of `extent` from `(texture, mip, origin)` into `buffer` at `offset`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn copy_texture_to_buffer(
        &mut self,
        texture: GpuTextureId,
        mip: u32,
        origin: [u32; 3],
        aspect: GpuTextureAspect,
        buffer: GpuBufferId,
        offset: u64,
        bytes_per_row: Option<u32>,
        rows_per_image: Option<u32>,
        extent: [u32; 3],
    ) -> Result<(), GpuError> {
        let t = self.textures.get(&texture).ok_or_else(|| GpuError::Validation("unknown texture".into()))?;
        let (block, block_bytes) = check_buffer_copy(t, mip, origin, extent, aspect, offset, CopyDir::Read)?;
        let t_format = t.desc.format;
        // A HAL depth-stencil texel: the copy reads its stencil byte, or its leading f32 depth.
        let plane = hal_fmt::stencil_byte(t.hal_format)
            .map(|(stride, at)| if block_bytes == 1 { (stride, at, 1) } else { (stride, 0, 4) });
        let layout = linear_layout(extent, block, block_bytes, bytes_per_row, rows_per_image)?;
        let size = self.buffers.get(&buffer).ok_or_else(|| GpuError::Validation("unknown buffer".into()))?.size;
        if offset.checked_add(layout.span).is_none_or(|end| end > size) {
            return invalid("copy layout exceeds the buffer");
        }
        if layout.span == 0 {
            return Ok(());
        }
        let mut images = Vec::new();
        for z in 0..extent[2] {
            let target = ReadbackTarget::Texture { id: texture, mip_level: mip, array_layer: origin[2] + z };
            let mut image = self.readback_texture(target, [origin[0], origin[1], extent[0], extent[1]])?;
            if let Some((stride, at, n)) = plane {
                extract_plane(&mut image, stride, at, n);
            }
            if image.len() as u64 != layout.row_bytes * u64::from(layout.rows) {
                return Err(GpuError::Unsupported(format!(
                    "texture readback of {:?} returned {} bytes, not {} rows of {}",
                    t_format, image.len(), layout.rows, layout.row_bytes
                )));
            }
            images.push(image);
        }
        let base = self.read_buffer(buffer, offset, layout.span)?;
        self.write_buffer(buffer, offset, &place_images(&images, &layout, base))
    }

    pub(crate) fn copy_texture_op(&mut self, op: GpuTextureCopyOp, allow_msaa_src: bool) -> Result<(), GpuError> {
        self.sync_lost()?;
        let buffer = |end| matches!(end, GpuTextureCopyEndpoint::Buffer { .. });
        if self.session.is_agx() && !buffer(op.src) && !buffer(op.dst) {
            for end in [op.src, op.dst] {
                let GpuTextureCopyEndpoint::Texture { texture, mip_level, .. } = end else { continue };
                if let Some(t) = self.textures.get(&texture) { crate::agx::check_copied(&t.desc, mip_level)?; }
            }
        }
        let [ew, eh, ed] = op.extent;
        match (op.src, op.dst) {
            (
                GpuTextureCopyEndpoint::Texture { texture, mip_level, origin, aspect },
                GpuTextureCopyEndpoint::Buffer { buffer, offset, bytes_per_row, rows_per_image },
            ) => self.copy_texture_to_buffer(
                texture, mip_level, origin, aspect, buffer, offset, bytes_per_row, rows_per_image, op.extent,
            ),
            (
                GpuTextureCopyEndpoint::Texture { texture: st, mip_level: sm, origin: so, aspect: sa },
                GpuTextureCopyEndpoint::Texture { texture: dt, mip_level: dm, origin: do_, aspect: da },
            ) => {
                for (tex, aspect) in [(st, sa), (dt, da)] {
                    let format = self.textures.get(&tex).map(|t| t.desc.format)
                        .ok_or_else(|| GpuError::Validation("unknown copy texture".into()))?;
                    if !format.is_whole_aspect(aspect) {
                        return Err(GpuError::Validation(format!("a texture-to-texture copy of {format:?} copies all aspects, not {aspect:?}")));
                    }
                }
                if !allow_msaa_src && sm == 0 && dm == 0 && so == [0; 3] && do_ == [0; 3] && self.copy_samples(st, dt, op.extent)? {
                    return Ok(());
                }
                copy_texture_to_texture_checked(&mut self.textures, &mut self.session, (st, sm, so), (dt, dm, do_), op.extent, allow_msaa_src)
            }
            (
                GpuTextureCopyEndpoint::Buffer { buffer, offset, bytes_per_row, rows_per_image },
                GpuTextureCopyEndpoint::Texture { texture, mip_level, origin, aspect },
            ) => {
                let t = self.textures.get(&texture).ok_or_else(|| GpuError::Validation("unknown texture id".into()))?;
                let (block, block_bytes) = check_buffer_copy(t, mip_level, origin, op.extent, aspect, offset, CopyDir::Write)?;
                let l = linear_layout(op.extent, block, block_bytes, bytes_per_row, rows_per_image)?;
                let size = self.buffers.get(&buffer).ok_or_else(|| GpuError::Validation("unknown buffer".into()))?.size;
                if offset.checked_add(l.span).is_none_or(|end| end > size) {
                    return Err(GpuError::Validation("copy layout exceeds the buffer".into()));
                }
                if l.span == 0 {
                    return Ok(());
                }
                let bytes = self.read_buffer(buffer, offset, l.span)?;
                self.write_texture(
                    GpuTextureWriteDst { texture, mip_level, origin, aspect },
                    &bytes,
                    GpuTexDataLayout {
                        offset: 0, bytes_per_row, rows_per_image,
                        width: ew, height: eh, depth_or_array_layers: ed,
                        flip_y: false, premultiply_alpha: false,
                    },
                )
            }
            (
                GpuTextureCopyEndpoint::Texture { texture, mip_level, origin, aspect },
                GpuTextureCopyEndpoint::Canvas(sid),
            ) => {
                let src = self.textures.get(&texture)
                    .ok_or_else(|| GpuError::Validation("unknown source texture".into()))?;
                let sw = self.surfaces.get_mut(&sid).ok_or_else(|| GpuError::Validation("unknown canvas".into()))?;
                src.check_region(mip_level, origin, op.extent)?;
                if aspect != GpuTextureAspect::All || src.desc.sample_count > 1 || sw.desc.antialias
                    || src.desc.format.linear() != sw.desc.format.linear()
                    || !src.desc.usage.contains(GpuTextureUsage::COPY_SRC)
                {
                    return invalid("canvas copy requires a compatible, single-sample copy source and destination");
                }
                if ew > sw.desc.width || eh > sw.desc.height || ed > 1 {
                    return invalid("copy region exceeds the canvas");
                }
                if op.extent.contains(&0) { return Ok(()); }
                let sub = src.hal_slice(mip_level, origin[2])?;
                ensure_texture_subresource_initialized(&mut self.textures, &mut self.session, texture, mip_level, origin[2])?;
                sw.begin_draw(&mut self.session, self.limits)?;
                let dst = sw.active_color_tex();
                if sw.needs_clear && (ew != sw.desc.width || eh != sw.desc.height) {
                    sw.clear_color(&mut self.session, dst)?;
                }
                let (src_layer, z) = sub.layer_z();
                self.session.copy_texture(sub.id, dst, TextureCopyParams {
                    src_mip: sub.mip, src_layer, src_origin: [origin[0], origin[1], z],
                    dst_mip: 0, dst_layer: 0, dst_origin: [0; 3], extent: op.extent,
                });
                sw.needs_clear = false;
                Ok(())
            }
            (
                GpuTextureCopyEndpoint::Canvas(sid),
                GpuTextureCopyEndpoint::Texture { texture, mip_level, origin, .. },
            ) => {
                let sw = self.surfaces.get(&sid).ok_or_else(|| GpuError::Validation("unknown canvas".into()))?;
                let (src_hal, cleared) = (sw.active_color_tex(), sw.needs_clear);
                let (canvas_w, canvas_h, canvas_format) = (sw.desc.width, sw.desc.height, sw.desc.format);
                let dst = self.textures.get(&texture)
                    .ok_or_else(|| GpuError::Validation("unknown dst texture".into()))?;
                dst.check_region(mip_level, origin, op.extent)?;
                if ew > canvas_w || eh > canvas_h || ed > 1 {
                    return Err(GpuError::Validation("copy region exceeds the canvas".into()));
                }
                if dst.desc.sample_count > 1 || dst.desc.format.linear() != canvas_format.linear() {
                    return Err(GpuError::Validation(format!(
                        "a canvas of {canvas_format:?} copies into a single-sampled texture of a copy-compatible format, not {:?}",
                        dst.desc.format
                    )));
                }
                if ew == 0 || eh == 0 || ed == 0 {
                    return Ok(());
                }
                let sub = dst.hal_slice(mip_level, origin[2])?;
                let dst_format = dst.hal_format;
                let full = origin[0] == 0 && origin[1] == 0 && (ew, eh) == mip_extent(dst.desc.width, dst.desc.height, mip_level);
                if !full {
                    ensure_texture_subresource_initialized(&mut self.textures, &mut self.session, texture, mip_level, origin[2])?;
                }
                if cleared {
                    // The canvas reads as cleared (new, presented, or its pass discarded it).
                    let zeros = zero_subresource_bytes(dst_format, ew, eh)?;
                    self.session.update_subresource(sub.id, sub.volume, sub.mip, [origin[0], origin[1], ew, eh], sub.slice, &zeros);
                } else {
                    let (dst_layer, z) = sub.layer_z();
                    self.session.copy_texture(src_hal, sub.id, TextureCopyParams {
                        src_mip: 0, src_layer: 0, src_origin: [0; 3],
                        dst_mip: sub.mip, dst_layer,
                        dst_origin: [origin[0], origin[1], z],
                        extent: [ew, eh, 1],
                    });
                }
                if let Some(t) = self.textures.get_mut(&texture) { t.mark_initialized(mip_level, origin[2]); }
                Ok(())
            }
            _ => Err(GpuError::Unsupported("unsupported copy_texture endpoint pair".into())),
        }
    }
}
