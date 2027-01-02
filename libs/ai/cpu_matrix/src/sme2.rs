//! macOS only. Keep the entire private-ZA region in one assembly statement.
use crate::{backend::Product, CpuMatrixCaps, StorageEncoding};
use alloc::vec::Vec;
use core::{arch::asm, ffi::{c_char, c_int, c_void, CStr}};

#[allow(unsafe_code)]
fn feature(name: &CStr) -> bool {
    // SAFETY: Darwin's sysctlbyname uses size_t for both lengths.
    unsafe extern "C" {
        fn sysctlbyname(name: *const c_char, old: *mut c_void, len: *mut usize,
            new: *mut c_void, new_len: usize) -> c_int;
    }
    let mut value: c_int = 0;
    let mut len = size_of::<c_int>();
    // SAFETY: name is terminated. The writable integer and its size remain
    // live across the synchronous query. A null new value makes it read-only.
    let result = unsafe {
        sysctlbyname(name.as_ptr(), (&raw mut value).cast(), &mut len, core::ptr::null_mut(), 0)
    };
    result == 0 && len == size_of::<c_int>() && value == 1
}

pub(crate) fn probe(caps: CpuMatrixCaps) -> CpuMatrixCaps {
    CpuMatrixCaps {
        sme: feature(c"hw.optional.arm.FEAT_SME"),
        sme2: feature(c"hw.optional.arm.FEAT_SME2"),
        sme_f32f32: feature(c"hw.optional.arm.SME_F32F32") ||
            feature(c"hw.optional.arm.FEAT_SME_F32F32"),
        sme_f16f16: feature(c"hw.optional.arm.FEAT_SME_F16F16"),
        sme_i16i64: feature(c"hw.optional.arm.FEAT_SME_I16I64"),
        ..caps
    }
}

#[allow(unsafe_code)]
pub(crate) fn svl_bytes() -> usize {
    let len: usize;
    // SAFETY: detect() has checked macOS SME, SME2 and F32F32 support.
    // RDSVL is valid outside streaming mode and only writes its GPR.
    unsafe {
        asm!(".arch_extension sme", "rdsvl {}, #1", out(reg) len,
            options(nostack, nomem, preserves_flags));
    }
    len
}

pub(crate) fn multiply(product: &mut Product<'_>) -> bool {
    let (a, b, [m, n, k], out) = product.operands();
    let (ptr, encoding) = b.raw();
    if m == 1 || n == 1 || encoding != StorageEncoding::F32 { return false }
    let lanes = crate::detect().svl_bytes / 4;
    if lanes == 0 { return false }
    for i in (0..m).step_by(lanes) {
        for j in (0..n).step_by(lanes) {
            let rows = lanes.min(m - i);
            let cols = lanes.min(n - j);
            if !tile(&a[i * k..], ptr.wrapping_add(j * k * 4), &mut out[i * n + j..],
                rows, cols, k, n) {
                // A caller owns ZA. Recompute the whole output with NEON.
                return false;
            }
        }
    }
    true
}

