//! UVC payload reassembly and pixel conversion.
//!
//! Every isochronous packet or bulk transfer starts with a payload header (UVC 1.5 §2.4.3.3):
//! `bHeaderLength`, then `bmHeaderInfo` with `FID` (bit 0, toggles per frame), `EOF` (bit 1),
//! `PTS` (bit 2, 4 bytes follow), `SCR` (bit 3, 6 bytes follow) and `ERR` (bit 6). The
//! [`FrameAssembler`] appends payload data to the frame being built and publishes it on `EOF` or
//! on the next `FID` toggle, only when it is whole: exactly the expected size for YUY2 and NV12,
//! a JPEG Start Of Image (`FF D8`) for MJPEG, no `ERR`, no lost packet, no overflow. A frame that
//! fails is dropped and the next one starts clean.
//!
//! Frames go into a triple-buffered [`FrameRing`] allocated when a stream starts and freed when
//! it stops: the assembler fills the back buffer, publishing swaps it with the ready one, and
//! the reader swaps the ready one to the front, so neither side ever waits or copies.
//!
//! Pixel conversion is integer BT.601 (studio range), no floats.

use crate::desc::PixelFormat;
use alloc::vec::Vec;

pub const HDR_FID: u8 = 0x01;
pub const HDR_EOF: u8 = 0x02;
pub const HDR_PTS: u8 = 0x04;
pub const HDR_SCR: u8 = 0x08;
pub const HDR_STI: u8 = 0x20;
pub const HDR_ERR: u8 = 0x40;
pub const HDR_EOH: u8 = 0x80;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PayloadHeader {
    pub len: u8,
    pub fid: bool,
    pub eof: bool,
    pub err: bool,
    pub pts: Option<u32>,
    /// `(source time clock, 1 kHz SOF counter)`.
    pub scr: Option<(u32, u16)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PayloadError {
    /// Fewer than 2 bytes.
    TooShort,
    /// `bHeaderLength < 2`, or past the end of the packet.
    BadHeaderLength(u8),
    /// `PTS` or `SCR` flagged but the header is too short to hold them.
    MissingTimestamp,
}

fn le32(b: &[u8], at: usize) -> u32 {
    let g = |i: usize| u32::from(b.get(at + i).copied().unwrap_or(0));
    g(0) | g(1) << 8 | g(2) << 16 | g(3) << 24
}

/// Parses a payload header: `pkt.len() >= 2`, `2 <= bHeaderLength <= pkt.len()`, and room in
/// the header for the timestamps it flags.
pub fn parse_header(pkt: &[u8]) -> Result<PayloadHeader, PayloadError> {
    let (Some(&hlen), Some(&info)) = (pkt.first(), pkt.get(1)) else { return Err(PayloadError::TooShort) };
    let len = usize::from(hlen);
    if len < 2 || len > pkt.len() {
        return Err(PayloadError::BadHeaderLength(hlen));
    }
    let mut at = 2;
    let pts = if info & HDR_PTS != 0 {
        if at + 4 > len {
            return Err(PayloadError::MissingTimestamp);
        }
        at += 4;
        Some(le32(pkt, 2))
    } else {
        None
    };
    let scr = if info & HDR_SCR != 0 {
        if at + 6 > len {
            return Err(PayloadError::MissingTimestamp);
        }
        let sof = u16::from(pkt.get(at + 4).copied().unwrap_or(0)) | u16::from(pkt.get(at + 5).copied().unwrap_or(0)) << 8;
        Some((le32(pkt, at), sof))
    } else {
        None
    };
    Ok(PayloadHeader { len: hlen, fid: info & HDR_FID != 0, eof: info & HDR_EOF != 0, err: info & HDR_ERR != 0, pts, scr })
}

/// A published frame as the reader sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameView<'a> {
    pub data: &'a [u8],
    /// Published frames since the stream started, counting from 1.
    pub seq: u32,
    pub pts: Option<u32>,
}

/// Triple buffer of frames: back (being assembled), ready (newest complete), front (reader's).
pub struct FrameRing {
    slots: [Vec<u8>; 3],
    meta: [(u32, Option<u32>); 3],
    back: usize,
    ready: usize,
    front: usize,
    fresh: bool,
    capacity: usize,
}

