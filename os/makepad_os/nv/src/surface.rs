//! What the 3D engine renders into, and how a window shows it: `Surface3d` (a colour or depth
//! target in VRAM), the block-linear addressing depth targets use, and `SwapChain`, the two
//! buffers a window draws into and is read from in turn.
//!
//! Colour targets are pitch layout (rows `pitch` bytes apart), which the copy engine and the
//! screen read as they are. Depth targets are block-linear, the only layout the depth hardware
//! takes. The driver never swizzles on the CPU: it only tells the GPU the block size. The
//! addressing functions here serve the Mock-Blackwell and whoever reads a depth target back.
//!
//! The GOB's inner order and the 128-byte rule for pitch targets are the public description of
//! the layout, not a class-header constant: Layer B confirms them on silicon.

use crate::eng3d::{NVCE97_CT_FORMAT_A8B8G8R8, NVCE97_CT_FORMAT_A8R8G8B8, NVCE97_CT_FORMAT_RF16_GF16_BF16_AF16, NVCE97_ZT_FORMAT_ZF32};
use crate::{GpuPtr, NvError};

/// A GOB, the unit of the block-linear layout: 64 bytes wide, 8 rows high, 512 bytes.
pub const GOB_WIDTH_BYTES: u32 = 64;
pub const GOB_HEIGHT: u32 = 8;
pub const GOB_BYTES: u64 = 512;
/// The largest block: 32 GOBs high.
pub const MAX_GOB_HEIGHT_LOG2: u8 = 5;
/// A pitch-layout render target's address and row pitch are multiples of this.
pub const PITCH_TARGET_ALIGN: u32 = 128;
/// Surface clips, scissors and viewport clips hold 16-bit coordinates.
pub const MAX_SURFACE_DIM: u32 = 0xFFFF;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SurfaceFormat {
    /// Bytes R, G, B, A.
    Rgba8,
    /// Bytes B, G, R, A.
    Bgra8,
    /// Four half floats, R first.
    Rgba16F,
    /// One f32 of depth.
    Depth32F,
}

impl SurfaceFormat {
    pub const fn bytes_per_texel(self) -> u32 {
        match self {
            SurfaceFormat::Rgba8 | SurfaceFormat::Bgra8 | SurfaceFormat::Depth32F => 4,
            SurfaceFormat::Rgba16F => 8,
        }
    }

    pub const fn is_depth(self) -> bool {
        matches!(self, SurfaceFormat::Depth32F)
    }

    /// `SET_COLOR_TARGET_FORMAT`'s value (the class names components from the word's top byte
    /// down, so bytes R, G, B, A are `A8B8G8R8`); None for a depth format.
    pub const fn color_target_format(self) -> Option<u32> {
        match self {
            SurfaceFormat::Rgba8 => Some(NVCE97_CT_FORMAT_A8B8G8R8),
            SurfaceFormat::Bgra8 => Some(NVCE97_CT_FORMAT_A8R8G8B8),
            SurfaceFormat::Rgba16F => Some(NVCE97_CT_FORMAT_RF16_GF16_BF16_AF16),
            SurfaceFormat::Depth32F => None,
        }
    }

