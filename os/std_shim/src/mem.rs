//! The memory and string primitives the compiler emits calls to.
//!
//! Short lengths take two overlapping loads and stores; longer ones a `rep` string
//! instruction, which x86-64 processors run at memory speed. Nothing here may be compiled
//! into a call to itself: the crate is `no_builtins`, and the copies are written out.

use core::ffi::{c_char, c_int, c_void};

/// Copies up to 32 bytes, all loads before all stores, so the ranges may overlap.
#[inline(always)]
unsafe fn copy_short(dst: *mut u8, src: *const u8, len: usize) {
    if len >= 16 {
        let (a, b) = ((src as *const u128).read_unaligned(), (src.add(len - 16) as *const u128).read_unaligned());
        (dst as *mut u128).write_unaligned(a);
        (dst.add(len - 16) as *mut u128).write_unaligned(b);
    } else if len >= 8 {
        let (a, b) = ((src as *const u64).read_unaligned(), (src.add(len - 8) as *const u64).read_unaligned());
        (dst as *mut u64).write_unaligned(a);
        (dst.add(len - 8) as *mut u64).write_unaligned(b);
    } else if len >= 4 {
        let (a, b) = ((src as *const u32).read_unaligned(), (src.add(len - 4) as *const u32).read_unaligned());
        (dst as *mut u32).write_unaligned(a);
        (dst.add(len - 4) as *mut u32).write_unaligned(b);
    } else if len >= 2 {
        let (a, b) = ((src as *const u16).read_unaligned(), (src.add(len - 2) as *const u16).read_unaligned());
        (dst as *mut u16).write_unaligned(a);
        (dst.add(len - 2) as *mut u16).write_unaligned(b);
    } else if len == 1 {
        dst.write(src.read());
    }
}

