//! Host AVX2/FMA. Keep the activation in F32, including for packed weights.
use crate::backend::{dense_vectors, Kernel, Product, Weights};
use crate::scalar::Packing;
use crate::StorageEncoding;
use core::arch::x86_64::*;

pub(crate) fn multiply(product: &mut Product<'_>) -> bool {
    let caps = crate::detect::features();
    if !caps.avx2 || !caps.fma { return false }
    let (_, weights, ..) = product.operands();
    if !caps.f16c && weights.raw().1 == StorageEncoding::F16 { return false }
    product.run::<Avx2>();
    true
}

struct Avx2;

impl Kernel for Avx2 {
    #[allow(unsafe_code)]
    fn dot<const R: usize>(a: [&[f32]; R], b: Weights<'_>) -> [f32; R] {
        // SAFETY: Only multiply selects Avx2, after checking the required
        // ISA features and OS vector state. Product supplies checked rows.
        unsafe { dot(a, b) }
    }
}

#[allow(unsafe_code)]
#[target_feature(enable = "avx2,fma")]
fn dot<const R: usize>(a: [&[f32]; R], b: Weights<'_>) -> [f32; R] {
    let k = a[0].len();
    let (ptr, encoding) = b.raw();
    let zero = _mm256_setzero_ps();
    let mut acc = [[zero; 4]; R];
    let mut i = 0;
    // SAFETY: Each activation row has k floats. Dense weights have k words
    // or halfwords. All loads accept unaligned addresses. Only the F16
    // branch needs F16C, checked by multiply. Packed iteration only consumes
    // whole 32-element groups. Each 8-byte load is within its 32 bytes
    // (16 for Split, where the second half reuses the first two loads).
    unsafe {
        if !matches!(encoding, StorageEncoding::Packed { .. }) {
            i = dense_vectors::<8>(k, |i, lane| {
                let w = match encoding {
                    StorageEncoding::F32 => _mm256_loadu_ps(ptr.add(i * 4).cast()),
                    StorageEncoding::F16 => {
                        // Keep the optional conversion inline without making
                        // F16C a prerequisite for the other AVX2 formats.
                        let v: __m256;
                        core::arch::asm!("vcvtph2ps {v}, xmmword ptr [{src}]",
                            v = out(ymm_reg) v, src = in(reg) ptr.add(i * 2),
                            options(nostack, readonly));
                        v
                    }
                    StorageEncoding::Bf16 => {
                        let h = _mm_loadu_si128(ptr.add(i * 2).cast());
                        _mm256_castsi256_ps(_mm256_slli_epi32::<16>(_mm256_cvtepu16_epi32(h)))
                    }
                    _ => unreachable!(),
                };
                for r in 0..R {
                    let x = _mm256_loadu_ps(a[r].as_ptr().add(i));
                    acc[r][lane] = _mm256_fmadd_ps(x, w, acc[r][lane]);
                }
            });
        } else {
            let mask = _mm_set1_epi8(15);
            while i + 32 <= k {
                let g = b.group(i / 32);
                let scale = _mm256_set1_ps(g.scale);
                let min = _mm256_set1_ps(g.min);
                for lane in 0..4 {
                    let offset = if matches!(g.packing, Packing::Split) { lane % 2 } else { lane };
                    let bytes = _mm_loadl_epi64(g.data.as_ptr().add(offset * 8).cast());
                    let q = match g.packing {
                        Packing::Signed => bytes,
                        Packing::High => _mm_and_si128(_mm_srli_epi16::<4>(bytes), mask),
                        Packing::Split if lane >= 2 => _mm_and_si128(_mm_srli_epi16::<4>(bytes), mask),
                        _ => _mm_and_si128(bytes, mask),
                    };
                    let v = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(q));
                    let w = _mm256_fmsub_ps(v, scale, min);
                    for (sums, row) in acc.iter_mut().zip(a) {
                        let x = _mm256_loadu_ps(row.as_ptr().add(i + 8 * lane));
                        sums[lane] = _mm256_fmadd_ps(x, w, sums[lane]);
                    }
                }
                i += 32;
            }
        }
    }
    let mut sums = [0.0; R];
    for r in 0..R {
        let [a, b, c, d] = acc[r];
        let v = _mm256_add_ps(_mm256_add_ps(a, b), _mm256_add_ps(c, d));
        let halves = _mm_add_ps(_mm256_castps256_ps128(v), _mm256_extractf128_ps::<1>(v));
        let pairs = _mm_add_ps(halves, _mm_movehl_ps(halves, halves));
        sums[r] = _mm_cvtss_f32(_mm_add_ss(pairs, _mm_shuffle_ps::<0x55>(pairs, pairs)));
    }
    b.accumulate(a, i, &mut sums);
    sums
}