    /// `SET_ZT_FORMAT`'s value; None for a colour format.
    pub const fn zt_format(self) -> Option<u32> {
        match self {
            SurfaceFormat::Depth32F => Some(NVCE97_ZT_FORMAT_ZF32),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SurfaceLayout {
    /// Rows `pitch` bytes apart.
    Pitch,
    /// Blocks one GOB wide and `1 << gob_height_log2` GOBs high.
    BlockLinear { gob_height_log2: u8 },
}

/// A render target in VRAM. `pitch` is the bytes of one row: a multiple of 128 in pitch layout,
/// of 64 (one GOB) in block-linear.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Surface3d {
    pub ptr: GpuPtr,
    pub w: u32,
    pub h: u32,
    pub pitch: u32,
    pub format: SurfaceFormat,
    pub layout: SurfaceLayout,
}

impl Surface3d {
    /// The row pitch of a pitch-layout colour target `w` texels wide.
    pub const fn color_pitch(w: u32, format: SurfaceFormat) -> u32 {
        (w * format.bytes_per_texel()).next_multiple_of(PITCH_TARGET_ALIGN)
    }

    /// The bytes a pitch-layout colour target of `w x h` takes.
    pub const fn color_bytes(w: u32, h: u32, format: SurfaceFormat) -> u64 {
        Self::color_pitch(w, format) as u64 * h as u64
    }

    /// The row pitch of a block-linear depth target `w` texels wide.
    pub const fn depth_pitch(w: u32) -> u32 {
        (w * SurfaceFormat::Depth32F.bytes_per_texel()).next_multiple_of(GOB_WIDTH_BYTES)
    }

    /// The bytes a block-linear depth target of `w x h` takes (whole blocks).
    pub const fn depth_bytes(w: u32, h: u32, gob_height_log2: u8) -> u64 {
        blocklinear_size(Self::depth_pitch(w), h, gob_height_log2)
    }

    /// A pitch-layout colour target of `w x h` at `ptr` (128-byte aligned).
    pub fn color(ptr: GpuPtr, w: u32, h: u32, format: SurfaceFormat) -> Result<Surface3d, NvError> {
        if format.is_depth() || w == 0 || h == 0 || w > MAX_SURFACE_DIM || h > MAX_SURFACE_DIM {
            return Err(NvError::InvalidArg("a colour target of a depth format, or of no or too large a size"));
        }
        if ptr.0 % u64::from(PITCH_TARGET_ALIGN) != 0 {
            return Err(NvError::InvalidArg("a pitch-layout render target not 128-byte aligned"));
        }
        Ok(Surface3d { ptr, w, h, pitch: Self::color_pitch(w, format), format, layout: SurfaceLayout::Pitch })
    }

    /// A block-linear `Depth32F` target of `w x h` at `ptr` (GOB aligned), its blocks
    /// `1 << gob_height_log2` GOBs high.
    pub fn depth(ptr: GpuPtr, w: u32, h: u32, gob_height_log2: u8) -> Result<Surface3d, NvError> {
        if w == 0 || h == 0 || w > MAX_SURFACE_DIM || h > MAX_SURFACE_DIM || gob_height_log2 > MAX_GOB_HEIGHT_LOG2 {
            return Err(NvError::InvalidArg("a depth target of no or too large a size, or of blocks over 32 GOBs high"));
        }
        if ptr.0 % GOB_BYTES != 0 {
            return Err(NvError::InvalidArg("a block-linear render target not GOB aligned"));
        }
        Ok(Surface3d { ptr, w, h, pitch: Self::depth_pitch(w), format: SurfaceFormat::Depth32F, layout: SurfaceLayout::BlockLinear { gob_height_log2 } })
    }

    /// The bytes the surface takes in VRAM.
    pub const fn byte_len(&self) -> u64 {
        match self.layout {
            SurfaceLayout::Pitch => self.pitch as u64 * self.h as u64,
            SurfaceLayout::BlockLinear { gob_height_log2 } => blocklinear_size(self.pitch, self.h, gob_height_log2),
        }
    }

    /// Where texel `(x, y)` starts, in bytes from `ptr`.
    pub const fn texel_offset(&self, x: u32, y: u32) -> u64 {
        let xb = x * self.format.bytes_per_texel();
        match self.layout {
            SurfaceLayout::Pitch => y as u64 * self.pitch as u64 + xb as u64,
            SurfaceLayout::BlockLinear { gob_height_log2 } => blocklinear_offset(xb, y, self.pitch, gob_height_log2),
        }
    }
}

/// The offset inside one GOB of byte column `x` (0..64) of row `y` (0..8): 16-byte runs, two
/// rows of them interleaved, then 32-byte, 2-row and 64-byte steps.
pub const fn gob_offset(x: u32, y: u32) -> u32 {
    ((x & 32) << 3) | ((y & 6) << 5) | ((x & 16) << 1) | ((y & 1) << 4) | (x & 15)
}

/// `gob_offset`'s inverse: the byte column and row at offset `off` (0..512) of a GOB.
pub const fn gob_coords(off: u32) -> (u32, u32) {
    ((off & 15) | ((off >> 1) & 16) | ((off >> 3) & 32), ((off >> 4) & 1) | ((off >> 5) & 6))
}

/// The bytes of a block-linear surface whose rows are `pitch` bytes (a multiple of 64) and
/// which is `h` rows high, in blocks `1 << gob_height_log2` GOBs high.
pub const fn blocklinear_size(pitch: u32, h: u32, gob_height_log2: u8) -> u64 {
    let block_h = GOB_HEIGHT << gob_height_log2;
    (pitch / GOB_WIDTH_BYTES) as u64 * h.div_ceil(block_h) as u64 * (GOB_BYTES << gob_height_log2)
}

/// Where byte column `x` of row `y` lies in a block-linear surface: blocks row by row, each
/// one GOB wide, its GOBs stacked top to bottom.
pub const fn blocklinear_offset(x: u32, y: u32, pitch: u32, gob_height_log2: u8) -> u64 {
    let block_h = GOB_HEIGHT << gob_height_log2;
    let block = (y / block_h) as u64 * (pitch / GOB_WIDTH_BYTES) as u64 + (x / GOB_WIDTH_BYTES) as u64;
    let gob = ((y % block_h) / GOB_HEIGHT) as u64;
    block * (GOB_BYTES << gob_height_log2) + gob * GOB_BYTES + gob_offset(x % GOB_WIDTH_BYTES, y % GOB_HEIGHT) as u64
}

/// `blocklinear_offset`'s inverse: the byte column and row at `off`.
pub const fn blocklinear_coords(off: u64, pitch: u32, gob_height_log2: u8) -> (u32, u32) {
    let block_bytes = GOB_BYTES << gob_height_log2;
    let blocks_per_row = (pitch / GOB_WIDTH_BYTES) as u64;
    let (block, in_block) = (off / block_bytes, off % block_bytes);
    let (gx, gy) = gob_coords((in_block % GOB_BYTES) as u32);
    let x = (block % blocks_per_row) as u32 * GOB_WIDTH_BYTES + gx;
    let y = (block / blocks_per_row) as u32 * (GOB_HEIGHT << gob_height_log2) + (in_block / GOB_BYTES) as u32 * GOB_HEIGHT + gy;
    (x, y)
}

/// A window's two buffers. The renderer draws into the back one on its own channel; a reader
/// (the compositor, on another channel) copies from the front one. Both sides tell the chain
/// their fences, and the chain keeps them apart:
///
/// - I1: a buffer is never a render target and a read source at once. The back buffer is the
///   one the reader read last, so `acquire_back` gives it out only once the reader's fence on
///   it is done.
/// - I2: the front advances only at a completed render fence (`poll`): a frame is never shown
///   before its last draw ran.
/// - I3: `commit` while a frame is pending is refused. The caller skips that frame; nothing
///   here waits.
///
/// The chain holds no lock and never sleeps. Its caller serialises the calls (the bridge's
/// lock) and makes a read one step: `front`, the copy's submission, `mark_read` with its fence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SwapChain {
    bufs: [Surface3d; 2],
    /// The buffer the next frame is drawn into.
    back: u8,
    /// The render fence of the committed frame, until `poll` sees it done.
    pending: Option<u64>,
    /// The reader's newest fence on each buffer.
    last_read: [u64; 2],
    /// How many times the front advanced. Before the first there is no front.
    flips: u64,
}

impl SwapChain {
    /// A chain over two colour targets of one size, format and layout at different addresses.
    pub fn new(a: Surface3d, b: Surface3d) -> Result<SwapChain, NvError> {
        let same = (a.w, a.h, a.pitch, a.format, a.layout) == (b.w, b.h, b.pitch, b.format, b.layout);
        if !same || a.ptr == b.ptr || a.format.is_depth() {
            return Err(NvError::InvalidArg("a swap chain needs two colour targets of one shape at two addresses"));
        }
        Ok(SwapChain { bufs: [a, b], back: 0, pending: None, last_read: [0; 2], flips: 0 })
    }

