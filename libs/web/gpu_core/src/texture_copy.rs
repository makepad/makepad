#![forbid(unsafe_code)]

//! Texture readback and `copyTextureToBuffer`: the WebGPU copy validation (the source
//! subresource and region, the aspect, block alignment, and the buffer's linear layout, in
//! checked arithmetic, before anything is read or allocated), then the read-back rows placed
//! at the layout's pitches.

use makepad_hal::types::{format as hal_fmt, readback, usage as hal_usage, TextureCopyParams};
use makepad_web_types::{
    GpuBufferId, GpuDevice, GpuError, GpuTextureAspect, GpuTextureDimension, GpuTextureFormat, GpuTextureId,
    ReadbackTarget,
};

use crate::hal_session::HalSession;
use crate::texture::{mip_extent, TextureEntry};
use crate::HalGpuDevice;

fn invalid<T>(msg: impl Into<String>) -> Result<T, GpuError> {
    Err(GpuError::Validation(msg.into()))
}

/// The slices of mip `mip` of `desc`: a 3D texture's depth shrinks with its mips, an array
/// keeps its layers.
pub fn mip_slices(t: &TextureEntry, mip: u32) -> u32 {
    let d = t.desc.depth_or_array_layers.max(1);
    if t.desc.dimension == GpuTextureDimension::D3 { (d >> mip).max(1) } else { d }
}

/// Checks that `rect` of subresource `(mip, slice)` of `t` exists, before it is initialised
/// or read.
pub fn check_readback(t: &TextureEntry, mip: u32, slice: u32, rect: [u32; 4]) -> Result<(), GpuError> {
    let (mw, mh) = mip_extent(t.desc.width, t.desc.height, mip);
    if mip >= t.desc.mip_level_count.max(1)
        || slice >= mip_slices(t, mip)
        || rect[2] == 0
        || rect[3] == 0
        || rect[0].checked_add(rect[2]).is_none_or(|x| x > mw)
        || rect[1].checked_add(rect[3]).is_none_or(|y| y > mh)
    {
        return invalid("readback rect out of bounds");
    }
    Ok(())
}

/// Reads `rect` of subresource `(mip, slice)` of `t` back: the HAL reads mip 0 of slice 0, so
/// another subresource is first copied into a temporary single-level texture (a 3D texture's
/// slice is its depth, not an array layer). Returns the HAL readback status and the tightly
/// packed rows.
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
    let volume = t.desc.dimension == GpuTextureDimension::D3;
    let (status, mut bytes) = if mip == 0 && slice == 0 && !volume {
        session.readback_texture(t.hal_id, rect)?
    } else {
        let (layer, z) = if volume { (0, slice) } else { (slice, 0) };
        let usage = hal_usage::SAMPLED | if t.desc.format.is_depth_stencil() { hal_usage::RENDER_TARGET } else { 0 };
        let tmp = session.create_texture(usage, t.hal_format, rect[2], rect[3], 1, 1);
        session.copy_texture(t.hal_id, tmp, TextureCopyParams {
            src_mip: mip, src_layer: layer, src_origin: [rect[0], rect[1], z],
            dst_mip: 0, dst_layer: 0, dst_origin: [0; 3],
            extent: [rect[2], rect[3], 1],
        });
        let out = session.readback_texture(tmp, [0, 0, rect[2], rect[3]]);
        session.destroy_texture(tmp);
        out?
    };
    // HAL returns 8-bit colour as RGBA8; a BGRA texture's copy keeps its own texel order.
    if status == readback::OK && t.hal_format == hal_fmt::BGRA8 {
        bytes.chunks_exact_mut(4).for_each(|px| px.swap(0, 2));
    }
    Ok((status, bytes))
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

/// Texel block side and bytes of a format the copy reads, or why it cannot be copied.
fn copy_block(format: GpuTextureFormat, hal_format: u32, aspect: GpuTextureAspect) -> Result<(u32, u32), GpuError> {
    if format.is_depth_stencil() {
        let single = match aspect {
            GpuTextureAspect::DepthOnly => format.has_depth() && format != GpuTextureFormat::Depth24Plus
                && format != GpuTextureFormat::Depth24PlusStencil8,
            GpuTextureAspect::StencilOnly => format.has_stencil(),
            GpuTextureAspect::All => !(format.has_depth() && format.has_stencil()) && format != GpuTextureFormat::Depth24Plus,
        };
        if !single {
            return invalid(format!("{format:?} cannot be copied to a buffer with aspect {aspect:?}"));
        }
        return Err(GpuError::Unsupported(format!("copying {format:?} to a buffer: the HAL reads back no depth or stencil")));
    }
    if aspect != GpuTextureAspect::All {
        return invalid(format!("{format:?} has no {aspect:?} aspect"));
    }
    if hal_fmt::is_block(hal_format) {
        return Err(GpuError::Unsupported(format!("copying {format:?} to a buffer: the HAL reads back no block formats")));
    }
    match format.bytes_per_pixel() {
        Some(b) => Ok((1, b)),
        None => Err(GpuError::Unsupported(format!("copying {format:?} to a buffer"))),
    }
}

impl HalGpuDevice {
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
        if t.desc.sample_count > 1 {
            return invalid("a multisampled texture cannot be copied to a buffer");
        }
        if mip >= t.desc.mip_level_count.max(1) {
            return invalid("copy mip level out of range");
        }
        let (mw, mh) = mip_extent(t.desc.width, t.desc.height, mip);
        let fits = |o: u32, e: u32, size: u32| o.checked_add(e).is_some_and(|end| end <= size);
        if !fits(origin[0], extent[0], mw) || !fits(origin[1], extent[1], mh) || !fits(origin[2], extent[2], mip_slices(t, mip)) {
            return invalid("copy region exceeds the texture subresource");
        }
        let t_format = t.desc.format;
        let (block, block_bytes) = copy_block(t_format, t.hal_format, aspect)?;
        if offset % u64::from(block_bytes) != 0 {
            return invalid("buffer offset must be a multiple of the texel block size");
        }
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
            let image = self.readback_texture(target, [origin[0], origin[1], extent[0], extent[1]])?;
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
}
