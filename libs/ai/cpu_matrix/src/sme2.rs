//! macOS only. Keep the entire private-ZA region in one assembly statement.
use crate::{backend::Product, CpuMatrixCaps, StorageEncoding};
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
    // Enter only with SM and ZA off, preserving any dormant or active ZA
    // and its lazy-save state by declining the tile. The only streaming
    // exit is SMSTOP. No calls, spills or FPCR changes occur inside. Save
    // FPSR explicitly. The C clobber set covers x0-x17, all V/Z aliases
    // (including v8-v15), predicates and FFR across the mode switches.
    unsafe {
        asm!(
            ".arch_extension sme",
            "mrs x14, svcr",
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::Weights;
    use alloc::vec;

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
