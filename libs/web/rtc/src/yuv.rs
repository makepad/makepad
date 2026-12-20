//! Pure-Rust safe NV12 / I420 / YUY2 pixel format conversion helpers and a
//! bounded 4-slot frame buffer pool (`FramePool`) with automatic `FrameLease` recycling.

use makepad_web_types::media::{
    FrameLease, FrameRelease, VideoColorSpace, VideoFrameBacking, VideoFrameSurface,
    VideoPixelLayout,
};
use makepad_lock_free::Slot;
use std::sync::Arc;

pub const FRAME_POOL_SLOTS: usize = 4;

/// Returns tightly packed NV12 byte length (`w * h * 3 / 2`) for non-zero even dimensions.
pub fn nv12_byte_len(width: u32, height: u32) -> Option<usize> {
    if width == 0 || height == 0 || width % 2 != 0 || height % 2 != 0 {
        return None;
    }
    let y = usize::try_from(width).ok()?.checked_mul(usize::try_from(height).ok()?)?;
    y.checked_add(y / 2)
}

/// Allocates a tightly packed NV12 frame filled with limited-range video black (Y=16, U=128, V=128).
pub fn black_nv12(width: u32, height: u32) -> Option<Vec<u8>> {
    let total = nv12_byte_len(width, height)?;
    let y_len = (width as usize).checked_mul(height as usize)?;
    let mut buf = vec![128u8; total];
    buf[..y_len].fill(16);
    Some(buf)
}

/// Generates a deterministic moving NV12 test pattern (bright gradient + moving luma bar).
pub fn synthetic_nv12(width: u32, height: u32, frame_idx: u32) -> Option<Vec<u8>> {
    let total = nv12_byte_len(width, height)?;
    let w = width as usize;
    let h = height as usize;
    let y_len = w * h;
    let mut buf = vec![128u8; total];
    let shift = (frame_idx as usize * 7) % w.max(1);
    for row in 0..h {
        let base = row * w;
        for col in 0..w {
            let x = (col + shift) % w;
            let bar = if x < w / 3 { 210u8 } else if x < (2 * w) / 3 { 135u8 } else { 64u8 };
            let grad = ((row * 40) / h.max(1)) as u8;
            buf[base + col] = bar.saturating_add(grad).min(235);
        }
    }
    // Interleaved UV chroma plane (distinct non-neutral color bands).
    let uv = &mut buf[y_len..];
    for row in 0..(h / 2) {
        let base = row * w;
        for pair in 0..(w / 2) {
            uv[base + pair * 2] = 96u8.wrapping_add((frame_idx.wrapping_mul(3)) as u8 & 0x3f);
            uv[base + pair * 2 + 1] = 160u8.wrapping_sub((frame_idx.wrapping_mul(2)) as u8 & 0x3f);
        }
    }
    Some(buf)
}

/// The size a picture is sent at when it is scaled down by `scale`: even, and not too small to encode.
pub(crate) fn scaled_size(width: u32, height: u32, scale: f64) -> (u32, u32) {
    let side = |n: u32| ((f64::from(n) / scale.max(1.0)) as u32 & !1).max(16).min(n & !1);
    (side(width), side(height))
}

/// Scales tightly packed NV12 down. Each pixel is the mean of those it covers.
pub(crate) fn shrink_nv12(nv12: &[u8], (w, h): (u32, u32), (to_w, to_h): (u32, u32)) -> Option<Vec<u8>> {
    let total = nv12_byte_len(to_w, to_h)?;
    if nv12.len() < nv12_byte_len(w, h)? || to_w > w || to_h > h { return None; }
    let (w, h, to_w, to_h) = (w as usize, h as usize, to_w as usize, to_h as usize);
    let mut out = Vec::with_capacity(total);
    // Luma has one value per pixel, chroma two for every two.
    for (plane, rows, to_rows, step) in [(&nv12[..w * h], h, to_h, 1), (&nv12[w * h..], h / 2, to_h / 2, 2)] {
        let (columns, to_columns) = (w / step, to_w / step);
        let mut sums = vec![0u32; to_w];
        for y in 0..to_rows {
            let lines = y * rows / to_rows..((y + 1) * rows / to_rows).max(y * rows / to_rows + 1);
            sums.fill(0);
            for line in lines.clone() {
                let line = &plane[line * w..][..w];
                for x in 0..to_columns {
                    let cells = &line[x * columns / to_columns * step..((x + 1) * columns / to_columns) * step];
                    for cell in cells.chunks_exact(step) {
                        for (sum, v) in sums[x * step..].iter_mut().zip(cell) { *sum += u32::from(*v); }
                    }
                }
            }
            for x in 0..to_columns {
                let n = (((x + 1) * columns / to_columns - x * columns / to_columns) * lines.len()) as u32;
                out.extend(sums[x * step..][..step].iter().map(|sum| ((sum + n / 2) / n) as u8));
            }
        }
    }
    Some(out)
}

