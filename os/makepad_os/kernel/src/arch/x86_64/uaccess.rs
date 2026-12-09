//! Faultable integer accesses from the kernel to lower-half addresses. The IDT resumes a
//! failed access at its own recovery instruction. Only the no-demand load may run under a lock.

use core::arch::global_asm;
use core::sync::atomic::{fence, Ordering};

pub const EFAULT: i32 = -14;
pub const EAGAIN_FAULT: i32 = -11;
pub const VA_LOW_END: u64 = 0x0000_8000_0000_0000;
const PF_WRITE: u64 = 1 << 1;
const PF_RSVD: u64 = 1 << 3;
const PF_INSTR: u64 = 1 << 4;
const PF_ACCESS_MASK: u64 = PF_WRITE | PF_RSVD | PF_INSTR;

global_asm!(
    r#"
    .pushsection .text.uaccess, "ax", @progbits
    .global __mkp_uaccess_u32_demand, __mkp_uaccess_u32_load_pc, __mkp_uaccess_u32_fixup_pc
    .balign 16
__mkp_uaccess_u32_demand:
__mkp_uaccess_u32_load_pc:
    mov eax, dword ptr [rdi]
    mov dword ptr [rsi], eax
    xor eax, eax
    ret
__mkp_uaccess_u32_fixup_pc:
    mov eax, {efault}
    ret

    .global __mkp_uaccess_u32_nodemand, __mkp_uaccess_u32_nodemand_load_pc, __mkp_uaccess_u32_nodemand_fixup_pc
    .balign 16
__mkp_uaccess_u32_nodemand:
__mkp_uaccess_u32_nodemand_load_pc:
    mov eax, dword ptr [rdi]
    mov dword ptr [rsi], eax
    xor eax, eax
    ret
__mkp_uaccess_u32_nodemand_fixup_pc:
    mov eax, {again}
    ret

    .global __mkp_uaccess_copy_from_user, __mkp_uaccess_copy_from_user_start, __mkp_uaccess_copy_from_user_end, __mkp_uaccess_copy_from_user_fixup
    .balign 16
__mkp_uaccess_copy_from_user:
    mov rcx, rdx
    cld
__mkp_uaccess_copy_from_user_start:
    rep movsb
__mkp_uaccess_copy_from_user_end:
    xor eax, eax
    ret
__mkp_uaccess_copy_from_user_fixup:
    mov eax, {efault}
    ret

    .global __mkp_uaccess_copy_to_user, __mkp_uaccess_copy_to_user_start, __mkp_uaccess_copy_to_user_end, __mkp_uaccess_copy_to_user_fixup
    .balign 16
__mkp_uaccess_copy_to_user:
    mov rcx, rdx
    cld
__mkp_uaccess_copy_to_user_start:
    rep movsb
__mkp_uaccess_copy_to_user_end:
    xor eax, eax
    ret
__mkp_uaccess_copy_to_user_fixup:
    mov eax, {efault}
    ret
    .popsection
    "#,
    efault = const EFAULT,
    again = const EAGAIN_FAULT,
);

extern "C" {
    fn __mkp_uaccess_u32_demand(addr: usize, out: *mut u32) -> i32;
    fn __mkp_uaccess_u32_nodemand(addr: usize, out: *mut u32) -> i32;
    fn __mkp_uaccess_copy_from_user(dst: *mut u8, src: *const u8, len: usize) -> i32;
    fn __mkp_uaccess_copy_to_user(dst: *mut u8, src: *const u8, len: usize) -> i32;
    static __mkp_uaccess_u32_load_pc: u8;
    static __mkp_uaccess_u32_fixup_pc: u8;
    static __mkp_uaccess_u32_nodemand_load_pc: u8;
    static __mkp_uaccess_u32_nodemand_fixup_pc: u8;
    static __mkp_uaccess_copy_from_user_start: u8;
    static __mkp_uaccess_copy_from_user_end: u8;
    static __mkp_uaccess_copy_from_user_fixup: u8;
    static __mkp_uaccess_copy_to_user_start: u8;
    static __mkp_uaccess_copy_to_user_end: u8;
    static __mkp_uaccess_copy_to_user_fixup: u8;
}