impl FrameRing {
    /// Three buffers of `capacity` bytes, reserved up front so streaming never allocates.
    pub fn new(capacity: usize) -> Self {
        FrameRing {
            slots: [Vec::with_capacity(capacity), Vec::with_capacity(capacity), Vec::with_capacity(capacity)],
            meta: [(0, None); 3],
            back: 0,
            ready: 1,
            front: 2,
            fresh: false,
            capacity,
        }
    }

    pub const fn capacity(&self) -> usize {
        self.capacity
    }

    fn back(&mut self) -> &mut Vec<u8> {
        &mut self.slots[self.back]
    }

    fn publish(&mut self, seq: u32, pts: Option<u32>) {
        self.meta[self.back] = (seq, pts);
        core::mem::swap(&mut self.back, &mut self.ready);
        self.slots[self.back].clear();
        self.fresh = true;
    }

    /// The newest frame not yet returned, or `None` when no new frame was published since.
    pub fn take_latest(&mut self) -> Option<FrameView<'_>> {
        if !self.fresh {
            return None;
        }
        core::mem::swap(&mut self.ready, &mut self.front);
        self.fresh = false;
        let (seq, pts) = self.meta[self.front];
        Some(FrameView { data: &self.slots[self.front], seq, pts })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AssemblerStats {
    pub packets: u32,
    pub published: u32,
    /// Frames dropped for `ERR`, a bad header mid-frame, or a failed MJPEG/size check.
    pub dropped_corrupt: u32,
    /// Frames dropped because their data overran the frame buffer.
    pub dropped_overflow: u32,
    pub bad_headers: u32,
}

/// Reassembles payloads into frames of one committed format.
pub struct FrameAssembler {
    format: PixelFormat,
    /// Exact size of an uncompressed frame; the buffer size for MJPEG.
    expected: usize,
    ring: FrameRing,
    fid: Option<bool>,
    corrupt: bool,
    overflow: bool,
    pts: Option<u32>,
    pub stats: AssemblerStats,
}

impl FrameAssembler {
    /// `frame_bytes`: the exact size (YUY2/NV12) or the maximum size (MJPEG) of a frame.
    pub fn new(format: PixelFormat, frame_bytes: usize) -> Self {
        FrameAssembler {
            format,
            expected: frame_bytes,
            ring: FrameRing::new(frame_bytes),
            fid: None,
            corrupt: false,
            overflow: false,
            pts: None,
            stats: AssemblerStats::default(),
        }
    }

    pub fn ring(&mut self) -> &mut FrameRing {
        &mut self.ring
    }

    fn valid(&self, data: &[u8]) -> bool {
        match self.format {
            PixelFormat::Mjpeg => data.len() >= 2 && data[..2] == [0xFF, 0xD8],
            _ => data.len() == self.expected,
        }
    }

    /// Ends the frame being built: publishes it if whole, else drops it. Returns `true` when
    /// it was published. An empty frame is neither.
    fn finish(&mut self) -> bool {
        let empty = self.ring.back().is_empty();
        let ok = !self.corrupt && !self.overflow && self.valid(&self.ring.slots[self.ring.back]);
        let published = if empty && !self.corrupt && !self.overflow {
            false
        } else if ok {
            self.stats.published = self.stats.published.wrapping_add(1);
            self.ring.publish(self.stats.published, self.pts);
            true
        } else {
            if self.overflow {
                self.stats.dropped_overflow = self.stats.dropped_overflow.wrapping_add(1);
            } else {
                self.stats.dropped_corrupt = self.stats.dropped_corrupt.wrapping_add(1);
            }
            self.ring.back().clear();
            false
        };
        self.corrupt = false;
        self.overflow = false;
        self.pts = None;
        published
    }

    /// An isochronous packet was lost (missed service, overrun, bus error): the frame it
    /// belonged to cannot be whole.
    pub fn mark_lost(&mut self) {
        self.corrupt = true;
    }