// Dimensions have already passed nv12_byte_len. Validate each plane before
// changing the output. The last row need not include its padding.
fn plane_rows(data: &[u8], stride: usize, width: usize, height: usize) -> Option<impl Iterator<Item = &[u8]>> {
    if stride < width {
        return None;
    }
    let end = stride.checked_mul(height - 1)?.checked_add(width)?;
    Some(data.get(..end)?.chunks(stride).map(move |row| &row[..width]))
}

/// Packs strided NV12 (separate Y and interleaved UV planes) into tightly packed NV12.
pub fn pack_nv12_strided(
    y_plane: &[u8],
    y_stride: usize,
    uv_plane: &[u8],
    uv_stride: usize,
    width: u32,
    height: u32,
    out: &mut Vec<u8>,
) -> bool {
    let Some(total) = nv12_byte_len(width, height) else { return false; };
    let (w, h) = (width as usize, height as usize);
    let Some(y) = plane_rows(y_plane, y_stride, w, h) else { return false; };
    let Some(uv) = plane_rows(uv_plane, uv_stride, w, h / 2) else { return false; };
    out.clear();
    out.reserve(total);
    for row in y.chain(uv) {
        out.extend_from_slice(row);
    }
    true
}

/// Converts planar I420 (Y, U, V) into tightly packed NV12.
#[allow(clippy::too_many_arguments)]
pub fn i420_to_nv12(
    y_plane: &[u8],
    y_stride: usize,
    u_plane: &[u8],
    u_stride: usize,
    v_plane: &[u8],
    v_stride: usize,
    width: u32,
    height: u32,
    out: &mut Vec<u8>,
) -> bool {
    let Some(total) = nv12_byte_len(width, height) else { return false; };
    let (w, h) = (width as usize, height as usize);
    let (cw, ch) = (w / 2, h / 2);
    let Some(y) = plane_rows(y_plane, y_stride, w, h) else { return false; };
    let Some(u) = plane_rows(u_plane, u_stride, cw, ch) else { return false; };
    let Some(v) = plane_rows(v_plane, v_stride, cw, ch) else { return false; };
    out.clear();
    out.reserve(total);
    for row in y {
        out.extend_from_slice(row);
    }
    for (u_row, v_row) in u.zip(v) {
        for (&u, &v) in u_row.iter().zip(v_row) {
            out.push(u);
            out.push(v);
        }
    }
    true
}

/// Converts packed YUY2 (Y0 U Y1 V) into tightly packed NV12 by vertical 2:1 chroma averaging.
pub fn yuy2_to_nv12(
    yuy2: &[u8],
    stride: usize,
    width: u32,
    height: u32,
    out: &mut Vec<u8>,
) -> bool {
    let Some(total) = nv12_byte_len(width, height) else { return false; };
    let (w, h) = (width as usize, height as usize);
    let Some(mut rows) = plane_rows(yuy2, stride, w * 2, h) else { return false; };
    out.clear();
    out.resize(total, 0);
    let (y_dst, uv_dst) = out.split_at_mut(w * h);
    // Each two-pixel group has alternating U and V in the odd bytes.
    for (pair, uv) in y_dst.chunks_exact_mut(w * 2).zip(uv_dst.chunks_exact_mut(w)) {
        let (Some(top), Some(bottom)) = (rows.next(), rows.next()) else { return false; };
        let (y0, y1) = pair.split_at_mut(w);
        for x in 0..w {
            y0[x] = top[x * 2];
            y1[x] = bottom[x * 2];
            let sum = u16::from(top[x * 2 + 1]) + u16::from(bottom[x * 2 + 1]);
            uv[x] = ((sum + 1) / 2) as u8;
        }
    }
    true
}

/// Bounded 4-slot reusable byte buffer pool for steady-state zero-alloc NV12 capture & decode.
/// A spare that another thread is just taking or giving back is passed over.
pub struct FramePool {
    /// An empty place holds a buffer without memory.
    spares: [Slot<Vec<u8>>; FRAME_POOL_SLOTS],
}

impl FramePool {
    pub fn new() -> Arc<Self> {
        Arc::new(Self { spares: std::array::from_fn(|_| Slot::new(Some(Vec::new()))) })
    }

    pub fn take(&self, capacity: usize) -> Vec<u8> {
        let spare = self.spares.iter().find_map(|s| s.with(std::mem::take).filter(|buf| buf.capacity() != 0));
        let mut buf = spare.unwrap_or_default();
        buf.reserve(capacity);
        buf
    }

    pub fn recycle(&self, mut buf: Vec<u8>) {
        buf.clear();
        for spare in &self.spares {
            spare.with(|place| if place.capacity() == 0 { std::mem::swap(place, &mut buf); });
            if buf.capacity() == 0 { return; }
        }
    }

    pub fn spare_count(&self) -> usize {
        self.spares.iter().filter(|s| s.with(|buf| buf.capacity() != 0) == Some(true)).count()
    }
}

struct PooledNv12Release {
    pool: Arc<FramePool>,
    buf: Option<Arc<Vec<u8>>>,
}

impl Drop for PooledNv12Release {
    fn drop(&mut self) {
        if let Some(Ok(buf)) = self.buf.take().map(Arc::try_unwrap) {
            self.pool.recycle(buf);
        }
    }
}

