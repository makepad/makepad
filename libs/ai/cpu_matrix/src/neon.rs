//! Little-endian AArch64 kernels for host and MakepadOS.
use crate::backend::{dense_vectors, Kernel, Product, Weights};
use crate::scalar::Packing;
use crate::StorageEncoding;
use core::arch::aarch64::*;

pub(crate) fn multiply(product: &mut Product<'_>) -> bool {
    if !crate::detect::features().neon { return false }
    if let (a, Weights::F32(b), [1, _, k], out) = product.operands() {
        // One activation row: take the weight rows four at a time instead.
        let (fours, rest) = out.as_chunks_mut::<4>();
        let (four_rows, rows) = b.split_at(fours.len() * 4 * k);
        for (sums, b) in fours.iter_mut().zip(four_rows.chunks_exact(4 * k)) {
            *sums = dot4([&b[..k], &b[k..2 * k], &b[2 * k..3 * k], &b[3 * k..]], a);
        }
        for (sum, b) in rest.iter_mut().zip(rows.chunks_exact(k)) {
            [*sum] = Neon::dot([a], Weights::F32(b));
        }
        return true;
    }
    product.run::<Neon>();
    true
}

struct Neon;

impl Kernel for Neon {
    #[allow(unsafe_code)]
    fn dot<const R: usize>(a: [&[f32]; R], b: Weights<'_>) -> [f32; R] {
        if let (4, Weights::F32(w), Some(rows)) = (R, b, a.first_chunk::<4>()) {
            let sums = dot4(*rows, w);
            return core::array::from_fn(|r| sums[r]);
        }
        // SAFETY: Only multiply selects Neon, after checking host NEON or
        // the freestanding target guarantee. Product supplies checked rows.
        unsafe { dot(a, b) }
    }
}

#[allow(unsafe_code)]
fn dot4(rows: [&[f32]; 4], w: &[f32]) -> [f32; 4] {
    // SAFETY: Only multiply leads here, after checking NEON.
    unsafe { dot4_f32(rows, w) }
}

/// Four F32 rows against one, the bulk of every dense product. Named
/// accumulators stay in registers in every compiler.
#[allow(unsafe_code)]
#[target_feature(enable = "neon")]
fn dot4_f32([a, b, c, d]: [&[f32]; 4], w: &[f32]) -> [f32; 4] {
    let k = w.len();
    assert!([a.len(), b.len(), c.len(), d.len()] == [k; 4]);
    let zero = vdupq_n_f32(0.0);
    let (mut a0, mut a1, mut a2, mut a3) = (zero, zero, zero, zero);
    let (mut b0, mut b1, mut b2, mut b3) = (zero, zero, zero, zero);
    let (mut c0, mut c1, mut c2, mut c3) = (zero, zero, zero, zero);
    let (mut d0, mut d1, mut d2, mut d3) = (zero, zero, zero, zero);
    let mut i = 0;
    // SAFETY: Every row has k floats. Each load is of four before i + 16 or
    // i + 4, which are at most k.
    unsafe {
        while i + 16 <= k {
            let (pa, pb, pc, pd) = (a.as_ptr().add(i), b.as_ptr().add(i), c.as_ptr().add(i), d.as_ptr().add(i));
            let w0 = vld1q_f32(w.as_ptr().add(i));
            a0 = vfmaq_f32(a0, vld1q_f32(pa), w0);
            b0 = vfmaq_f32(b0, vld1q_f32(pb), w0);
            c0 = vfmaq_f32(c0, vld1q_f32(pc), w0);
            d0 = vfmaq_f32(d0, vld1q_f32(pd), w0);
            let w1 = vld1q_f32(w.as_ptr().add(i + 4));
            a1 = vfmaq_f32(a1, vld1q_f32(pa.add(4)), w1);
            b1 = vfmaq_f32(b1, vld1q_f32(pb.add(4)), w1);
            c1 = vfmaq_f32(c1, vld1q_f32(pc.add(4)), w1);
            d1 = vfmaq_f32(d1, vld1q_f32(pd.add(4)), w1);
            let w2 = vld1q_f32(w.as_ptr().add(i + 8));
            a2 = vfmaq_f32(a2, vld1q_f32(pa.add(8)), w2);
            b2 = vfmaq_f32(b2, vld1q_f32(pb.add(8)), w2);
            c2 = vfmaq_f32(c2, vld1q_f32(pc.add(8)), w2);
            d2 = vfmaq_f32(d2, vld1q_f32(pd.add(8)), w2);
            let w3 = vld1q_f32(w.as_ptr().add(i + 12));
            a3 = vfmaq_f32(a3, vld1q_f32(pa.add(12)), w3);
            b3 = vfmaq_f32(b3, vld1q_f32(pb.add(12)), w3);
            c3 = vfmaq_f32(c3, vld1q_f32(pc.add(12)), w3);
            d3 = vfmaq_f32(d3, vld1q_f32(pd.add(12)), w3);
            i += 16;
        }
        while i + 4 <= k {
            let w = vld1q_f32(w.as_ptr().add(i));
            a0 = vfmaq_f32(a0, vld1q_f32(a.as_ptr().add(i)), w);
            b0 = vfmaq_f32(b0, vld1q_f32(b.as_ptr().add(i)), w);
            c0 = vfmaq_f32(c0, vld1q_f32(c.as_ptr().add(i)), w);
            d0 = vfmaq_f32(d0, vld1q_f32(d.as_ptr().add(i)), w);
            i += 4;
        }
    }
    let total = |x0, x1, x2, x3| vaddvq_f32(vaddq_f32(vaddq_f32(x0, x1), vaddq_f32(x2, x3)));
    let mut sums = [total(a0, a1, a2, a3), total(b0, b1, b2, b3), total(c0, c1, c2, c3), total(d0, d1, d2, d3)];
    Weights::F32(w).accumulate([a, b, c, d], i, &mut sums);
    sums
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
