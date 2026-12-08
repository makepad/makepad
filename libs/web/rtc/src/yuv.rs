//! Pure-Rust safe NV12 / I420 / YUY2 pixel format conversion helpers and a
//! bounded 4-slot frame buffer pool (`FramePool`) with automatic `FrameLease` recycling.

use makepad_web_types::media::{
    FrameLease, FrameRelease, VideoColorSpace, VideoFrameBacking, VideoFrameSurface,
    VideoPixelLayout,
};
use std::sync::{Arc, Mutex};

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
    if y_stride < w || uv_stride < w {
        return false;
    }
    let Some(y_needed) = y_stride.checked_mul(h.saturating_sub(1)).and_then(|v| v.checked_add(w)) else { return false; };
    let Some(uv_needed) = uv_stride.checked_mul((h / 2).saturating_sub(1)).and_then(|v| v.checked_add(w)) else { return false; };
    if y_plane.len() < y_needed || uv_plane.len() < uv_needed {
        return false;
    }
    out.clear();
    out.reserve(total);
    for row in 0..h {
        let start = row * y_stride;
        out.extend_from_slice(&y_plane[start..start + w]);
    }
    for row in 0..(h / 2) {
        let start = row * uv_stride;
        out.extend_from_slice(&uv_plane[start..start + w]);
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
    if y_stride < w || u_stride < cw || v_stride < cw {
        return false;
    }
    if y_plane.len() < y_stride * (h - 1) + w
        || u_plane.len() < u_stride * (ch - 1) + cw
        || v_plane.len() < v_stride * (ch - 1) + cw
    {
        return false;
    }
    out.clear();
    out.reserve(total);
    for row in 0..h {
        let start = row * y_stride;
        out.extend_from_slice(&y_plane[start..start + w]);
    }
    for row in 0..ch {
        let u_row = &u_plane[row * u_stride..row * u_stride + cw];
        let v_row = &v_plane[row * v_stride..row * v_stride + cw];
        for i in 0..cw {
            out.push(u_row[i]);
            out.push(v_row[i]);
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
    let row_bytes = w * 2;
    if stride < row_bytes || yuy2.len() < stride * (h - 1) + row_bytes {
        return false;
    }
    out.clear();
    out.resize(total, 0);
    let (y_dst, uv_dst) = out.split_at_mut(w * h);
    for row in 0..h {
        let src = &yuy2[row * stride..row * stride + row_bytes];
        let dst = &mut y_dst[row * w..(row + 1) * w];
        for pair in 0..(w / 2) {
            dst[pair * 2] = src[pair * 4];
            dst[pair * 2 + 1] = src[pair * 4 + 2];
        }
    }
    for row in 0..(h / 2) {
        let r0 = &yuy2[(row * 2) * stride..(row * 2) * stride + row_bytes];
        let r1 = &yuy2[(row * 2 + 1) * stride..(row * 2 + 1) * stride + row_bytes];
        let dst = &mut uv_dst[row * w..(row + 1) * w];
        for pair in 0..(w / 2) {
            let u = ((u16::from(r0[pair * 4 + 1]) + u16::from(r1[pair * 4 + 1]) + 1) / 2) as u8;
            let v = ((u16::from(r0[pair * 4 + 3]) + u16::from(r1[pair * 4 + 3]) + 1) / 2) as u8;
            dst[pair * 2] = u;
            dst[pair * 2 + 1] = v;
        }
    }
    true
}

/// Bounded 4-slot reusable byte buffer pool for steady-state zero-alloc NV12 capture & decode.
#[derive(Default)]
pub struct FramePool {
    spares: Mutex<Vec<Vec<u8>>>,
}

impl FramePool {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            spares: Mutex::new(Vec::with_capacity(FRAME_POOL_SLOTS)),
        })
    }

    pub fn take(&self, capacity: usize) -> Vec<u8> {
        let mut guard = self.spares.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(mut buf) = guard.pop() {
            buf.clear();
            if buf.capacity() < capacity {
                buf.reserve(capacity - buf.capacity());
            }
            buf
        } else {
            Vec::with_capacity(capacity)
        }
    }

    pub fn recycle(&self, mut buf: Vec<u8>) {
        if buf.capacity() == 0 {
            return;
        }
        let mut guard = self.spares.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() < FRAME_POOL_SLOTS {
            buf.clear();
            guard.push(buf);
        }
    }

    pub fn spare_count(&self) -> usize {
        self.spares.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}

struct PooledNv12Release {
    pool: Arc<FramePool>,
    buf: Mutex<Option<Arc<Vec<u8>>>>,
}

impl Drop for PooledNv12Release {
    fn drop(&mut self) {
        let maybe = self.buf.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(arc) = maybe {
            if let Ok(vec) = Arc::try_unwrap(arc) {
                self.pool.recycle(vec);
            }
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
            buf: Mutex::new(Some(Arc::clone(&arc))),
        }))
    });
    VideoFrameSurface {
        frame_id,
        pts_ns,
        duration_ns: 33_333_333,
        width,
        height,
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
}