impl FrameRelease for PooledNv12Release {}

/// Wraps tightly packed CPU NV12 bytes into a `VideoFrameSurface`, optionally bound to a `FramePool`.
pub fn make_cpu_nv12_surface(
    frame_id: u64,
    pts_ns: i64,
    width: u32,
    height: u32,
    nv12: Vec<u8>,
    pool: Option<Arc<FramePool>>,
) -> VideoFrameSurface {
    let arc = Arc::new(nv12);
    let lease = pool.map(|p| {
        FrameLease::new(Arc::new(PooledNv12Release {
            pool: p,
            buf: Some(Arc::clone(&arc)),
        }))
    });
    VideoFrameSurface {
        frame_id,
        pts_ns,
        duration_ns: 33_333_333,
        width,
        height,
        orientation: Default::default(),
        layout: VideoPixelLayout::CpuNv12,
        color: VideoColorSpace::guess(width, height),
        backing: VideoFrameBacking::CpuBytes(arc),
        lease,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn yuv_conversions_and_pool_recycle() {
        let w = 4u32;
        let h = 4u32;
        let y = [100u8; 16];
        let u = [80u8; 4];
        let v = [180u8; 4];
        let mut out = Vec::new();
        assert!(i420_to_nv12(&y, 4, &u, 2, &v, 2, w, h, &mut out));
        assert_eq!(out.len(), 24);
        assert!(out[..16].iter().all(|&b| b == 100));
        assert_eq!(&out[16..20], &[80, 180, 80, 180]);

        let mut yuy2 = Vec::new();
        for _ in 0..8 {
            yuy2.extend_from_slice(&[50, 90, 60, 170]);
        }
        assert!(yuy2_to_nv12(&yuy2, 8, w, h, &mut out));
        assert_eq!(out[0], 50);
        assert_eq!(out[1], 60);
        assert_eq!(out[16], 90);
        assert_eq!(out[17], 170);

        let pool = FramePool::new();
        let buf = pool.take(24);
        let surf = make_cpu_nv12_surface(1, 0, w, h, buf, Some(Arc::clone(&pool)));
        assert_eq!(pool.spare_count(), 0);
        drop(surf);
        assert_eq!(pool.spare_count(), 1);
    }

    #[test]
    fn padded_planes_need_only_the_visible_bytes_of_the_last_row() {
        let mut out = Vec::new();
        let yuy2 = [1, 21, 2, 40, 0, 3, 22, 4, 46, 0, 5, 250, 6, 90, 0, 7, 255, 8, 90];
        let packed = [1, 2, 3, 4, 5, 6, 7, 8, 22, 43, 253, 90];
        assert!(yuy2_to_nv12(&yuy2, 5, 2, 4, &mut out));
        assert_eq!(out, packed);
        let y = [1, 2, 0, 3, 4, 0, 5, 6, 0, 7, 8];
        assert!(i420_to_nv12(&y, 3, &[22, 0, 253], 2, &[43, 90], 1, 2, 4, &mut out));
        assert_eq!(out, packed);
        assert!(pack_nv12_strided(&y, 3, &[22, 43, 0, 253, 90], 3, 2, 4, &mut out));
        assert_eq!(out, packed);
        assert!(!pack_nv12_strided(&y, 3, &[22, 43, 0, 253], 3, 2, 4, &mut out));
        assert!(!i420_to_nv12(&y, 3, &[22, 253], 2, &[43, 90], 1, 2, 4, &mut out));
        assert!(!yuy2_to_nv12(&yuy2[..18], 5, 2, 4, &mut out));
        assert_eq!(out, packed);
    }

    #[test]
    fn pictures_shrink_to_the_mean_of_what_each_pixel_covers() {
        assert_eq!([1.0, 0.5, 2.0, 3.0, 100.0].map(|scale| scaled_size(640, 360, scale)), [(640, 360), (640, 360), (320, 180), (212, 120), (16, 16)]);
        assert_eq!(scaled_size(8, 9, 2.0), (8, 8), "never larger than it was");
        // Luma by its column, chroma by its row.
        let (w, h) = (8usize, 4usize);
        let mut nv12: Vec<u8> = (0..w * h).map(|i| (i % w * 10) as u8).collect();
        nv12.extend((0..w * h / 2).map(|i| (i / w * 100 + i % 2) as u8));
        let half = shrink_nv12(&nv12, (8, 4), (4, 2)).unwrap();
        assert_eq!(half, [5, 25, 45, 65, 5, 25, 45, 65, 50, 51, 50, 51]);
        assert_eq!(shrink_nv12(&nv12, (8, 4), (8, 4)).as_ref(), Some(&nv12));
        assert_eq!(shrink_nv12(&nv12, (8, 4), (6, 4)).unwrap()[..6], [0, 10, 25, 40, 50, 65]);
        assert!(shrink_nv12(&nv12, (8, 4), (16, 4)).is_none() && shrink_nv12(&nv12[1..], (8, 4), (4, 2)).is_none());
    }
}