    /// Takes one payload (an isochronous packet or a bulk transfer). Returns the frames it
    /// published (0, 1, or 2 when it both toggles `FID` and carries `EOF`). Zero-length packets
    /// (an idle isochronous interval) are ignored.
    pub fn push(&mut self, pkt: &[u8]) -> u32 {
        if pkt.is_empty() {
            return 0;
        }
        self.stats.packets = self.stats.packets.wrapping_add(1);
        let h = match parse_header(pkt) {
            Ok(h) => h,
            Err(_) => {
                self.stats.bad_headers = self.stats.bad_headers.wrapping_add(1);
                if !self.ring.back().is_empty() {
                    self.corrupt = true;
                }
                return 0;
            }
        };
        let mut published = 0;
        if self.fid.is_some_and(|f| f != h.fid) && (!self.ring.back().is_empty() || self.corrupt || self.overflow) {
            published += u32::from(self.finish());
        }
        self.fid = Some(h.fid);
        if h.err {
            self.corrupt = true;
        }
        if self.pts.is_none() {
            self.pts = h.pts;
        }
        let data = pkt.get(usize::from(h.len)..).unwrap_or(&[]);
        if !self.overflow && !self.corrupt {
            let cap = self.ring.capacity();
            let back = self.ring.back();
            if back.len() + data.len() > cap {
                self.overflow = true;
            } else {
                back.extend_from_slice(data);
            }
        }
        if h.eof {
            published += u32::from(self.finish());
        }
        published
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConvError {
    /// Zero, odd (where 4:2:x needs even) or overflowing dimensions.
    BadDimensions,
    ShortSource,
    ShortDest,
}

fn clip(v: i32) -> u8 {
    v.clamp(0, 255) as u8
}

/// BT.601 studio-range YCbCr to RGB, 8.8 fixed point.
pub fn bt601(y: u8, u: u8, v: u8) -> [u8; 3] {
    let c = 298 * (i32::from(y) - 16);
    let d = i32::from(u) - 128;
    let e = i32::from(v) - 128;
    [clip((c + 409 * e + 128) >> 8), clip((c - 100 * d - 208 * e + 128) >> 8), clip((c + 516 * d + 128) >> 8)]
}

fn check(width: usize, height: usize, even_height: bool) -> Result<usize, ConvError> {
    if width == 0 || height == 0 || width % 2 != 0 || (even_height && height % 2 != 0) {
        return Err(ConvError::BadDimensions);
    }
    width.checked_mul(height).ok_or(ConvError::BadDimensions)
}

/// YUY2 (`Y0 U Y1 V`) to RGBA8888 (alpha 255). `src` holds `width * height * 2` bytes, `dst`
/// `width * height * 4`.
pub fn yuy2_to_rgba(src: &[u8], width: usize, height: usize, dst: &mut [u8]) -> Result<(), ConvError> {
    let px = check(width, height, false)?;
    let src = src.get(..px * 2).ok_or(ConvError::ShortSource)?;
    let dst = dst.get_mut(..px * 4).ok_or(ConvError::ShortDest)?;
    for (s, d) in src.chunks_exact(4).zip(dst.chunks_exact_mut(8)) {
        let (y0, u, y1, v) = (s[0], s[1], s[2], s[3]);
        let [r, g, b] = bt601(y0, u, v);
        d[..4].copy_from_slice(&[r, g, b, 255]);
        let [r, g, b] = bt601(y1, u, v);
        d[4..].copy_from_slice(&[r, g, b, 255]);
    }
    Ok(())
}

/// YUY2 to NV12: the Y plane copied, chroma averaged (rounding up) over each pair of rows.
/// `dst` holds `width * height * 3 / 2` bytes; width and height are even.
pub fn yuy2_to_nv12(src: &[u8], width: usize, height: usize, dst: &mut [u8]) -> Result<(), ConvError> {
    let px = check(width, height, true)?;
    let src = src.get(..px * 2).ok_or(ConvError::ShortSource)?;
    let dst = dst.get_mut(..px + px / 2).ok_or(ConvError::ShortDest)?;
    let (y_plane, uv_plane) = dst.split_at_mut(px);
    for (s, y) in src.chunks_exact(2).zip(y_plane.iter_mut()) {
        *y = s[0];
    }
    let stride = width * 2;
    for (pair, uv_row) in src.chunks_exact(stride * 2).zip(uv_plane.chunks_exact_mut(width)) {
        let (top, bottom) = pair.split_at(stride);
        for ((t, b), uv) in top.chunks_exact(4).zip(bottom.chunks_exact(4)).zip(uv_row.chunks_exact_mut(2)) {
            uv[0] = ((u16::from(t[1]) + u16::from(b[1]) + 1) >> 1) as u8;
            uv[1] = ((u16::from(t[3]) + u16::from(b[3]) + 1) >> 1) as u8;
        }
    }
    Ok(())
}
