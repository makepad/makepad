#[cfg(target_arch = "aarch64")]
mod imp {
    // SAFETY throughout this module: NEON is part of the aarch64 baseline, so
    // every intrinsic used here is unconditionally available on this target.
    use core::arch::aarch64::*;

    #[derive(Clone, Copy)]
    pub struct V4(pub(crate) float32x4_t);

    #[inline(always)]
    pub fn zero_v4() -> V4 {
        unsafe { V4(vdupq_n_f32(0.0)) }
    }

    #[inline(always)]
    pub fn splat_v4(x: f32) -> V4 {
        unsafe { V4(vdupq_n_f32(x)) }
    }

    /// Loads src[0..4]; caller guarantees len >= 4.
    #[inline(always)]
    pub fn load_v4(src: &[f32]) -> V4 {
        assert!(src.len() >= 4);
        unsafe { V4(vld1q_f32(src.as_ptr())) }
    }

    /// Stores to dst[0..4]; caller guarantees len >= 4.
    #[inline(always)]
    pub fn store_v4(dst: &mut [f32], v: V4) {
        assert!(dst.len() >= 4);
        unsafe { vst1q_f32(dst.as_mut_ptr(), v.0) }
    }

    #[inline(always)]
    pub fn add_v4(a: V4, b: V4) -> V4 {
        unsafe { V4(vaddq_f32(a.0, b.0)) }
    }

    #[inline(always)]
    pub fn sub_v4(a: V4, b: V4) -> V4 {
        unsafe { V4(vsubq_f32(a.0, b.0)) }
    }

    #[inline(always)]
    pub fn mul_v4(a: V4, b: V4) -> V4 {
        unsafe { V4(vmulq_f32(a.0, b.0)) }
    }

    /// a*b + c (fused on this backend).
    #[inline(always)]
    pub fn fma_v4(a: V4, b: V4, c: V4) -> V4 {
        unsafe { V4(vfmaq_f32(c.0, a.0, b.0)) }
    }

    /// (l0+l1) + (l2+l3) — same tree as the other backends.
    #[inline(always)]
    pub fn hsum_v4(a: V4) -> f32 {
        unsafe {
            let p = vpaddq_f32(a.0, a.0); // [0+1, 2+3, 0+1, 2+3]
            vgetq_lane_f32::<0>(p) + vgetq_lane_f32::<1>(p)
        }
    }
}

// ---------------------------------------------------------------------------
// SSE2 path (x86_64: SSE2 is baseline for the target)
// ---------------------------------------------------------------------------
#[cfg(target_arch = "x86_64")]
mod imp {
    // SAFETY throughout this module: SSE2 is part of the x86_64 baseline, so
    // every intrinsic used here is unconditionally available on this target.
    use core::arch::x86_64::*;

    #[derive(Clone, Copy)]
    pub struct V4(pub(crate) __m128);

    #[inline(always)]
    pub fn zero_v4() -> V4 {
        unsafe { V4(_mm_setzero_ps()) }
    }

    #[inline(always)]
    pub fn splat_v4(x: f32) -> V4 {
        unsafe { V4(_mm_set1_ps(x)) }
    }

    #[inline(always)]
    pub fn load_v4(src: &[f32]) -> V4 {
        assert!(src.len() >= 4);
        unsafe { V4(_mm_loadu_ps(src.as_ptr())) }
    }

    #[inline(always)]
    pub fn store_v4(dst: &mut [f32], v: V4) {
        assert!(dst.len() >= 4);
        unsafe { _mm_storeu_ps(dst.as_mut_ptr(), v.0) }
    }

    #[inline(always)]
    pub fn add_v4(a: V4, b: V4) -> V4 {
        unsafe { V4(_mm_add_ps(a.0, b.0)) }
    }

    #[inline(always)]
    pub fn sub_v4(a: V4, b: V4) -> V4 {
        unsafe { V4(_mm_sub_ps(a.0, b.0)) }
    }

    #[inline(always)]
    pub fn mul_v4(a: V4, b: V4) -> V4 {
        unsafe { V4(_mm_mul_ps(a.0, b.0)) }
    }

    /// a*b + c (unfused: SSE2 has no FMA; the AVX2 kernel uses real FMA).
    #[inline(always)]
    pub fn fma_v4(a: V4, b: V4, c: V4) -> V4 {
        unsafe { V4(_mm_add_ps(_mm_mul_ps(a.0, b.0), c.0)) }
    }

