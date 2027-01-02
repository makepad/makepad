//! Compact `#![no_std]` integer-only compiler builtins for Relax AOT bare-metal kernels.
//!
//! Strictly GPR/integer-only: zero SIMD instructions, zero host runtime calls, and zero floats
//! but for the conversions of 128-bit integers to them, which only code with floats can call.
//! Exported with `#[no_mangle] pub unsafe extern "C"` so both lowered `SymKind::Rt` calls
//! and kernel `extern "C"` declarations resolve directly to target code.

#![no_std]

#[no_mangle]
pub unsafe extern "C" fn memcpy(dst: *mut u8, src: *const u8, n: usize) -> *mut u8 {
    let mut i = 0usize;
    if ((dst as usize) | (src as usize)) & 7 == 0 {
        let words = n & !7;
        while i < words {
            *(dst.add(i) as *mut u64) = *(src.add(i) as *const u64);
            i += 8;
        }
    }
    while i < n {
        *dst.add(i) = *src.add(i);
        i += 1;
    }
    dst
}

#[no_mangle]
pub unsafe extern "C" fn memmove(dst: *mut u8, src: *const u8, n: usize) -> *mut u8 {
    let d = dst as usize;
    let s = src as usize;
    if d == s || n == 0 {
        return dst;
    }
    if d < s || d >= s.wrapping_add(n) {
        return memcpy(dst, src, n);
    }
    let mut i = n;
    while i != 0 {
        i -= 1;
        *dst.add(i) = *src.add(i);
    }
    dst
}

#[no_mangle]
pub unsafe extern "C" fn memset(dst: *mut u8, c: i32, n: usize) -> *mut u8 {
    let byte = c as u8;
    let mut i = 0usize;
    if (dst as usize) & 7 == 0 && n >= 8 {
        let word = (byte as u64).wrapping_mul(0x0101_0101_0101_0101);
        let words = n & !7;
        while i < words {
            *(dst.add(i) as *mut u64) = word;
            i += 8;
        }
    }
    while i < n {
        *dst.add(i) = byte;
        i += 1;
    }
    dst
}

