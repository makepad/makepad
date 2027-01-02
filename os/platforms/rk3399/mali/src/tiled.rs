//! Sampling a private RGBA8 image with descriptor layout 1 (Midgard §5.7).
//! The selector is documented. Learn the order and pitch from the sampler
//! before using either, then check every pixel of independent images.
//! This says nothing about render-target writeback or display scanout.

use crate::desc::{swizzle, MaliFormat, Texture2d};
use crate::MaliError;
use alloc::vec;

const EDGE: usize = 16;
const PIXELS: usize = EDGE * EDGE;
const BLOCK: usize = PIXELS * 4;
const CONTROL: (u16, u16) = (17, 19);
const CASES: [(u16, u16); 5] = [(32, 32), CONTROL, (31, 33), (49, 47), (64, 64)];

/// Maximum extent of a readback and the guard-backed sampler input. Either
/// pitch interpretation must fit for every descriptor used by the probe.
pub const PROBE_OUTPUT: usize = 64 * 64 * 4;
pub const PROBE_INPUT: usize = PROBE_OUTPUT * EDGE;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pitch {
    PixelRow,
    BlockRow,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rgba8Tiles {
    order: [u8; PIXELS],
    pitch: Pitch,
}

impl Rgba8Tiles {
    pub fn order(&self) -> &[u8; PIXELS] { &self.order }
    pub fn pitch(&self) -> Pitch { self.pitch }

    pub fn storage_bytes(width: u16, height: u16) -> Option<u32> {
        let w = u32::from(width).next_multiple_of(EDGE as u32);
        let h = u32::from(height).next_multiple_of(EDGE as u32);
        (w * 4).checked_mul(h).filter(|n| *n != 0)
    }

    pub fn texture(&self, width: u16, height: u16, channels: u16, va: u64) -> Option<Texture2d> {
        let bytes = Self::storage_bytes(width, height)?;
        let row = u32::from(width).next_multiple_of(EDGE as u32) * 4;
        let pitch = match self.pitch {
            Pitch::PixelRow => row,
            Pitch::BlockRow => row * EDGE as u32,
        };
        let mut tex = Texture2d::new_linear(width, height, MaliFormat::Rgba8Unorm, channels, va, pitch);
        tex.tiled_bytes = core::num::NonZeroU32::new(bytes);
        Some(tex)
    }

    fn offset(&self, x: usize, y: usize, blocks: usize) -> usize {
        let tile = y / EDGE * blocks + x / EDGE;
        let lane = (y % EDGE) * EDGE + x % EDGE;
        tile * BLOCK + 4 * usize::from(self.order[lane])
    }

    /// The caller renders a nearest, unblended copy into a separate linear
    /// target and returns its tightly packed RGBA8 bytes after retirement.
    pub fn probe(
        va: u64,
        mut sample: impl FnMut(Texture2d, &[u8], &mut [u8]) -> Result<(), MaliError>,
    ) -> Result<Self, MaliError> {
        let mut source = vec![0; PROBE_INPUT];
        let mut target = vec![0; PROBE_OUTPUT];
        // Encode the physical pixel ordinal and redundant check bytes. A
        // linear control catches wrong channel order, filtering and origin.
        let marker = |i: u8| [i, !i, i.rotate_left(3) ^ 0x5a, 255];
        source.fill(0xcd);
        for (i, dst) in source[..BLOCK].chunks_exact_mut(4).enumerate() {
            dst.copy_from_slice(&marker(i as u8));
        }
        let linear = Texture2d::new_linear(EDGE as u16, EDGE as u16, MaliFormat::Rgba8Unorm, swizzle::RGBA, va, (EDGE * 4) as u32);
        sample(linear, &source, &mut target[..BLOCK])?;
        if target[..BLOCK] != source[..BLOCK] {
            return Err(MaliError::InvalidArg("linear sampler control failed"));
        }

        let mut map = Self { order: [0; PIXELS], pitch: Pitch::BlockRow };
        let single = map.texture(linear.width, linear.height, swizzle::RGBA, va).unwrap();
        target[..BLOCK].fill(0);
        sample(single, &source, &mut target[..BLOCK])?;
        let mut seen = [false; PIXELS];
        for (lane, px) in target[..BLOCK].chunks_exact(4).enumerate() {
            let i = px[0];
            if px != marker(i) || core::mem::replace(&mut seen[usize::from(i)], true) {
                return Err(MaliError::InvalidArg("tiled sampler did not return a permutation"));
            }
            map.order[lane] = i;
        }
        if map.order.iter().enumerate().all(|(i, &v)| i == usize::from(v)) {
            return Err(MaliError::InvalidArg("tiled sampler returned linear order"));
        }

        let mut check = |tiles: Option<&Self>, (width, height): (u16, u16)| -> Result<bool, MaliError> {
            let stride = u32::from(width).next_multiple_of(EDGE as u32) * 4;
            let tex = match tiles {
                Some(t) => t.texture(width, height, swizzle::RGBA, va).ok_or(MaliError::InvalidArg("tiled size"))?,
                None => Texture2d::new_linear(width, height, MaliFormat::Rgba8Unorm, swizzle::RGBA, va, stride),
            };
            let (w, h) = (usize::from(width), usize::from(height));
            let out = &mut target[..w * h * 4];
            let pixel = |x: usize, y: usize| {
                [(x * 37 + 3) as u8, (y * 17 + 5) as u8, (x ^ (y * 3)) as u8, (x * 7 + y * 31 + 1) as u8]
            };
            source.fill(0xcd);
            for y in 0..h {
                for x in 0..w {
                    let i = match tiles {
                        Some(t) => t.offset(x, y, w.div_ceil(EDGE)),
                        None => y * stride as usize + 4 * x,
                    };
                    source[i..i+4].copy_from_slice(&pixel(x, y));
                }
            }
            out.fill(0);
            sample(tex, &source, out)?;
            Ok(out.chunks_exact(4).enumerate().all(|(i, p)| p == pixel(i % w, i / w)))
        };
        let mut pitch = None;
        for candidate in [Pitch::BlockRow, Pitch::PixelRow] {
            map.pitch = candidate;
            let mut ok = true;
            for size in CASES {
                if !check(Some(&map), size)? {
                    ok = false;
                    break;
                }
            }
            if ok && pitch.replace(candidate).is_some() {
                return Err(MaliError::InvalidArg("tiled sampler pitch is ambiguous"));
            }
        }
        map.pitch = pitch.ok_or(MaliError::InvalidArg("tiled sampler address check failed"))?;
        if !check(None, CONTROL)? {
            return Err(MaliError::InvalidArg("final linear sampler control failed"));
        }
        Ok(map)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // An artificial sampler with a transposed and inverted order. Read the
    // wire descriptor, independent of the address calculation being tested.
    fn sample(pitch: Option<Pitch>, t: Texture2d, src: &[u8], dst: &mut [u8]) -> Result<(), MaliError> {
        let bytes = t.to_bytes();
        let word = |off| u32::from_le_bytes(bytes[off..off+4].try_into().unwrap());
        let (w, h) = (usize::from(t.width), usize::from(t.height));
        let stride = word(0x28) as usize;
        assert_eq!(dst.len(), w * h * 4);
        for (i, px) in dst.chunks_exact_mut(4).enumerate() {
            let (x, y) = (i % w, i / w);
            let off = match (word(8) >> 24) & 15 {
                2 => {
                    assert_eq!(word(0x2c) as usize, h * stride);
                    y * stride + x * 4
                }
                1 => {
                    assert_eq!(word(0x2c) as usize, w.div_ceil(16) * h.div_ceil(16) * 1024);
                    let row = match pitch {
                        Some(Pitch::BlockRow) => stride,
                        Some(Pitch::PixelRow) => stride * 16,
                        None => w.div_ceil(16) * 1024,
                    };
                    (y >> 4) * row + (x >> 4) * 1024 + (((x & 15) * 16 + (y & 15)) ^ 0x6d) * 4
                }
                unknown => panic!("unexpected layout {unknown}"),
            };
            px.copy_from_slice(&src[off..off+4]);
        }
        Ok(())
    }

    #[test]
    fn sampler_identifies_the_wire_pitch_and_all_256_lanes() {
        for pitch in [Pitch::PixelRow, Pitch::BlockRow] {
            let tiles = Rgba8Tiles::probe(4096, |t, src, dst| sample(Some(pitch), t, src, dst)).unwrap();
            assert_eq!(tiles.pitch(), pitch);
            for (i, &v) in tiles.order().iter().enumerate() {
                assert_eq!(v, (i as u8).rotate_left(4) ^ 0x6d);
            }
            assert_eq!(Rgba8Tiles::storage_bytes(1006, 587), Some(1008 * 592 * 4));
            assert!(tiles.texture(0, 3, swizzle::RGBA, 4096).is_none());
            assert!(tiles.texture(u16::MAX, u16::MAX, swizzle::RGBA, 4096).is_none());
        }
    }

    #[test]
    fn bad_controls_duplicates_linear_fallback_and_ambiguous_pitch_never_calibrate() {
        for failure in 0..6 {
            let mut count = 0;
            let result = Rgba8Tiles::probe(4096, |t, src, dst| {
                count += 1;
                sample(Some(Pitch::BlockRow), t, src, dst)?;
                match (failure, count) {
                    (0, 1) | (1, 2) => dst[1] ^= 0x80,
                    (2, 2) => dst.copy_within(0..4, 4),
                    (3, 2) => dst.copy_from_slice(&src[..BLOCK]),
                    (4, _) if t.width == 31 => *dst.last_mut().unwrap() ^= 1,
                    (5, _) if count > 2 && t.tiled_bytes.is_none() => dst[3] = 0,
                    _ => {}
                }
                Ok(())
            });
            assert!(result.is_err(), "accepted invalid result {failure}");
        }
        assert!(Rgba8Tiles::probe(4096, |t, s, d| sample(None, t, s, d)).is_err());
        assert_eq!(Rgba8Tiles::probe(4096, |_, _, _| Err(MaliError::OutOfMemory)), Err(MaliError::OutOfMemory));
    }
}