    /// (l0+l1) + (l2+l3) — same tree as the other backends.
    #[inline(always)]
    pub fn hsum_v4(a: V4) -> f32 {
        unsafe {
            let sh = _mm_shuffle_ps(a.0, a.0, 0b10_11_00_01); // [1,0,3,2]
            let s = _mm_add_ps(a.0, sh); // [0+1, 1+0, 2+3, 3+2]
            let hi = _mm_movehl_ps(s, s); // [2+3, 3+2, ..]
            _mm_cvtss_f32(_mm_add_ss(s, hi))
        }
    }
}

// ---------------------------------------------------------------------------
// Scalar path (all other targets) — always correct, never fast
// ---------------------------------------------------------------------------
#[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
mod imp {
    #[derive(Clone, Copy)]
    pub struct V4(pub(crate) [f32; 4]);

    #[inline(always)]
    pub fn zero_v4() -> V4 {
        V4([0.0; 4])
    }

    #[inline(always)]
    pub fn splat_v4(x: f32) -> V4 {
        V4([x; 4])
    }

    #[inline(always)]
    pub fn load_v4(src: &[f32]) -> V4 {
        V4([src[0], src[1], src[2], src[3]])
    }

    #[inline(always)]
    pub fn store_v4(dst: &mut [f32], v: V4) {
        dst[0] = v.0[0];
        dst[1] = v.0[1];
        dst[2] = v.0[2];
        dst[3] = v.0[3];
    }

    #[inline(always)]
    pub fn add_v4(a: V4, b: V4) -> V4 {
        V4([a.0[0] + b.0[0], a.0[1] + b.0[1], a.0[2] + b.0[2], a.0[3] + b.0[3]])
    }

    #[inline(always)]
    pub fn sub_v4(a: V4, b: V4) -> V4 {
        V4([a.0[0] - b.0[0], a.0[1] - b.0[1], a.0[2] - b.0[2], a.0[3] - b.0[3]])
    }

    #[inline(always)]
    pub fn mul_v4(a: V4, b: V4) -> V4 {
        V4([a.0[0] * b.0[0], a.0[1] * b.0[1], a.0[2] * b.0[2], a.0[3] * b.0[3]])
    }

    /// a*b + c (unfused, matching SSE2).
    #[inline(always)]
    pub fn fma_v4(a: V4, b: V4, c: V4) -> V4 {
        V4([
            a.0[0] * b.0[0] + c.0[0],
            a.0[1] * b.0[1] + c.0[1],
            a.0[2] * b.0[2] + c.0[2],
            a.0[3] * b.0[3] + c.0[3],
        ])
    }

    /// (l0+l1) + (l2+l3) — same tree as the other backends.
    #[inline(always)]
    pub fn hsum_v4(a: V4) -> f32 {
        (a.0[0] + a.0[1]) + (a.0[2] + a.0[3])
    }
}

pub use imp::*;

use crate::{unison::C64, BLOCK};

/// Eight consecutive modes. Grouping all coefficients with their state keeps
/// one cache neighbourhood hot throughout a control interval.
#[derive(Clone, Default)]
pub(crate) struct Pack {
    pub re: [f32; 8],
    pub im: [f32; 8],
    pub cr: [f32; 8],
    pub ci: [f32; 8],
    pub drive: [f32; 8],
    pub out_l: [f32; 8],
    pub lag_l: [f32; 8],
    pub out_r: [f32; 8],
    pub lag_r: [f32; 8],
}

#[derive(Clone)]
pub(crate) struct Bank {
    pub packs: Vec<Pack>,
    #[cfg(target_arch = "x86_64")]
    wide: bool,
}

impl Bank {
    pub fn new(modes: usize) -> Self {
        Self {
            packs: vec![Pack::default(); modes.div_ceil(8)],
            #[cfg(target_arch = "x86_64")]
            wide: std::is_x86_feature_detected!("avx2") && std::is_x86_feature_detected!("fma"),
        }
    }
    pub fn pole(&mut self, i: usize, hz: f64, loss: f64, rate: f64, drive: f64, ears: [C64; 2]) {
        let p = &mut self.packs[i / 8];
        let j = i % 8;
        let pole = C64::expj(std::f64::consts::TAU * hz / rate).scale((-loss / rate).exp());
        p.cr[j] = pole.re as f32;
        p.ci[j] = pole.im as f32;
        p.drive[j] = drive as f32;
        p.out_l[j] = ears[0].re as f32;
        p.lag_l[j] = -ears[0].im as f32;
        p.out_r[j] = ears[1].re as f32;
        p.lag_r[j] = -ears[1].im as f32;
    }
    pub fn clear(&mut self) {
        for p in &mut self.packs {
            p.re.fill(0.);
            p.im.fill(0.);
        }
    }
    pub fn flush_quiet(&mut self) -> bool {
        let mut ringing = false;
        for p in &mut self.packs {
            for (r, i) in p.re.iter_mut().zip(&mut p.im) {
                if r.abs().max(i.abs()) < 1e-23 {
                    *r = 0.;
                    *i = 0.;
                } else {
                    ringing = true;
                }
            }
        }
        ringing
    }
    pub fn run<const DRIVE: bool, const BRIDGE: bool>(
        &mut self,
        input: &[f32],
        l: &mut [f32],
        r: &mut [f32],
        bridge: &mut [f32; BLOCK],
    ) {
        debug_assert!(l.len() <= BLOCK && r.len() == l.len() && (!DRIVE || input.len() >= l.len()));
        #[cfg(target_arch = "x86_64")]
        if self.wide {
            unsafe { wide::render::<DRIVE, BRIDGE>(&mut self.packs, input, l, r, bridge) };
            return;
        }
        narrow::render::<DRIVE, BRIDGE>(&mut self.packs, input, l, r, bridge)
    }
}

