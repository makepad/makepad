//! Little-endian AArch64 kernels for host and MakepadOS.
use crate::backend::{dense_vectors, Kernel, Product, Weights};
use crate::scalar::Packing;
use crate::StorageEncoding;
use core::arch::aarch64::*;

pub(crate) fn multiply(product: &mut Product<'_>) -> bool {
    if !crate::detect::features().neon { return false }
    product.run::<Neon>();
    true
}

struct Neon;

impl Kernel for Neon {
    #[allow(unsafe_code)]
    fn dot<const R: usize>(a: [&[f32]; R], b: Weights<'_>) -> [f32; R] {
        // SAFETY: Only multiply selects Neon, after checking host NEON or
        // the freestanding target guarantee. Product supplies checked rows.
        unsafe { dot(a, b) }
    }
}

#[allow(unsafe_code)]
#[target_feature(enable = "neon")]
fn dot<const R: usize>(a: [&[f32]; R], b: Weights<'_>) -> [f32; R] {
    let k = a[0].len();
    let (ptr, encoding) = b.raw();
    let mut acc = [[vdupq_n_f32(0.0); 4]; R];
    let mut i = 0;
    // SAFETY: Every A row has k floats. Dense loads cover four consecutive
    // in-bounds words or halfwords. LD1 permits unaligned byte weights.
    // FCVTL converts four binary16 lanes with base Advanced SIMD, without
    // half arithmetic. Its only effect on registers is the declared output.
    unsafe {
        match encoding {
            StorageEncoding::F32 | StorageEncoding::F16 | StorageEncoding::Bf16 => {
                i = dense_vectors::<4>(k, |i, lane| {
                    let w = match encoding {
                        StorageEncoding::F32 => vld1q_f32(ptr.add(4 * i).cast()),
                        StorageEncoding::F16 => {
                            let h = vld1_u16(ptr.add(2 * i).cast());
                            let v: float32x4_t;
                            core::arch::asm!("fcvtl {v:v}.4s, {h:v}.4h",
                                v = lateout(vreg) v, h = in(vreg) h,
                                options(nostack, nomem, preserves_flags));
                            v
                        }
                        _ => vreinterpretq_f32_u32(vshll_n_u16::<16>(vld1_u16(ptr.add(2 * i).cast()))),
                    };
                    for r in 0..R {
                        let x = vld1q_f32(a[r].as_ptr().add(i));
                        acc[r][lane] = vfmaq_f32(acc[r][lane], x, w);
                    }
                });
            }
            _ => {
                // All loads stay in full groups of 32 values. Each half
                // reads 16 bytes, reusing the same 16 for Q4_0's high bits.
                while i + 32 <= k {
                    let g = b.group(i / 32);
                    let min = vdupq_n_f32(g.min);
                    for half in 0..2 {
                        let offset = if matches!(g.packing, Packing::Split) { 0 } else { 16 * half };
                        let bytes = vld1q_u8(g.data.as_ptr().add(offset));
                        let q = vreinterpretq_s8_u8(match g.packing {
                            Packing::Signed => bytes,
                            Packing::High => vshrq_n_u8::<4>(bytes),
                            Packing::Split if half == 1 => vshrq_n_u8::<4>(bytes),
                            _ => vandq_u8(bytes, vdupq_n_u8(15)),
                        });
                        let lo = vmovl_s8(vget_low_s8(q));
                        let hi = vmovl_high_s8(q);
                        let values = [vmovl_s16(vget_low_s16(lo)), vmovl_high_s16(lo),
                            vmovl_s16(vget_low_s16(hi)), vmovl_high_s16(hi)];
                        for lane in 0..4 {
                            let w = vsubq_f32(vmulq_n_f32(vcvtq_f32_s32(values[lane]), g.scale), min);
                            for r in 0..R {
                                let x = vld1q_f32(a[r].as_ptr().add(i + half * 16 + lane * 4));
                                acc[r][lane] = vfmaq_f32(acc[r][lane], x, w);
                            }
                        }
                    }
                    i += 32;
                }
            }
        }
    }
    let mut sums = [0.0; R];
    for r in 0..R {
        let [a, b, c, d] = acc[r];
        sums[r] = vaddvq_f32(vaddq_f32(vaddq_f32(a, b), vaddq_f32(c, d)));
    }
    b.accumulate(a, i, &mut sums);
    sums
}