pub(crate) fn user_range_ok(addr: usize, len: usize) -> bool {
    addr != 0 && (addr as u64).checked_add(len as u64).is_some_and(|end| end <= VA_LOW_END)
}

/// Read a naturally aligned futex word with acquire ordering. Enable demand paging only
/// outside locks, where a fault may enter the VMM.
pub unsafe fn try_read_user_u32(addr: usize, allow_demand_page: bool) -> Result<u32, i32> {
    if addr & 3 != 0 || !user_range_ok(addr, 4) {
        return Err(EFAULT);
    }
    let mut value = 0;
    let rc = if allow_demand_page { __mkp_uaccess_u32_demand(addr, &mut value) } else { __mkp_uaccess_u32_nodemand(addr, &mut value) };
    if rc != 0 {
        return Err(rc);
    }
    fence(Ordering::Acquire);
    Ok(value)
}

/// Copy into a kernel buffer. On failure clear the entire destination, including any prefix
/// already copied. The buffers must be disjoint and the caller must permit demand paging.
#[allow(dead_code)]
pub unsafe fn try_copy_from_user(dst: &mut [u8], user_src: usize) -> Result<(), i32> {
    if dst.is_empty() {
        return Ok(());
    }
    if !user_range_ok(user_src, dst.len()) || __mkp_uaccess_copy_from_user(dst.as_mut_ptr(), user_src as *const u8, dst.len()) != 0 {
        dst.fill(0);
        return Err(EFAULT);
    }
    Ok(())
}

/// Copy from a kernel buffer. A fault can leave a written prefix. The buffers must be
/// disjoint and the caller must permit demand paging.
#[allow(dead_code)]
pub unsafe fn try_copy_to_user(user_dst: usize, src: &[u8]) -> Result<(), i32> {
    if src.is_empty() {
        return Ok(());
    }
    if !user_range_ok(user_dst, src.len()) || __mkp_uaccess_copy_to_user(user_dst as *mut u8, src.as_ptr(), src.len()) != 0 {
        return Err(EFAULT);
    }
    Ok(())
}

pub fn lookup_fixup_no_demand(rip: u64, error_code: u64) -> Option<u64> {
    (error_code & PF_ACCESS_MASK == 0 && rip == &raw const __mkp_uaccess_u32_nodemand_load_pc as u64)
        .then_some(&raw const __mkp_uaccess_u32_nodemand_fixup_pc as u64)
}

pub fn lookup_fixup_demand(rip: u64, error_code: u64) -> Option<u64> {
    // Both operands can be lower-half addresses. The access type identifies which faulted.
    match error_code & PF_ACCESS_MASK {
        0 if rip == &raw const __mkp_uaccess_u32_load_pc as u64 => Some(&raw const __mkp_uaccess_u32_fixup_pc as u64),
        0 if (&raw const __mkp_uaccess_copy_from_user_start as u64..&raw const __mkp_uaccess_copy_from_user_end as u64).contains(&rip) => {
            Some(&raw const __mkp_uaccess_copy_from_user_fixup as u64)
        }
        PF_WRITE if (&raw const __mkp_uaccess_copy_to_user_start as u64..&raw const __mkp_uaccess_copy_to_user_end as u64).contains(&rip) => {
            Some(&raw const __mkp_uaccess_copy_to_user_fixup as u64)
        }
        _ => None,
    }
}

pub fn lookup_fixup_gp(rip: u64) -> Option<u64> {
    if rip == &raw const __mkp_uaccess_u32_load_pc as u64 {
        Some(&raw const __mkp_uaccess_u32_fixup_pc as u64)
    } else {
        lookup_fixup_no_demand(rip, 0)
    }
}
