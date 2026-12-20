//! Wasm AOT bindings for Relax's vector intrinsics. The shared web core
//! supplies the aligned v128 storage and both architecture module names.

impl crate::fmt::Debug for v128 {
    fn fmt(&self, f: &mut crate::fmt::Formatter<'_>) -> crate::fmt::Result {
        f.debug_tuple("v128").field(&self.0).finish()
    }
}

pub const fn u32x4(a: u32, b: u32, c: u32, d: u32) -> v128 {
    v128([a as i32, b as i32, c as i32, d as i32])
}

pub const fn u8x16(a: u8, b: u8, c: u8, d: u8, e: u8, f: u8, g: u8, h: u8,
                   i: u8, j: u8, k: u8, l: u8, m: u8, n: u8, o: u8, p: u8) -> v128 {
    // SAFETY: both representations are 16 bytes with every bit pattern valid.
    unsafe { crate::mem::transmute([a, b, c, d, e, f, g, h, i, j, k, l, m, n, o, p]) }
}

// SAFETY: the vector arguments and results are 128 bits. The literal
// selectors and lane widths follow core::intrinsics_vx.
pub fn u32x4_add(a: v128, b: v128) -> v128 {
    unsafe { crate::intrinsics_vx::vx_binary(a, b, 0, 32) }
}

pub fn i32x4_add(a: v128, b: v128) -> v128 { u32x4_add(a, b) }

pub fn i32x4_dot_i16x8(a: v128, b: v128) -> v128 {
    unsafe { crate::intrinsics_vx::vx_binary(a, b, 23, 16) }
}

pub fn u16x8_extend_low_u8x16(a: v128) -> v128 {
    unsafe { crate::intrinsics_vx::vx_binary(a, v128([0; 4]), 17, 8) }
}

pub fn u16x8_extend_high_u8x16(a: v128) -> v128 {
    unsafe { crate::intrinsics_vx::vx_binary(a, v128([0; 4]), 18, 8) }
}

pub fn u16x8_extadd_pairwise_u8x16(a: v128) -> v128 {
    unsafe {
        let mask: v128 = crate::intrinsics_vx::vx_splat(255, 16);
        let low: v128 = crate::intrinsics_vx::vx_binary(a, mask, 6, 16);
        crate::intrinsics_vx::vx_binary(low, crate::intrinsics_vx::vx_unary(a, 2, 16, 8), 0, 16)
    }
}

pub fn u32x4_extadd_pairwise_u16x8(a: v128) -> v128 {
    unsafe {
        let mask: v128 = crate::intrinsics_vx::vx_splat(65535, 32);
        let low: v128 = crate::intrinsics_vx::vx_binary(a, mask, 6, 32);
        u32x4_add(low, crate::intrinsics_vx::vx_unary(a, 2, 32, 16))
    }
}

pub fn u32x4_shl(a: v128, n: u32) -> v128 {
    let n = n & 31;
    v128([a.0[0] << n, a.0[1] << n, a.0[2] << n, a.0[3] << n])
}

pub fn u8x16_splat(x: u8) -> v128 {
    unsafe { crate::intrinsics_vx::vx_splat(x as u64, 8) }
}

/// SAFETY: p must be readable for 16 bytes. No alignment is required.
pub unsafe fn v128_load(p: *const v128) -> v128 {
    unsafe { crate::intrinsics_vx::vx_load(p as *const u8) }
}

pub fn u8x16_bitmask(x: v128) -> u16 {
    unsafe { crate::intrinsics_vx::vx_mask(x, 8) as u16 }
}

pub fn u8x16_eq(a: v128, b: v128) -> v128 {
    unsafe { crate::intrinsics_vx::vx_binary(a, b, 10, 8) }
}

pub fn v128_and(a: v128, b: v128) -> v128 {
    unsafe { crate::intrinsics_vx::vx_binary(a, b, 6, 8) }
}

pub fn v128_or(a: v128, b: v128) -> v128 {
    unsafe { crate::intrinsics_vx::vx_binary(a, b, 7, 8) }
}