// Both backends perform the same pole rotation. The driven body and free
// strings specialize away their unused input or bridge tap at compile time.
macro_rules! render_bank {
    ($packs:ident,$input:ident,$l:ident,$r:ident,$bridge:ident,$width:expr) => {{
        let n = $l.len();
        let mut left = [zero(); BLOCK];
        let mut right = [zero(); BLOCK];
        let mut force = [zero(); BLOCK];
        for p in $packs {
            for j in (0..8).step_by($width) {
                let mut re = load(&p.re[j..]);
                let mut im = load(&p.im[j..]);
                let cr = load(&p.cr[j..]);
                let ci = load(&p.ci[j..]);
                let drive = load(&p.drive[j..]);
                let ol = load(&p.out_l[j..]);
                let ll = load(&p.lag_l[j..]);
                let or = load(&p.out_r[j..]);
                let lr = load(&p.lag_r[j..]);
                for k in 0..n {
                    let old = re;
                    re = sub(mul(cr, old), mul(ci, im));
                    if DRIVE {
                        re = fma(drive, splat($input[k]), re);
                    }
                    im = fma(ci, old, mul(cr, im));
                    left[k] = fma(ll, im, fma(ol, re, left[k]));
                    right[k] = fma(lr, im, fma(or, re, right[k]));
                    if BRIDGE {
                        force[k] = add(re, force[k]);
                    }
                }
                store(&mut p.re[j..], re);
                store(&mut p.im[j..], im);
            }
        }
        for k in 0..n {
            $l[k] += sum(left[k]);
            $r[k] += sum(right[k]);
            if BRIDGE {
                $bridge[k] += sum(force[k]);
            }
        }
    }};
}
mod narrow {
    use super::{
        add_v4 as add, fma_v4 as fma, hsum_v4 as sum, load_v4 as load, mul_v4 as mul, splat_v4 as splat,
        store_v4 as store, sub_v4 as sub, zero_v4 as zero, Pack, BLOCK,
    };
    pub(super) fn render<const DRIVE: bool, const BRIDGE: bool>(
        packs: &mut [Pack],
        input: &[f32],
        l: &mut [f32],
        r: &mut [f32],
        bridge: &mut [f32; BLOCK],
    ) {
        render_bank!(packs, input, l, r, bridge, 4)
    }
}
#[cfg(target_arch = "x86_64")]
mod wide {
    use super::{Pack, BLOCK};
    use core::arch::x86_64::{
        _mm256_add_ps as add, _mm256_fmadd_ps as fma, _mm256_mul_ps as mul, _mm256_set1_ps as splat,
        _mm256_setzero_ps as zero, _mm256_sub_ps as sub, *,
    };
    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn load(x: &[f32]) -> __m256 {
        assert!(x.len() >= 8);
        _mm256_loadu_ps(x.as_ptr())
    }
    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn store(x: &mut [f32], v: __m256) {
        assert!(x.len() >= 8);
        _mm256_storeu_ps(x.as_mut_ptr(), v);
    }
    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn sum(v: __m256) -> f32 {
        let h = _mm_add_ps(_mm256_castps256_ps128(v), _mm256_extractf128_ps::<1>(v));
        let s = _mm_hadd_ps(h, h);
        _mm_cvtss_f32(_mm_hadd_ps(s, s))
    }
    #[target_feature(enable = "avx2,fma")]
    pub(super) unsafe fn render<const DRIVE: bool, const BRIDGE: bool>(
        packs: &mut [Pack],
        input: &[f32],
        l: &mut [f32],
        r: &mut [f32],
        bridge: &mut [f32; BLOCK],
    ) {
        render_bank!(packs, input, l, r, bridge, 8)
    }
}