#[inline(always)]
unsafe fn copy_forward(dst: *mut u8, src: *const u8, len: usize) {
    #[cfg(target_arch = "x86_64")]
    core::arch::asm!("rep movsb", inout("rcx") len => _, inout("rdi") dst => _, inout("rsi") src => _, options(nostack, preserves_flags));
    #[cfg(target_arch = "aarch64")]
    {
        let mut at = 0;
        while at + 16 <= len {
            (dst.add(at) as *mut u128).write_unaligned((src.add(at) as *const u128).read_unaligned());
            at += 16;
        }
        while at + 8 <= len {
            (dst.add(at) as *mut u64).write_unaligned((src.add(at) as *const u64).read_unaligned());
            at += 8;
        }
        while at < len {
            dst.add(at).write(src.add(at).read());
            at += 1;
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn memcpy(dst: *mut c_void, src: *const c_void, len: usize) -> *mut c_void {
    if len <= 32 {
        copy_short(dst as *mut u8, src as *const u8, len);
    } else {
        copy_forward(dst as *mut u8, src as *const u8, len);
    }
    dst
}

#[no_mangle]
pub unsafe extern "C" fn memmove(dst: *mut c_void, src: *const c_void, len: usize) -> *mut c_void {
    let (d, s) = (dst as *mut u8, src as *const u8);
    if len <= 32 {
        copy_short(d, s, len);
    } else if (d as usize).wrapping_sub(s as usize) >= len {
        // The destination starts below the source or past its end: front to back is safe.
        copy_forward(d, s, len);
    } else {
        // Back to front, eight bytes at a time; the first bytes (the last to go) one by one.
        let mut at = len;
        while at >= 8 {
            at -= 8;
            (d.add(at) as *mut u64).write_unaligned((s.add(at) as *const u64).read_unaligned());
        }
        while at > 0 {
            at -= 1;
            d.add(at).write(s.add(at).read());
        }
    }
    dst
}

/// The block `dc zva` zeroes, from `DCZID_EL0`: `None` where the instruction is prohibited
/// (`DZP`) or the block is smaller than the 16-byte stores that lead up to it.
#[cfg(any(test, target_arch = "aarch64"))]
fn zva_block(dczid: u64) -> Option<usize> {
    let block = 4usize << (dczid & 15);
    (dczid & 1 << 4 == 0 && block >= 16).then_some(block)
}

/// Zeroes the start of a long range by whole `dc zva` blocks and returns how many bytes are
/// done, 0 where that does not apply. `dc zva` faults on Device memory and with the MMU off.
/// This library runs only behind the MMU, and the kernel maps the lower half as Normal memory
/// alone: device windows, and the upper-half direct map beside them, take the plain stores.
///
/// # Safety
/// `dst..dst + len` must be writable.
#[cfg(target_arch = "aarch64")]
unsafe fn zero_blocks(dst: *mut u8, len: usize) -> usize {
    const LOWER_HALF_END: usize = 1 << 48;
    // Apple cores stall about 100 ns on `dc zva` of a line they just stored to, which a small
    // buffer zeroed over and over would pay each time. From a page up the blocks win it back.
    const MIN: usize = 4096;
    if len < MIN || !(dst as usize).checked_add(len).is_some_and(|end| end <= LOWER_HALF_END) {
        return 0;
    }
    let dczid: u64;
    core::arch::asm!("mrs {}, dczid_el0", out(reg) dczid, options(nomem, nostack, preserves_flags));
    let Some(block) = zva_block(dczid) else { return 0 };
    let head = (dst as usize).wrapping_neg() & (block - 1);
    if len < head + block {
        return 0;
    }
    // The last store may reach into the first block, never past it.
    let mut at = 0;
    while at < head {
        (dst.add(at) as *mut u128).write_unaligned(0);
        at += 16;
    }
    at = head;
    while len - at >= block {
        core::arch::asm!("dc zva, {}", in(reg) dst.add(at), options(nostack, preserves_flags));
        at += block;
    }
    at
}

#[no_mangle]
pub unsafe extern "C" fn memset(dst: *mut c_void, value: c_int, len: usize) -> *mut c_void {
    let d = dst as *mut u8;
    let byte = value as u8;
    if len <= 32 {
        let wide = u128::from_ne_bytes([byte; 16]);
        if len >= 16 {
            (d as *mut u128).write_unaligned(wide);
            (d.add(len - 16) as *mut u128).write_unaligned(wide);
        } else if len >= 8 {
            (d as *mut u64).write_unaligned(wide as u64);
            (d.add(len - 8) as *mut u64).write_unaligned(wide as u64);
        } else if len >= 4 {
            (d as *mut u32).write_unaligned(wide as u32);
            (d.add(len - 4) as *mut u32).write_unaligned(wide as u32);
        } else if len >= 2 {
            (d as *mut u16).write_unaligned(wide as u16);
            (d.add(len - 2) as *mut u16).write_unaligned(wide as u16);
        } else if len == 1 {
            d.write(byte);
        }
    } else {
        #[cfg(target_arch = "x86_64")]
        core::arch::asm!("rep stosb", inout("rcx") len => _, inout("rdi") d => _, in("al") byte, options(nostack, preserves_flags));
        #[cfg(target_arch = "aarch64")]
        {
            let wide = u128::from_ne_bytes([byte; 16]);
            let mut at = if byte == 0 { zero_blocks(d, len) } else { 0 };
            while at + 16 <= len {
                (d.add(at) as *mut u128).write_unaligned(wide);
                at += 16;
            }
            while at + 8 <= len {
                (d.add(at) as *mut u64).write_unaligned(wide as u64);
                at += 8;
            }
            while at < len {
                d.add(at).write(byte);
                at += 1;
            }
        }
    }
    dst
}

/// The fortified `memset` of a C library built with checks: the destination's size was
/// checked by the caller's compiler.
#[no_mangle]
pub unsafe extern "C" fn __memset_chk(dst: *mut c_void, value: c_int, len: usize, _dst_len: usize) -> *mut c_void {
    memset(dst, value, len)
}

#[no_mangle]
pub unsafe extern "C" fn memcmp(a: *const c_void, b: *const c_void, len: usize) -> c_int {
    let (a, b) = (a as *const u8, b as *const u8);
    let mut at = 0;
    // Eight bytes at a time while they are equal, then the first byte that differs.
    while at + 8 <= len {
        if (a.add(at) as *const u64).read_unaligned() != (b.add(at) as *const u64).read_unaligned() {
            break;
        }
        at += 8;
    }
    while at < len {
        let (x, y) = (a.add(at).read(), b.add(at).read());
        if x != y {
            return c_int::from(x) - c_int::from(y);
        }
        at += 1;
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn bcmp(a: *const c_void, b: *const c_void, len: usize) -> c_int {
    memcmp(a, b, len)
}

#[no_mangle]
pub unsafe extern "C" fn strlen(text: *const c_char) -> usize {
    let mut len = 0;
    while text.add(len).read() != 0 {
        len += 1;
    }
    len
}

#[no_mangle]
pub unsafe extern "C" fn strnlen(text: *const c_char, max_len: usize) -> usize {
    let mut len = 0;
    while len < max_len && text.add(len).read() != 0 {
        len += 1;
    }
    len
}

#[cfg(all(test, feature = "self-tests"))]
mod tests {
    use super::*;

    #[test]
    fn zva_block_follows_dczid() {
        assert_eq!(zva_block(4), Some(64));
        assert_eq!(zva_block(9), Some(2048));
        assert_eq!(zva_block(2), Some(16));
        assert_eq!(zva_block(1), None, "smaller than a store");
        assert_eq!(zva_block(1 << 4 | 4), None, "prohibited");
    }

    #[test]
    fn memset_fills_its_range_and_nothing_else() {
        let mut buf = [0u8; 4608];
        for value in [0, 0x5A] {
            for start in 0..130 {
                for len in (0..100).chain([255, 256, 1023]).chain(4080..4170) {
                    buf.fill(0xEE);
                    // SAFETY: the range lies inside `buf`.
                    unsafe { memset(buf[start..].as_mut_ptr() as *mut c_void, value, len) };
                    assert!(buf[start..start + len].iter().all(|&b| b == value as u8), "{value} at {start} for {len}");
                    assert!(buf[..start].iter().chain(&buf[start + len..]).all(|&b| b == 0xEE), "outside {start} for {len}");
                }
            }
        }
    }
}
