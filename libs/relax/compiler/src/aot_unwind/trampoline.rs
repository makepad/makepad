#![forbid(unsafe_code)]

//! The assembly under the resident unwinder (`runtime.rs`): what captures a panicking frame's
//! registers, the frame a panic is caught in, and the jump to a landing pad.

use super::{Action, Arch, CallSite, FrameKind, Function};
use relax_backend::asm;

/// The section of a resident image that holds its `MKPUNW01` table.
pub(crate) const SECTION: &str = "mkp_unwind";
/// What `Term::Resume` calls.
pub(crate) const RESUME: &str = "__mkp_resume_unwind";
/// The runtime's panic handler, for a program without its own.
pub(crate) const PANIC: &str = "__mkp_panic";
/// The runtime's crate name in an image.
pub(crate) const RUNTIME_CRATE: &str = "mkp_unwind_rt";
/// `runtime.rs`, from the source folder of this crate.
pub(crate) const RUNTIME_SOURCE: &str = "aot_unwind/runtime.rs";

/// The symbol an image binds the lowering's runtime entry `name` to. None: the entry is a
/// routine of the C library's or of compiler_builtins, under its own name.
pub(crate) fn runtime_entry(name: &str) -> Option<&'static str> {
    Some(match name {
        "catch_panic" => "__mkp_catch_panic",
        "panicking" => "__mkp_panicking",
        "rethrow" => "__mkp_rethrow",
        "cannot_unwind" => "__mkp_cannot_unwind",
        "args" => "__mkp_args",
        _ => return None,
    })
}

// The register block is `runtime.rs`'s Registers: pc, fp, sp, lr, gpr[10], fpr[8]. The walker reads
// all of it, so x86-64 zeroes the slots it has no register for.
//
// A capture leaves the block below the caller's frame and calls the walker, which never returns.
// `__mkp_try` keeps no register of its own: the walk restores its caller's from the frames below.
const X64: &str = "
.text
.intel_syntax noprefix
.balign 16
.global __mkp_begin_unwind
__mkp_begin_unwind:
    lea rax, [rsp + 8]
    mov rcx, [rsp]
    sub rsp, 184
    mov [rsp], rcx
    mov [rsp + 8], rbp
    mov [rsp + 16], rax
    mov [rsp + 32], rbx
    mov [rsp + 40], r12
    mov [rsp + 48], r13
    mov [rsp + 56], r14
    mov [rsp + 64], r15
    xor edx, edx
    mov [rsp + 24], rdx
    mov [rsp + 72], rdx
    pxor xmm0, xmm0
    movaps [rsp + 80], xmm0
    movaps [rsp + 96], xmm0
    movaps [rsp + 112], xmm0
    movaps [rsp + 128], xmm0
    movaps [rsp + 144], xmm0
    movaps [rsp + 160], xmm0
    mov rdi, rsp
    call __mkp_unwind_from
    ud2
.balign 16
.global __mkp_resume_unwind
__mkp_resume_unwind:
    lea rax, [rsp + 8]
    mov rcx, [rsp]
    sub rsp, 184
    mov [rsp], rcx
    mov [rsp + 8], rbp
    mov [rsp + 16], rax
    mov [rsp + 32], rbx
    mov [rsp + 40], r12
    mov [rsp + 48], r13
    mov [rsp + 56], r14
    mov [rsp + 64], r15
    xor edx, edx
    mov [rsp + 24], rdx
    mov [rsp + 72], rdx
    pxor xmm0, xmm0
    movaps [rsp + 80], xmm0
    movaps [rsp + 96], xmm0
    movaps [rsp + 112], xmm0
    movaps [rsp + 128], xmm0
    movaps [rsp + 144], xmm0
    movaps [rsp + 160], xmm0
    mov rdi, rsp
    call __mkp_unwind_continue
    ud2
.balign 16
.global __mkp_land
__mkp_land:
    mov rax, [rdi]
    mov rbp, [rdi + 8]
    mov rsp, [rdi + 16]
    mov rbx, [rdi + 32]
    mov r12, [rdi + 40]
    mov r13, [rdi + 48]
    mov r14, [rdi + 56]
    mov r15, [rdi + 64]
    jmp rax
.balign 16
.global __mkp_try
__mkp_try:
    push rbp
    mov rbp, rsp
    mov rax, rdi
    mov rdi, rsi
    call rax
