//! Portable reference. Decode to F32, then multiply and sum in F64.
use crate::backend::{Kernel, Product, Weights};
use crate::{AccelResult, StorageEncoding, Q4_0, Q4_K, Q8_0};

pub fn matmul_nt(a: &[f32], b: &[u8], encoding: StorageEncoding,
    mnk: [usize; 3], out: &mut [f32]) -> AccelResult<()> {
    Product::new(a, Weights::Bytes(b, encoding), mnk, out)?.run::<Scalar>();
    Ok(())
}

pub(crate) struct Scalar;

impl Kernel for Scalar {
    fn dot<const R: usize>(a: [&[f32]; R], b: Weights<'_>) -> [f32; R] {
        let mut sums = [0.0f64; R];
        b.accumulate(a, 0, &mut sums);
        sums.map(|x| x as f32)
    }
}

#[inline]
fn half(bits: u16) -> f32 {
    let sign = (bits as u32 & 0x8000) << 16;
    let frac = bits as u32 & 1023;
    let magnitude = match (bits >> 10) & 31 {
        0 => (frac as f32 * (1.0 / 16_777_216.0)).to_bits(),
        31 => 0x7f80_0000 | (frac << 13),
        e => ((e as u32 + 112) << 23) | (frac << 13),
    };
    f32::from_bits(sign | magnitude)
}

#[inline]
fn word(b: &[u8]) -> u16 {
    u16::from_le_bytes([b[0], b[1]])
}

#[derive(Clone, Copy)]
pub(crate) enum Packing {
    Signed,
    Split,
    Low,
    High,
}

/// One affine group of 32 logical weights. Q4_0 splits its 16 bytes
/// between halves. Q4_K shares 32 bytes between consecutive groups.
pub(crate) struct Group<'a> {
    pub data: &'a [u8],
    pub packing: Packing,
    pub scale: f32,
    pub min: f32,
}

impl<'a> Weights<'a> {
    #[inline]
    pub(crate) fn group(self, index: usize) -> Group<'a> {
        match self {
            Self::Bytes(b, Q8_0) => {
                let block = &b[index * 34..][..34];
                Group { data: &block[2..], packing: Packing::Signed,
                    scale: half(word(block)), min: 0.0 }
            }
            Self::Bytes(b, Q4_0) => {
                let block = &b[index * 18..][..18];
                let scale = half(word(block));
                Group { data: &block[2..], packing: Packing::Split, scale, min: 8.0 * scale }
            }
            Self::Bytes(b, Q4_K) => {
                let block = &b[index / 8 * 144..][..144];
                let g = index % 8;
                let d = half(word(block));
                let dmin = half(word(&block[2..]));
                let meta = &block[4..16];
                let lo = g % 4;
                // The high two bits of each first-half field complete
                // the second-half nibbles in the last four metadata bytes.
                let (s, m) = if g < 4 {
                    (meta[lo] & 63, meta[lo + 4] & 63)
                } else {
                    ((meta[lo + 8] & 15) | ((meta[lo] >> 6) << 4),
                     (meta[lo + 8] >> 4) | ((meta[lo + 4] >> 6) << 4))
                };
                Group {
                    data: &block[16 + g / 2 * 32..][..32],
                    packing: if g.is_multiple_of(2) { Packing::Low } else { Packing::High },
                    scale: d * s as f32, min: dmin * m as f32,
                }
            }
            _ => unreachable!(),
        }
    }

    // The oracle widens both operands to F64. SIMD tails keep the F32
    // accumulator. Unpack each group's metadata once for all active rows.
    #[inline]
    pub(crate) fn accumulate<T, const R: usize>(self, a: [&[f32]; R], start: usize, sums: &mut [T; R])
    where T: From<f32> + core::ops::AddAssign + core::ops::Mul<Output = T> {
        let k = a[0].len();
        if start == k { return }
        let mut add = |i: usize, w: f32| {
            for r in 0..R { sums[r] += T::from(a[r][i]) * T::from(w) }
        };
        if let Self::Bytes(_, StorageEncoding::Packed { .. }) = self {
            for index in start / 32..k.div_ceil(32) {
                let group = self.group(index);
                let base = index * 32;
                for j in start.saturating_sub(base)..32.min(k - base) {
                    let q = match group.packing {
                        Packing::Signed => group.data[j] as i8 as f32,
                        Packing::Split => ((group.data[j % 16] >> (j / 16 * 4)) & 15) as f32,
                        Packing::Low => (group.data[j] & 15) as f32,
                        Packing::High => (group.data[j] >> 4) as f32,
                    };
                    add(base + j, q * group.scale - group.min);
                }
            }
            return;
        }
        for i in start..k {
            let w = match self {
                Self::F32(b) => b[i],
                Self::F16(b) => half(b[i]),
                Self::Bytes(b, StorageEncoding::F32) =>
                    f32::from_le_bytes(b[i * 4..][..4].try_into().unwrap()),
                Self::Bytes(b, StorageEncoding::F16) => half(word(&b[i * 2..])),
                Self::Bytes(b, StorageEncoding::Bf16) =>
                    f32::from_bits((word(&b[i * 2..]) as u32) << 16),
                _ => unreachable!(),
            };
            add(i, w);
        }
    }
}