    /// The buffer to draw the next frame into. None while the last committed frame is still
    /// rendering (it is in that buffer), or while the reader's copy from it has not finished
    /// (`reader_done` is the reader's completed fence): I1.
    pub fn acquire_back(&self, reader_done: u64) -> Option<&Surface3d> {
        let back = usize::from(self.back);
        (self.pending.is_none() && reader_done >= self.last_read[back]).then(|| &self.bufs[back])
    }

    /// The frame drawn into the back buffer completes at `render_fence`. Refused while an
    /// earlier frame is pending: I3.
    pub fn commit(&mut self, render_fence: u64) -> Result<(), NvError> {
        if self.pending.is_some() {
            return Err(NvError::InvalidArg("a frame is committed and not shown yet: this one is skipped"));
        }
        self.pending = Some(render_fence);
        Ok(())
    }

    /// Advances the front to the committed frame once the renderer's completed fence
    /// (`render_done`) reached it: I2. True when the front advanced.
    pub fn poll(&mut self, render_done: u64) -> bool {
        match self.pending {
            Some(fence) if render_done >= fence => {
                self.pending = None;
                self.back ^= 1;
                self.flips += 1;
                true
            }
            _ => false,
        }
    }

    /// The buffer to read: the newest completed frame. None before the first.
    pub fn front(&self) -> Option<&Surface3d> {
        (self.flips > 0).then(|| &self.bufs[usize::from(self.back ^ 1)])
    }

    /// The reader's copy from the front completes at `reader_fence`.
    pub fn mark_read(&mut self, reader_fence: u64) {
        if self.flips > 0 {
            let front = usize::from(self.back ^ 1);
            self.last_read[front] = self.last_read[front].max(reader_fence);
        }
    }