.global __mkp_try_return
__mkp_try_return:
    xor eax, eax
    pop rbp
    ret
.global __mkp_try_caught
__mkp_try_caught:
    mov eax, 1
    pop rbp
    ret
.global __mkp_try_end
__mkp_try_end:
";

const ARM64: &str = "
.text
.balign 16
.global __mkp_begin_unwind
__mkp_begin_unwind:
    mov x9, sp
    sub sp, sp, #176
    stp x30, x29, [sp]
    stp x9, x30, [sp, #16]
    stp x19, x20, [sp, #32]
    stp x21, x22, [sp, #48]
    stp x23, x24, [sp, #64]
    stp x25, x26, [sp, #80]
    stp x27, x28, [sp, #96]
    stp d8, d9, [sp, #112]
    stp d10, d11, [sp, #128]
    stp d12, d13, [sp, #144]
    stp d14, d15, [sp, #160]
    mov x0, sp
    bl __mkp_unwind_from
    brk #1
.balign 16
.global __mkp_resume_unwind
__mkp_resume_unwind:
    mov x9, sp
    sub sp, sp, #176
    stp x30, x29, [sp]
    stp x9, x30, [sp, #16]
    stp x19, x20, [sp, #32]
    stp x21, x22, [sp, #48]
    stp x23, x24, [sp, #64]
    stp x25, x26, [sp, #80]
    stp x27, x28, [sp, #96]
    stp d8, d9, [sp, #112]
    stp d10, d11, [sp, #128]
    stp d12, d13, [sp, #144]
    stp d14, d15, [sp, #160]
    mov x0, sp
    bl __mkp_unwind_continue
    brk #1
.balign 16
.global __mkp_land
__mkp_land:
    ldp x16, x29, [x0]
    ldp x9, x30, [x0, #16]
    ldp x19, x20, [x0, #32]
    ldp x21, x22, [x0, #48]
    ldp x23, x24, [x0, #64]
    ldp x25, x26, [x0, #80]
    ldp x27, x28, [x0, #96]
    ldp d8, d9, [x0, #112]
    ldp d10, d11, [x0, #128]
    ldp d12, d13, [x0, #144]
    ldp d14, d15, [x0, #160]
    mov sp, x9
    br x16
.balign 16
.global __mkp_try
__mkp_try:
    stp x29, x30, [sp, #-16]!
    mov x29, sp
    mov x9, x0
    mov x0, x1
    blr x9
.global __mkp_try_return
__mkp_try_return:
    mov w0, #0
    ldp x29, x30, [sp], #16
    ret
.global __mkp_try_caught
__mkp_try_caught:
    mov w0, #1
    ldp x29, x30, [sp], #16
    ret
.global __mkp_try_end
__mkp_try_end:
";

/// The assembled entries, and the symbol whose frame each unwind record describes. The records'
/// `fn_start_off` is from that symbol.
pub(crate) fn object(arch: Arch) -> Result<(asm::Output, Vec<(&'static str, Function)>), String> {
    let (target, source) = match arch {
        Arch::X64SysV => (asm::TargetArch::X64, X64),
        Arch::Arm64SysV => (asm::TargetArch::Arm64, ARM64),
        Arch::Arm64Darwin => return Err("the unwind trampolines are ELF only".into()),
    };
    let object = asm::assemble(target, asm::Format::Elf, asm::Kind::Object, &[asm::Piece::Text(source.into())], &[], false)
        .map_err(|e| format!("unwind trampolines, line {}: {}", e.line, e.msg))?;
    let at = |name: &str| object.defs.iter().find(|d| d.name == name).map(|d| d.offset).ok_or_else(|| format!("no trampoline {name}"));
    let start = at("__mkp_try")?;
    let call_len = if arch == Arch::X64SysV { 1 } else { 4 };
    let catch = Function {
        fn_start_off: 0, fn_len: at("__mkp_try_end")? - start, fp_offset: 0, kind: FrameKind::StandardFp,
        saved: Vec::new(), staged: Vec::new(),
        sites: vec![CallSite {
            call_off: at("__mkp_try_return")? - start - call_len, call_len,
            action: Action::Catch(at("__mkp_try_caught")? - start),
        }],
    };
    Ok((object, vec![("__mkp_try", catch)]))
}