#[no_mangle]
pub unsafe extern "C" fn memcmp(a: *const u8, b: *const u8, n: usize) -> i32 {
    let mut i = 0usize;
    while i < n {
        let ca = *a.add(i);
        let cb = *b.add(i);
        if ca != cb {
            return (ca as i32) - (cb as i32);
        }
        i += 1;
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn bcmp(a: *const u8, b: *const u8, n: usize) -> i32 {
    memcmp(a, b, n)
}

#[no_mangle]
pub unsafe extern "C" fn strlen(s: *const u8) -> usize {
    let mut n = 0usize;
    while *s.add(n) != 0 {
        n += 1;
    }
    n
}

#[inline(always)]
fn lz128(x: u128) -> u32 {
    let hi = (x >> 64) as u64;
    if hi != 0 {
        hi.leading_zeros()
    } else {
        64 + (x as u64).leading_zeros()
    }
}

#[no_mangle]
pub unsafe extern "C" fn __udivmodti4(a: u128, b: u128, rem: *mut u128) -> u128 {
    if b == 0 {
        if !rem.is_null() {
            *rem = 0;
        }
        return 0;
    }
    if a < b {
        if !rem.is_null() {
            *rem = a;
        }
        return 0;
    }
    if (a >> 64) == 0 && (b >> 64) == 0 {
        let a64 = a as u64;
        let b64 = b as u64;
        let q = a64 / b64;
        let r = a64 % b64;
        if !rem.is_null() {
            *rem = r as u128;
        }
        return q as u128;
    }
    let shift = lz128(b) - lz128(a);
    let mut divisor = b << shift;
    let mut remainder = a;
    let mut quotient = 0u128;
    let mut steps = shift + 1;
    while steps != 0 {
        steps -= 1;
        quotient <<= 1;
        if remainder >= divisor {
            remainder = remainder.wrapping_sub(divisor);
            quotient |= 1;
        }
        divisor >>= 1;
    }
    if !rem.is_null() {
        *rem = remainder;
    }
    quotient
}

#[no_mangle]
pub unsafe extern "C" fn __udivti3(a: u128, b: u128) -> u128 {
    __udivmodti4(a, b, core::ptr::null_mut())
}

#[no_mangle]
pub unsafe extern "C" fn __umodti3(a: u128, b: u128) -> u128 {
    let mut rem = 0u128;
    __udivmodti4(a, b, &mut rem);
    rem
}

#[no_mangle]
pub unsafe extern "C" fn __divti3(a: i128, b: i128) -> i128 {
    let aneg = a < 0;
    let bneg = b < 0;
    let au = if aneg { (a as u128).wrapping_neg() } else { a as u128 };
    let bu = if bneg { (b as u128).wrapping_neg() } else { b as u128 };
    let q = __udivmodti4(au, bu, core::ptr::null_mut());
    if aneg != bneg {
        q.wrapping_neg() as i128
    } else {
        q as i128
    }
}

#[no_mangle]
pub unsafe extern "C" fn __modti3(a: i128, b: i128) -> i128 {
    let aneg = a < 0;
    let bneg = b < 0;
    let au = if aneg { (a as u128).wrapping_neg() } else { a as u128 };
    let bu = if bneg { (b as u128).wrapping_neg() } else { b as u128 };
    let mut rem = 0u128;
    __udivmodti4(au, bu, &mut rem);
    if aneg {
        rem.wrapping_neg() as i128
    } else {
        rem as i128
    }
}

#[inline(always)]
fn mul64_wide(a: u64, b: u64) -> (u64, u64) {
    let a0 = a & 0xFFFF_FFFF;
    let a1 = a >> 32;
    let b0 = b & 0xFFFF_FFFF;
    let b1 = b >> 32;

    let p00 = a0.wrapping_mul(b0);
    let p01 = a0.wrapping_mul(b1);
    let p10 = a1.wrapping_mul(b0);
    let p11 = a1.wrapping_mul(b1);

    let mid1 = (p00 >> 32).wrapping_add(p01 & 0xFFFF_FFFF).wrapping_add(p10 & 0xFFFF_FFFF);
    let lo = (p00 & 0xFFFF_FFFF) | (mid1 << 32);
    let hi = p11
        .wrapping_add(p01 >> 32)
        .wrapping_add(p10 >> 32)
        .wrapping_add(mid1 >> 32);
    (lo, hi)
}

#[no_mangle]
pub unsafe extern "C" fn __multi3(a: i128, b: i128) -> i128 {
    let au = a as u128;
    let bu = b as u128;
    let alo = au as u64;
    let ahi = (au >> 64) as u64;
    let blo = bu as u64;
    let bhi = (bu >> 64) as u64;
    let (lo, mut hi) = mul64_wide(alo, blo);
    hi = hi.wrapping_add(alo.wrapping_mul(bhi)).wrapping_add(ahi.wrapping_mul(blo));
    (((hi as u128) << 64) | (lo as u128)) as i128
}

/// Internal Relax Rust-ABI dispatch for 128-bit division/remainder (`SymKind::Rt("divrem128")`).
/// `mode` bit 0 = rem (0=div, 1=rem), bit 1 = signed (0=unsigned, 1=signed).
pub fn __relax_divrem128(mode: u64, alo: u64, ahi: u64, blo: u64, bhi: u64) -> u128 {
    let a = ((ahi as u128) << 64) | (alo as u128);
    let b = ((bhi as u128) << 64) | (blo as u128);
    unsafe {
        match mode & 3 {
            0 => __udivti3(a, b),
            1 => __umodti3(a, b),
            2 => __divti3(a as i128, b as i128) as u128,
            _ => __modti3(a as i128, b as i128) as u128,
        }
    }
}

/// Internal Relax Rust-ABI dispatch for byte-slice/string equality (`SymKind::Rt("str_eq")`).
pub unsafe fn __relax_str_eq(a: *const u8, an: usize, b: *const u8, bn: usize) -> bool {
    if an != bn {
        return false;
    }
    memcmp(a, b, an) == 0
}

#[path = "../../core/wide_float.rs"]
mod wide_float;

/// `u128 as f32`, and `i128 as f32` if `signed`: the low half, then the high.
#[no_mangle]
pub extern "C" fn wide_f32(signed: u64, lo: u64, hi: u64) -> f32 {
    f32::from_bits(wide_float::wide_float_bits(signed, lo, hi, 24, 127) as u32)
}

/// `wide_f32` for `f64`.
#[no_mangle]
pub extern "C" fn wide_f64(signed: u64, lo: u64, hi: u64) -> f64 {
    f64::from_bits(wide_float::wide_float_bits(signed, lo, hi, 53, 1023))
}