    pub fn buffers(&self) -> &[Surface3d; 2] {
        &self.bufs
    }

    /// The render fence of the committed frame that is not shown yet.
    pub fn pending(&self) -> Option<u64> {
        self.pending
    }

    /// How many frames reached the front.
    pub fn flips(&self) -> u64 {
        self.flips
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chain() -> SwapChain {
        let a = Surface3d::color(GpuPtr(0x80_0000_0000), 64, 32, SurfaceFormat::Bgra8).unwrap();
        let b = Surface3d::color(GpuPtr(0x80_0001_0000), 64, 32, SurfaceFormat::Bgra8).unwrap();
        SwapChain::new(a, b).unwrap()
    }

    #[test]
    fn swapchain_commit_poll_reader_fence_never_renders_front() {
        let mut sc = chain();
        let [a, b] = *sc.buffers();
        assert_eq!(sc.front(), None, "nothing to show before the first frame");
        sc.mark_read(99);
        assert_eq!(sc.acquire_back(0), Some(&a), "a read of no front marks nothing");

        // Frame 1 into A: shown only once its render fence completed (I2).
        sc.commit(10).unwrap();
        assert_eq!(sc.acquire_back(u64::MAX), None, "the committed frame is still rendering in the back buffer");
        assert!(!sc.poll(9) && sc.front().is_none(), "I2: the front advanced before render fence 10");
        assert!(sc.poll(10));
        assert!(!sc.poll(10), "one flip per frame");
        assert_eq!((sc.front(), sc.flips()), (Some(&a), 1));

        // The reader copies from A at its fence 5; the renderer draws B meanwhile.
        sc.mark_read(5);
        assert_eq!(sc.acquire_back(0), Some(&b), "B was never read: free to draw");
        sc.commit(11).unwrap();
        assert!(sc.poll(11));
        assert_eq!(sc.front(), Some(&b));
        // The back buffer is A again, and the reader's copy from it is still running (I1).
        assert_eq!(sc.acquire_back(4), None, "I1: A given out as a render target while the reader's fence 5 is not done");
        assert_eq!(sc.acquire_back(5), Some(&a));
        // A later read of the new front does not hold A back; an older fence never lowers one.
        sc.mark_read(8);
        sc.mark_read(6);
        assert_eq!(sc.acquire_back(5), Some(&a));
        sc.commit(12).unwrap();
        assert!(sc.poll(12));
        assert_eq!(sc.acquire_back(7), None, "I1: B's newest read is fence 8");
        assert_eq!(sc.acquire_back(8), Some(&b));

        // A renderer at full rate against a slow reader: whatever the interleaving, the buffer
        // given out to draw is never the front, and never one the reader has not finished.
        let mut sc = chain();
        let (mut render_fence, mut reader_fence, mut reader_done, mut reading) = (100u64, 0u64, 0u64, None::<(Surface3d, u64)>);
        let (mut drawn, mut skipped, mut shown) = (0u32, 0u32, 0u32);
        for step in 0..400u32 {
            if let Some(back) = sc.acquire_back(reader_done).copied() {
                assert_ne!(Some(&back), sc.front(), "step {step}: the front was given out as a render target");
                if let Some((src, fence)) = reading {
                    assert!(src != back || reader_done >= fence, "step {step}: a buffer still being read was given out");
                }
                render_fence += 1;
                sc.commit(render_fence).unwrap();
                drawn += 1;
            } else {
                skipped += 1;
            }
            // The render finishes one step after its commit; a read takes three.
            if step % 2 == 1 && sc.poll(render_fence) {
                shown += 1;
            }
            if step % 3 == 0 {
                if let Some((_, fence)) = reading.take() {
                    reader_done = fence;
                }
                if let Some(front) = sc.front().copied() {
                    reader_fence += 1;
                    sc.mark_read(reader_fence);
                    reading = Some((front, reader_fence));
                }
            }
        }
        assert!(drawn > 100 && shown > 100 && skipped > 0, "{drawn} frames drawn, {shown} shown, {skipped} skipped");
        assert_eq!(u64::from(shown), sc.flips());

        // Two targets that differ, or one twice, make no chain.
        let other = Surface3d::color(GpuPtr(0x80_0002_0000), 32, 32, SurfaceFormat::Bgra8).unwrap();
        assert!(SwapChain::new(a, other).is_err() && SwapChain::new(a, a).is_err());
    }

    #[test]
    fn swapchain_commit_while_pending_refused() {
        let mut sc = chain();
        sc.commit(3).unwrap();
        assert!(matches!(sc.commit(4), Err(NvError::InvalidArg(_))), "I3: a second commit while frame 3 is pending");
        assert_eq!(sc.pending(), Some(3), "the refused commit left the pending frame alone");
        assert!(!sc.poll(2));
        assert!(matches!(sc.commit(4), Err(NvError::InvalidArg(_))));
        assert!(sc.poll(3));
        assert_eq!(sc.pending(), None);
        sc.commit(4).expect("the next frame commits once the last one is shown");
        assert_eq!((sc.flips(), sc.pending()), (1, Some(4)));
    }

    #[test]
    fn blocklinear_address_roundtrip() {
        // The GOB's inner order, corner by corner.
        for (x, y, off) in [(0, 0, 0), (15, 0, 15), (0, 1, 16), (16, 0, 32), (16, 1, 48), (0, 2, 64), (0, 6, 192), (32, 0, 256), (63, 7, 511)] {
            assert_eq!(gob_offset(x, y), off, "GOB byte ({x}, {y})");
            assert_eq!(gob_coords(off), (x, y), "GOB offset {off}");
        }
        let mut seen = [false; 512];
        for y in 0..GOB_HEIGHT {
            for x in 0..GOB_WIDTH_BYTES {
                seen[gob_offset(x, y) as usize] = true;
            }
        }
        assert!(seen.iter().all(|&s| s), "the GOB order is not a permutation of its 512 bytes");

        // Whole surfaces: every byte has a place of its own inside the surface, and the way back.
        for (w, h, log2) in [(20u32, 12u32, 0u8), (20, 12, 1), (64, 64, 2), (100, 37, 4), (640, 480, 4), (33, 300, 5)] {
            let pitch = Surface3d::depth_pitch(w);
            let size = blocklinear_size(pitch, h, log2);
            assert_eq!(pitch % GOB_WIDTH_BYTES, 0);
            assert_eq!(size, u64::from(pitch / 64) * u64::from(h.div_ceil(8 << log2)) * (512 << log2), "{w}x{h} log2 {log2}");
            let mut hit = vec![false; size as usize];
            for y in 0..h {
                for x in 0..pitch {
                    let off = blocklinear_offset(x, y, pitch, log2);
                    assert!(off < size, "({x}, {y}) of {w}x{h} log2 {log2} lands at {off}, past {size}");
                    assert!(!std::mem::replace(&mut hit[off as usize], true), "({x}, {y}) of {w}x{h} log2 {log2} shares offset {off}");
                    assert_eq!(blocklinear_coords(off, pitch, log2), (x, y));
                }
            }
        }
        // Literal places: the second block of a row, the second GOB of a block, the next block row.
        assert_eq!(blocklinear_offset(64, 0, 128, 1), 1024);
        assert_eq!(blocklinear_offset(0, 8, 128, 1), 512);
        assert_eq!(blocklinear_offset(0, 16, 128, 1), 2048);
        assert_eq!(blocklinear_offset(68, 9, 128, 1), 1024 + 512 + 16 + 4);

        // A depth surface says the same, texel by texel; a colour one is plain rows.
        let d = Surface3d::depth(GpuPtr(0x80_0000_0000), 20, 12, 1).unwrap();
        assert_eq!((d.pitch, d.byte_len(), d.layout), (128, 2048, SurfaceLayout::BlockLinear { gob_height_log2: 1 }));
        assert_eq!(d.texel_offset(17, 9), blocklinear_offset(68, 9, 128, 1));
        assert_eq!(Surface3d::depth_bytes(20, 12, 1), 2048);
        let c = Surface3d::color(GpuPtr(0x80_0000_0000), 20, 12, SurfaceFormat::Rgba8).unwrap();
        assert_eq!((c.pitch, c.byte_len(), c.texel_offset(3, 2)), (128, 1536, 268));
        assert_eq!(Surface3d::color_bytes(640, 480, SurfaceFormat::Bgra8), 640 * 480 * 4);
        assert_eq!(Surface3d::color_pitch(20, SurfaceFormat::Rgba16F), 256);
        assert!(Surface3d::color(GpuPtr(0x80_0000_0040), 20, 12, SurfaceFormat::Rgba8).is_err(), "a pitch target not 128-byte aligned");
        assert!(Surface3d::color(GpuPtr(0x80_0000_0000), 20, 12, SurfaceFormat::Depth32F).is_err());
        assert!(Surface3d::depth(GpuPtr(0x80_0000_0000), 20, 12, 6).is_err() && Surface3d::depth(GpuPtr(0x80_0000_0100), 20, 12, 0).is_err());
    }
}
