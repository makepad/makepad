//! Word-wise kernels for the multi-word bitsets of the dataflow solvers: 256 bits a step, then the
//! 128-bit and one-word tails. Every row of a call has the same length; nothing allocates.
//!
//! The AVX2 lanes exist only in builds that target AVX2 (the host's own, `target-cpu=native`), so
//! MakepadOS's resident image holds no AVX instruction; other x86-64 builds run on SSE2.

/// One register of whole words.
///
/// # Safety
/// The register methods need the register's CPU feature, which every build that has the type
/// targets: NEON and SSE2 are their targets' baselines, AVX2 is asked for by cfg. `load` and
/// `store` also need `p..p + WORDS` in bounds, at any word-aligned address.
trait Lane: Copy {
    const WORDS: usize;
    unsafe fn load(p: *const u64) -> Self;
    unsafe fn store(self, p: *mut u64);
    unsafe fn zero() -> Self;
    unsafe fn or(self, other: Self) -> Self;
    unsafe fn and(self, other: Self) -> Self;
    /// `self & !other`
    unsafe fn and_not(self, other: Self) -> Self;
    unsafe fn xor(self, other: Self) -> Self;
    unsafe fn any(self) -> bool;
}

impl Lane for u64 {
    const WORDS: usize = 1;
    #[inline(always)]
    unsafe fn load(p: *const u64) -> Self { *p }
    #[inline(always)]
    unsafe fn store(self, p: *mut u64) { *p = self }
    #[inline(always)]
    unsafe fn zero() -> Self { 0 }
    #[inline(always)]
    unsafe fn or(self, other: Self) -> Self { self | other }
    #[inline(always)]
    unsafe fn and(self, other: Self) -> Self { self & other }
    #[inline(always)]
    unsafe fn and_not(self, other: Self) -> Self { self & !other }
    #[inline(always)]
    unsafe fn xor(self, other: Self) -> Self { self ^ other }
    #[inline(always)]
    unsafe fn any(self) -> bool { self != 0 }
}

/// A vector's lane methods, each one intrinsic. `$and_not` takes the operands as
/// `|value, mask|` and answers `value & !mask`.
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
macro_rules! vector_lane {
    ($v:ty, $words:literal, load $load:expr, store $store:expr, zero $zero:expr, or $or:ident, and $and:ident,
        and_not $and_not:expr, xor $xor:ident, any $any:expr) => {
        impl Lane for $v {
            const WORDS: usize = $words;
            #[inline(always)]
            unsafe fn load(p: *const u64) -> Self { $load(p.cast()) }
            #[inline(always)]
            unsafe fn store(self, p: *mut u64) { $store(p.cast(), self) }
            #[inline(always)]
            unsafe fn zero() -> Self { $zero }
            #[inline(always)]
            unsafe fn or(self, other: Self) -> Self { $or(self, other) }
            #[inline(always)]
            unsafe fn and(self, other: Self) -> Self { $and(self, other) }
            #[inline(always)]
            unsafe fn and_not(self, other: Self) -> Self { $and_not(self, other) }
            #[inline(always)]
            unsafe fn xor(self, other: Self) -> Self { $xor(self, other) }
            #[inline(always)]
            unsafe fn any(self) -> bool { $any(self) }
        }
    };
}

#[cfg(target_arch = "aarch64")]
mod vector {
    use super::Lane;
    use core::arch::aarch64::*;
    vector_lane!(uint64x2_t, 2, load vld1q_u64, store vst1q_u64, zero vdupq_n_u64(0), or vorrq_u64, and vandq_u64,
        and_not vbicq_u64, xor veorq_u64, any |v| vgetq_lane_u64::<0>(v) | vgetq_lane_u64::<1>(v) != 0);
    pub(super) type V128 = uint64x2_t;
    pub(super) type Wide = uint64x2_t;
}

#[cfg(target_arch = "x86_64")]
mod vector {
    use super::Lane;
    use core::arch::x86_64::*;
    // `andnot` complements its first operand.
    vector_lane!(__m128i, 2, load _mm_loadu_si128, store _mm_storeu_si128, zero _mm_setzero_si128(), or _mm_or_si128, and _mm_and_si128,
        and_not |v, mask| _mm_andnot_si128(mask, v), xor _mm_xor_si128,
        any |v| _mm_movemask_epi8(_mm_cmpeq_epi8(v, _mm_setzero_si128())) != 0xffff);
    #[cfg(target_feature = "avx2")]
    vector_lane!(__m256i, 4, load _mm256_loadu_si256, store _mm256_storeu_si256, zero _mm256_setzero_si256(), or _mm256_or_si256, and _mm256_and_si256,
        and_not |v, mask| _mm256_andnot_si256(mask, v), xor _mm256_xor_si256,
        any |v| _mm256_testz_si256(v, v) == 0);
    pub(super) type V128 = __m128i;
    #[cfg(target_feature = "avx2")]
    pub(super) type Wide = __m256i;
    #[cfg(not(target_feature = "avx2"))]
    pub(super) type Wide = __m128i;
}