#[allow(unsafe_code)]
#[inline(never)]
fn tile(a: &[f32], b: *const u8, out: &mut [f32], rows: usize, cols: usize,
    k: usize, n: usize) -> bool {
    let busy: usize;
    // SAFETY: multiply reached this leaf with a nonzero, probed SME2 SVL
    // and F32 FMOPA support. Product checked the full F32 matrices. From
    // these tile origins A and B span rows and cols complete K-word rows,
    // respectively. p2 masks K tails, p0/p1 mask tile edges, and each
    // output store covers cols words at stride n in the exclusive result.
    //
    // Enter only with SM and ZA off and no lazy-save block (TPIDR2_EL0 null,
    // AAPCS64 6.6.3: a non-null block is a caller's, even when SVCR is zero),
    // preserving any dormant or active ZA by declining the tile. x14 stays
    // zero past both checks, so it reports the refusal. The only streaming
    // exit is SMSTOP. No calls, spills or FPCR changes occur inside. Save
    // FPSR explicitly. The C clobber set covers x0-x17, all V/Z aliases
    // (including v8-v15), predicates and FFR across the mode switches.
    unsafe {
        asm!(
            ".arch_extension sme",
            "mrs x14, svcr",
            "cbnz x14, 9f",
            "mrs x14, tpidr2_el0",
            "cbnz x14, 9f",
            "mrs x15, fpsr",
            "smstart",
            "zero {{za}}",
            "whilelo p0.s, xzr, x3",
            "whilelo p1.s, xzr, x4",
            "mov x8, #0",
            // Read two panels into horizontal slices of ZA1 and ZA2.
            "2:",
            "whilelo p2.s, x8, x5",
            "cntp x9, p2, p2.s",
            "add x10, x0, x8, lsl #2",
            "mov w12, #0",
            "3:",
            "ld1w {{za1h.s[w12, 0]}}, p2/z, [x10]",
            "add x10, x10, x5, lsl #2",
            "add w12, w12, #1",
            "cmp x12, x3",
            "b.lo 3b",
            "add x10, x1, x8, lsl #2",
            "mov w12, #0",
            "4:",
            "ld1w {{za2h.s[w12, 0]}}, p2/z, [x10]",
            "add x10, x10, x5, lsl #2",
            "add w12, w12, #1",
            "cmp x12, x4",
            "b.lo 4b",
            // Vertical slices provide both column vectors for each K.
            "mov w12, #0",
            "5:",
            "mova z0.s, p0/m, za1v.s[w12, 0]",
            "mova z1.s, p1/m, za2v.s[w12, 0]",
            "fmopa za0.s, p0/m, p1/m, z0.s, z1.s",
            "add w12, w12, #1",
            "cmp x12, x9",
            "b.lo 5b",
            "add x8, x8, x9",
            "cmp x8, x5",
            "b.lo 2b",
            "mov w12, #0",
            "mov x10, x2",
            "6:",
            "st1w {{za0h.s[w12, 0]}}, p1, [x10]",
            "add x10, x10, x6, lsl #2",
            "add w12, w12, #1",
            "cmp x12, x3",
            "b.lo 6b",
            "smstop",
            "msr fpsr, x15",
            "9:",
            in("x0") a.as_ptr(), in("x1") b, in("x2") out.as_mut_ptr(),
            in("x3") rows, in("x4") cols, in("x5") k, in("x6") n,
            lateout("x14") busy, clobber_abi("C"), options(nostack),
        );
    }
    busy == 0
}

/// A [m, k] times packed weights. False when this thread's vector length differs from the
/// panels' or a caller owns ZA: the output is then to be computed again.
pub(crate) fn multiply_packed(a: &[f32], panels: &[f32], [n, k, lanes]: [usize; 3],
    scratch: &mut Vec<f32>, out: &mut [f32]) -> bool {
    if crate::detect().svl_bytes / 4 != lanes { return false }
    let wide = 2 * lanes;
    scratch.resize(wide * k, 0.0);
    for (a, out) in a.chunks(wide * k).zip(out.chunks_mut(wide * n)) {
        let rows = a.len() / k;
        if !pack(a, scratch, rows, k, lanes) { return false }
        for (j, panel) in panels.chunks_exact(wide * k).enumerate() {
            if !panel_product(scratch, panel, &mut out[j * wide..], rows, wide.min(n - j * wide), k, n) {
                return false;
            }
        }
    }
    true
}

/// Transposes up to 2 * lanes rows of A into [k, 2 * lanes], zeros past the last row.
#[allow(unsafe_code)]
#[inline(never)]
fn pack(a: &[f32], out: &mut [f32], rows: usize, k: usize, lanes: usize) -> bool {
    // The loops below test at their end, so each runs at least once.
    assert!(rows > 0 && k > 0 && lanes > 0
        && a.len() == rows * k && rows <= 2 * lanes && out.len() == 2 * lanes * k);
    let busy: usize;
    // SAFETY: multiply_packed found a nonzero SME2 SVL of `lanes` words. The lengths above
    // bound the loads (rows of k words, tails masked by p2) and the stores (two full vectors
    // per K). Entry checks, mode switches and clobbers as in `tile`.
    unsafe {
        asm!(
            ".arch_extension sme",
            "mrs x14, svcr",
            "cbnz x14, 9f",
            "mrs x14, tpidr2_el0",
            "cbnz x14, 9f",
            "mrs x15, fpsr",
            "smstart",
            "ptrue p0.s",
            "mov x8, #0",
            "mov x11, x2",
            "2:",
            "whilelo p2.s, x8, x4",
            "cntp x9, p2, p2.s",
            "zero {{za}}",
            // The first `lanes` rows into ZA0, the rest into ZA1.
            "add x10, x0, x8, lsl #2",
            "mov x13, #0",
            "3:",
            "cmp x13, x5",
            "b.hs 4f",
            "mov w12, w13",
            "ld1w {{za0h.s[w12, 0]}}, p2/z, [x10]",
            "b 5f",
            "4:",
            "sub w12, w13, w5",
            "ld1w {{za1h.s[w12, 0]}}, p2/z, [x10]",
            "5:",
            "add x10, x10, x4, lsl #2",
            "add x13, x13, #1",
            "cmp x13, x3",
            "b.lo 3b",
            "mov w12, #0",
            "6:",
            "st1w {{za0v.s[w12, 0]}}, p0, [x11]",
            "st1w {{za1v.s[w12, 0]}}, p0, [x11, x5, lsl #2]",
            "add x11, x11, x5, lsl #3",
            "add w12, w12, #1",
            "cmp x12, x9",
            "b.lo 6b",
            "add x8, x8, x9",
            "cmp x8, x4",
            "b.lo 2b",
            "smstop",
            "msr fpsr, x15",
            "9:",
            in("x0") a.as_ptr(), in("x2") out.as_mut_ptr(), in("x3") rows, in("x4") k, in("x5") lanes,
            lateout("x14") busy, clobber_abi("C"), options(nostack),
        );
    }
    busy == 0
}