#[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
mod vector {
    pub(super) type V128 = u64;
    pub(super) type Wide = u64;
}

use vector::{Wide, V128};

/// `kernel!(name(sources) |old| new)` is `dst[w] = new` for every word, where `old` is `dst[w]`
/// before it. With `-> bool` the kernel answers whether any word changed.
macro_rules! kernel {
    ($(#[$doc:meta])* $name:ident($($src:ident),+) |$old:ident| $new:expr) => {
        kernel!(@sweep $name false ($($src),+) |$old| $new);
        $(#[$doc])*
        #[inline]
        pub fn $name(dst: &mut [u64], $($src: &[u64]),+) { kernel!(@call $name dst ($($src),+)); }
    };
    ($(#[$doc:meta])* $name:ident($($src:ident),+) -> bool |$old:ident| $new:expr) => {
        kernel!(@sweep $name true ($($src),+) |$old| $new);
        $(#[$doc])*
        #[inline]
        pub fn $name(dst: &mut [u64], $($src: &[u64]),+) -> bool { kernel!(@call $name dst ($($src),+)) }
    };
    (@call $name:ident $dst:ident ($($src:ident),+)) => {{
        let words = $dst.len();
        $(assert!($src.len() == words);)+
        // SAFETY: every row holds `words` words (asserted), and `dst` is borrowed mutably, so no
        // source overlaps it.
        unsafe {
            if words < 4 {
                // Short sets skip the call. Straight-line steps: as a loop, LLVM makes masked
                // vectors of them, which cost several times the words.
                let (dst, mut changed) = ($dst.as_mut_ptr(), 0);
                if words > 0 { changed |= $name::step::<u64>(dst, $($src.as_ptr(),)+ 0); }
                if words > 1 { changed |= $name::step::<u64>(dst, $($src.as_ptr(),)+ 1); }
                if words > 2 { changed |= $name::step::<u64>(dst, $($src.as_ptr(),)+ 2); }
                changed != 0
            } else {
                $name::sweep::<Wide, V128>($dst.as_mut_ptr(), $($src.as_ptr(),)+ words)
            }
        }
    }};
    (@sweep $name:ident $track:literal ($($src:ident),+) |$old:ident| $new:expr) => {
        mod $name {
            use super::Lane;

            /// Writes the `L::WORDS` words from `w` on; the bits they changed when the kernel
            /// reports them, else zero.
            ///
            /// # Safety
            /// `w..w + L::WORDS` is in bounds of every row, and no source overlaps `dst`.
            #[inline(always)]
            pub(super) unsafe fn step<L: Lane>(dst: *mut u64, $($src: *const u64,)+ w: usize) -> L {
                let $old = L::load(dst.add(w));
                $(let $src = L::load($src.add(w));)+
                let new = $new;
                new.store(dst.add(w));
                if $track { new.xor($old) } else { L::zero() }
            }

            /// # Safety
            /// Every row is `words` long, and no source overlaps `dst`.
            pub(super) unsafe fn sweep<W: Lane, N: Lane>(dst: *mut u64, $($src: *const u64,)+ words: usize) -> bool {
                let (mut wide, mut narrow, mut last) = (W::zero(), N::zero(), 0u64);
                let mut w = 0;
                while words - w >= 4 {
                    let mut at = w;
                    w += 4;
                    while at < w {
                        wide = wide.or(step::<W>(dst, $($src,)+ at));
                        at += W::WORDS;
                    }
                }
                while words - w >= N::WORDS {
                    narrow = narrow.or(step::<N>(dst, $($src,)+ w));
                    w += N::WORDS;
                }
                while w < words {
                    last |= step::<u64>(dst, $($src,)+ w);
                    w += 1;
                }
                $track && (wide.any() | narrow.any() | (last != 0))
            }
        }
    };
}

kernel! {
    /// `dst |= src`
    bit_or_assign(src) |old| old.or(src)
}
kernel! {
    /// `dst |= src`; whether `dst` grew.
    bit_or_assign_changed(src) -> bool |old| old.or(src)
}
kernel! {
    /// `dst |= a | b`; whether `dst` grew.
    bit_or2_assign_changed(a, b) -> bool |old| old.or(a).or(b)
}
kernel! {
    /// `dst = a | b`
    bit_or2(a, b) |_old| a.or(b)
}
kernel! {
    /// `dst &= src`
    bit_and_assign(src) |old| old.and(src)
}
kernel! {
    /// `dst &= a | b`
    bit_and_or_assign(a, b) |old| old.and(a.or(b))
}
kernel! {
    /// `dst &= gen | (src & keep)`: a must-analysis meets one predecessor's transfer.
    bit_and_transfer_assign(src, gen, keep) |old| old.and(gen.or(src.and(keep)))
}
kernel! {
    /// `dst &= !kill`
    bit_and_not_assign(kill) |old| old.and_not(kill)
}
kernel! {
    /// `dst |= a & b`
    bit_or_and_assign(a, b) |old| old.or(a.and(b))
}
kernel! {
    /// `dst |= src & !mask_not`
    bit_or_and_not_assign(src, mask_not) |old| old.or(src.and_not(mask_not))
}
kernel! {
    /// `dst |= src & !mask_not`; whether `dst` grew.
    bit_or_and_not_assign_changed(src, mask_not) -> bool |old| old.or(src.and_not(mask_not))
}
kernel! {
    /// `dst = gen | (src & !kill)`; whether `dst` changed.
    bit_transfer_1(src, gen, kill) -> bool |_old| gen.or(src.and_not(kill))
}
kernel! {
    /// `dst = gen | ((a | b) & !kill)`; whether `dst` changed.
    bit_transfer_2(a, b, gen, kill) -> bool |_old| gen.or(a.or(b).and_not(kill))
}
kernel! {
    /// `bit_transfer_1` whose source is `dst` itself (a block that is its own successor).
    bit_transfer_self_1(gen, kill) -> bool |old| gen.or(old.and_not(kill))
}
kernel! {
    /// `bit_transfer_2` with `dst` itself as one of the sources.
    bit_transfer_self_2(other, gen, kill) -> bool |old| gen.or(old.or(other).and_not(kill))
}

/// The rows of a row-major matrix around the one `split_row` lent out.
#[derive(Clone, Copy)]
pub struct OtherRows<'a> {
    before: &'a [u64],
    after: &'a [u64],
    words: usize,
}

impl<'a> OtherRows<'a> {
    /// The row that starts at word `at` of the matrix. Panics when it overlaps the lent one.
    #[inline]
    pub fn at(self, at: usize) -> &'a [u64] {
        if at < self.before.len() {
            &self.before[at..at + self.words]
        } else {
            let at = at - self.before.len() - self.words;
            &self.after[at..at + self.words]
        }
    }
}

/// The row of `words` words that starts at word `at`, mutable beside every other row.
#[inline]
pub fn split_row(matrix: &mut [u64], at: usize, words: usize) -> (&mut [u64], OtherRows<'_>) {
    let (before, rest) = matrix.split_at_mut(at);
    let (row, after) = rest.split_at_mut(words);
    (row, OtherRows { before, after, words })
}

#[cfg(test)]
mod tests {
    use super::*;

    const LENGTHS: [usize; 26] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 31, 32, 33, 63, 64, 65];

    struct Random(u64);
    impl Random {
        fn word(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        /// Dense, sparse, empty and full rows.
        fn row(&mut self, words: usize) -> Vec<u64> {
            let kind = self.word() % 6;
            (0..words).map(|_| match kind {
                0 => 0,
                1 => !0,
                2 => self.word() & self.word() & self.word() & self.word(),
                3 => if self.word() % 8 == 0 { 1 << (self.word() % 64) } else { 0 },
                _ => self.word(),
            }).collect()
        }
    }

    /// Checks one kernel, through its public entry and on each lane set, against `$word`, the same
    /// function of single words.
    macro_rules! check {
        ($name:ident($($src:ident),+), $tracked:literal, |$old:ident| $word:expr) => {{
            let reference = |dst: &[u64], $($src: &[u64]),+| -> (Vec<u64>, bool) {
                let new: Vec<u64> = (0..dst.len()).map(|w| { let ($old, $($src),+) = (dst[w], $($src[w]),+); let _ = $old; $word }).collect();
                let changed = $tracked && new != dst;
                (new, changed)
            };
            let case = |dst: &[u64], $($src: &[u64]),+| {
                let want = reference(dst, $($src),+);
                let what = (stringify!($name), dst.len());
                // the words around the row stay as they are
                let run = |kernel: &dyn Fn(&mut [u64]) -> bool| {
                    let mut buf = vec![0x5a5a; dst.len() + 2];
                    let end = dst.len() + 1;
                    buf[1..end].copy_from_slice(dst);
                    let changed = kernel(&mut buf[1..end]);
                    assert_eq!((buf[0], buf[end]), (0x5a5a, 0x5a5a), "{what:?}");
                    (buf[1..end].to_vec(), changed)
                };
                let public = run(&|d| Answer::changed($name(d, $($src),+)));
                assert_eq!(public, want, "{what:?}");
                // SAFETY: every row has dst's length, and none overlaps it.
                unsafe {
                    assert_eq!(run(&|d| $name::sweep::<Wide, V128>(d.as_mut_ptr(), $($src.as_ptr(),)+ d.len())), want, "wide {what:?}");
                    assert_eq!(run(&|d| $name::sweep::<V128, V128>(d.as_mut_ptr(), $($src.as_ptr(),)+ d.len())), want, "128 {what:?}");
                    assert_eq!(run(&|d| $name::sweep::<u64, u64>(d.as_mut_ptr(), $($src.as_ptr(),)+ d.len())), want, "words {what:?}");
                }
            };
            let mut random = Random(0x9e37_79b9_7f4a_7c15);
            for words in LENGTHS {
                for _ in 0..24 {
                    let dst = random.row(words);
                    $(let $src = random.row(words);)+
                    case(&dst, $(&$src),+);
                    // at the fixpoint, then one bit away from it in the first, middle and last word
                    let (settled, _) = reference(&dst, $(&$src),+);
                    case(&settled, $(&$src),+);
                    for w in [0, words / 2, words.saturating_sub(1)] {
                        if w < words {
                            let mut near = settled.clone();
                            near[w] ^= 1 << (random.word() % 64);
                            case(&near, $(&$src),+);
                        }
                    }
                }
            }
        }};
    }

    /// What a kernel's public entry answers: nothing, or whether a word changed.
    trait Answer { fn changed(self) -> bool; }
    impl Answer for () { fn changed(self) -> bool { false } }
    impl Answer for bool { fn changed(self) -> bool { self } }

    #[test]
    fn every_kernel_matches_its_word_function() {
        check!(bit_or_assign(s), false, |d| d | s);
        check!(bit_or_assign_changed(s), true, |d| d | s);
        check!(bit_or2_assign_changed(a, b), true, |d| d | a | b);
        check!(bit_or2(a, b), false, |d| a | b);
        check!(bit_and_assign(s), false, |d| d & s);
        check!(bit_and_or_assign(a, b), false, |d| d & (a | b));
        check!(bit_and_transfer_assign(s, g, k), false, |d| d & (g | (s & k)));
        check!(bit_and_not_assign(k), false, |d| d & !k);
        check!(bit_or_and_assign(a, b), false, |d| d | (a & b));
        check!(bit_or_and_not_assign(s, m), false, |d| d | (s & !m));
        check!(bit_or_and_not_assign_changed(s, m), true, |d| d | (s & !m));
        check!(bit_transfer_1(s, g, k), true, |d| g | (s & !k));
        check!(bit_transfer_2(a, b, g, k), true, |d| g | ((a | b) & !k));
        check!(bit_transfer_self_1(g, k), true, |d| g | (d & !k));
        check!(bit_transfer_self_2(o, g, k), true, |d| g | ((d | o) & !k));
    }

    #[test]
    fn split_row_lends_one_row_beside_the_others() {
        for words in 1..6 {
            let rows = 4;
            let mut matrix: Vec<u64> = (0..rows * words).map(|w| w as u64).collect();
            let whole = matrix.clone();
            for lent in 0..rows {
                let (row, others) = split_row(&mut matrix, lent * words, words);
                assert_eq!(row, &whole[lent * words..][..words]);
                for other in (0..rows).filter(|&r| r != lent) {
                    assert_eq!(others.at(other * words), &whole[other * words..][..words]);
                }
            }
        }
    }

    #[test]
    #[should_panic]
    fn split_row_refuses_the_lent_row() {
        split_row(&mut [0; 12], 4, 4).1.at(4);
    }

    #[test]
    #[should_panic]
    fn rows_of_different_lengths_are_refused() {
        bit_or_assign(&mut [0; 4], &[0; 5]);
    }
}