/// One packed A panel times one packed weight panel. The four ZA tiles hold the quarters of the
/// result: consecutive FMOPAs into one tile would wait for each other.
#[allow(unsafe_code)]
#[inline(never)]
fn panel_product(a: &[f32], b: &[f32], out: &mut [f32], rows: usize, cols: usize, k: usize, n: usize) -> bool {
    assert!(k > 0 && a.len() == b.len() && a.len() % k == 0 && rows > 0 && cols <= n
        && cols <= a.len() / k && rows <= a.len() / k && out.len() >= (rows - 1) * n + cols);
    let busy: usize;
    // SAFETY: Both panels hold k steps of two full vectors. The stores cover `cols` words
    // (p1 and p2 mask the two halves) of `rows` rows at stride n, inside `out` by the check
    // above. Entry checks, mode switches and clobbers as in `tile`.
    unsafe {
        asm!(
            ".arch_extension sme",
            "mrs x14, svcr",
            "cbnz x14, 9f",
            "mrs x14, tpidr2_el0",
            "cbnz x14, 9f",
            "mrs x15, fpsr",
            "smstart",
            "zero {{za}}",
            "ptrue p0.s",
            "cntw x11",
            "whilelo p1.s, xzr, x4",
            "whilelo p2.s, x11, x4",
            "mov x8, x0",
            "mov x9, x1",
            "mov x10, x5",
            "2:",
            "ld1w {{z0.s}}, p0/z, [x8]",
            "ld1w {{z1.s}}, p0/z, [x8, #1, mul vl]",
            "ld1w {{z2.s}}, p0/z, [x9]",
            "ld1w {{z3.s}}, p0/z, [x9, #1, mul vl]",
            "addvl x8, x8, #2",
            "addvl x9, x9, #2",
            "fmopa za0.s, p0/m, p0/m, z0.s, z2.s",
            "fmopa za1.s, p0/m, p0/m, z0.s, z3.s",
            "fmopa za2.s, p0/m, p0/m, z1.s, z2.s",
            "fmopa za3.s, p0/m, p0/m, z1.s, z3.s",
            "subs x10, x10, #1",
            "b.ne 2b",
            "mov x10, x2",
            "mov x13, #0",
            "3:",
            "cmp x13, x11",
            "b.hs 4f",
            "mov w12, w13",
            "st1w {{za0h.s[w12, 0]}}, p1, [x10]",
            "st1w {{za1h.s[w12, 0]}}, p2, [x10, x11, lsl #2]",
            "b 5f",
            "4:",
            "sub w12, w13, w11",
            "st1w {{za2h.s[w12, 0]}}, p1, [x10]",
            "st1w {{za3h.s[w12, 0]}}, p2, [x10, x11, lsl #2]",
            "5:",
            "add x10, x10, x6, lsl #2",
            "add x13, x13, #1",
            "cmp x13, x3",
            "b.lo 3b",
            "smstop",
            "msr fpsr, x15",
            "9:",
            in("x0") a.as_ptr(), in("x1") b.as_ptr(), in("x2") out.as_mut_ptr(),
            in("x3") rows, in("x4") cols, in("x5") k, in("x6") n,
            lateout("x14") busy, clobber_abi("C"), options(nostack),
        );
    }
    busy == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::Weights;
    use alloc::vec;

    /// A caller's lazy-save block may stand while SVCR is zero: every kernel declines and leaves
    /// the block, and the public products still come out right.
    #[allow(unsafe_code)]
    #[test]
    fn a_callers_lazy_save_block_is_left_alone() {
        #[repr(C, align(16))]
        struct Block([u64; 2]);
        struct Standing(Block);
        impl Drop for Standing {
            fn drop(&mut self) {
                // SAFETY: Null is this thread's state outside the test.
                unsafe { asm!(".arch_extension sme", "msr tpidr2_el0, xzr", options(nomem, nostack, preserves_flags)) }
            }
        }
        let lanes = crate::detect().svl_bytes / 4;
        if lanes == 0 { return }
        let [m, n, k] = [3, 2 * lanes + 1, 5];
        let a: Vec<f32> = (0..m * k).map(|i| (i % 7) as f32 - 3.0).collect();
        let b: Vec<f32> = (0..n * k).map(|i| (i % 13) as f32 - 6.0).collect();
        let want: Vec<f32> = (0..m * n).map(|i| (0..k).map(|j| a[i / n * k + j] * b[i % n * k + j]).sum()).collect();
        let packed = crate::PackedF32::new(b.clone(), n, k).unwrap();
        let mut panel = vec![7.0; 2 * lanes * k];
        let (mut dense, mut wide) = (vec![0.0; m * n], vec![0.0; m * n]);
        let mut scratch = Vec::new();

        // A null save buffer: nothing to save, but the block is the caller's.
        let standing = Standing(Block([0; 2]));
        let block = &raw const standing.0;
        // SAFETY: The aligned block outlives its registration, which `Standing` ends.
        unsafe { asm!(".arch_extension sme", "msr tpidr2_el0, {}", in(reg) block, options(nostack, preserves_flags)) }
        let ran = [
            tile(&a, b.as_ptr().cast(), &mut dense, m, lanes, k, n),
            pack(&a, &mut panel, m, k, lanes),
            panel_product(&vec![1.0; 2 * lanes * k], &vec![1.0; 2 * lanes * k], &mut wide, m, 2 * lanes, k, n),
        ];
        let untouched = panel.iter().all(|v| *v == 7.0) && dense.iter().chain(&wide).all(|v| *v == 0.0);
        crate::gemm_f32(&a, &b, [m, n, k], &mut dense).unwrap();
        crate::gemm_packed_f32(&a, &packed, &mut scratch, &mut wide).unwrap();
        let left: *const Block;
        // SAFETY: Reads this thread's register.
        unsafe { asm!(".arch_extension sme", "mrs {}, tpidr2_el0", out(reg) left, options(nomem, nostack, preserves_flags)) }
        drop(standing);
        assert_eq!((ran, untouched, left), ([false; 3], true, block));
        assert_eq!((&dense, &wide), (&want, &want));
        assert!(pack(&a, &mut panel, m, k, lanes), "the block is gone");
    }

    #[test]
    fn host_fmopa_edges() {
        let lanes = crate::detect().svl_bytes / 4;
        if lanes == 0 {
            let mut out = [0.0; 4];
            let mut p = Product::new(&[1.; 4], Weights::F32(&[2.; 4]), [2, 2, 2], &mut out).unwrap();
            assert!(!multiply(&mut p));
            assert_eq!(out, [0.0; 4]);
            return;
        }
        let [m, n, k] = [lanes + 1, 2 * lanes + 3, 2 * lanes + 1];
        let a: alloc::vec::Vec<_> = (0..m * k).map(|i| (i % 7) as f32 - 3.0).collect();
        let b: alloc::vec::Vec<_> = (0..n * k).map(|i| (i % 13) as f32 - 6.0).collect();
        let mut out = vec![f32::NAN; m * n];
        let mut p = Product::new(&a, Weights::F32(&b), [m, n, k], &mut out).unwrap();
        assert!(multiply(&mut p));
        for (i, dst) in out.iter().enumerate() {
            let expected: f32 = (0..k).map(|j| a[i / n * k + j] * b[i % n * k + j]).sum();
            assert_eq!(*dst, expected);
        }
    }
}
