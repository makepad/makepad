//! Static policy for both newly assembled code and cached bytes: relax_backend's
//! `asm::policy` for a function (one policy for these, audited `asm!` leaves and the cache),
//! the call symbols authorized by the contract's table, and the size limit.
#![forbid(unsafe_code)]

use super::key::{StableSymRef, SYM_CALL};
use super::verify::{Assembled, MAX_CODE_BYTES};
use relax_backend::asm::{self, policy};

pub(super) fn check(a: &Assembled, syms: &[StableSymRef]) -> Result<(), String> {
    if a.code.is_empty() || a.code.len() > MAX_CODE_BYTES {
        return Err(format!("invalid code size: {} bytes", a.code.len()));
    }
    let fixups: Vec<policy::Fixup> = a.fixups.iter()
        .map(|f| policy::Fixup { at: f.at, kind: f.kind, addend: f.addend, call: syms.get(f.sym as usize).is_some_and(|s| s.kind == SYM_CALL) })
        .collect();
    policy::check(asm::Arch::host(), &a.code, &fixups, policy::Kind::Function).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::verify::{assemble_source, SymFixup, VerifyFailure};
    use relax_backend::asm::FixKind;

    #[test]
    fn reject_raw_instructions_even_after_ret() {
        #[cfg(target_arch = "aarch64")]
        let bad = [
            ".word 0xd4000001", ".word 0xd4000002", ".word 0xd4000003", // svc, hvc, smc
            ".word 0xd61f0000", ".word 0xd63f0000", ".word 0xd65f0000", // br, blr, ret x0
            ".word 0xd4200000", ".word 0xd4400000", ".word 0xd51b4400", // brk, hlt, msr
            ".word 0xd50b7520", ".word 0xffffffff", ".byte 0x00", // ic, unknown, truncated
        ];
        #[cfg(not(target_arch = "aarch64"))]
        let bad = [
            ".byte 15,5", ".byte 15,52", ".byte 205,128", // syscall, sysenter, int
            ".byte 255,224", ".byte 255,208", ".byte 207", // jmp rax, call rax, iretd
            ".byte 204", ".byte 244", ".byte 15,48", ".byte 15,174,16", // int3, hlt, wrmsr, ldmxcsr
            ".byte 15,174,56", ".byte 15", // clflush, truncated
        ];
        for raw in bad {
            let got = assemble_source(&format!("ret\n{raw}\n"), &[]);
            assert!(matches!(got, Err(VerifyFailure::StaticPolicyViolation(_))), "{raw}: {got:?}");
        }
    }

    #[test]
    fn branches_and_relocations_cannot_change_the_instruction_stream() {
        #[cfg(target_arch = "aarch64")]
        let bad = ["b 1f\n1:", "mov x30, x1\nret", "bl 1f\n1: ret"];
        #[cfg(not(target_arch = "aarch64"))]
        let bad = [
            "jmp 1f\n1:", "push rax\nret", "call 1f\n1: ret", "mov qword ptr [rsp], rax\nret",
            // Jump into a mov immediate containing the two bytes of a syscall.
            ".byte 235,1,184,15,5,0,0,195",
            "jz 1f\npush rax\n1: ret",
        ];
        for src in bad {
            let got = assemble_source(&format!("{src}\n"), &[]);
            assert!(matches!(got, Err(VerifyFailure::StaticPolicyViolation(_))), "{src}: {got:?}");
        }
        let mut a = assemble_source("ret\n", &[]).unwrap();
        a.fixups.push(SymFixup { at: 0, sym: 0, kind: FixKind::Abs32, addend: 0 });
        assert!(check(&a, &[StableSymRef::new(0, "test", SYM_CALL)]).is_err());
    }

    #[test]
    fn only_a_direct_call_field_can_be_patched() {
        #[cfg(target_arch = "aarch64")]
        let src = "stp x29, x30, [sp, #-16]!\nbl @SYM_0\nldp x29, x30, [sp], #16\nret\n";
        #[cfg(not(target_arch = "aarch64"))]
        let src = "sub rsp, 8\ncall @SYM_0\nadd rsp, 8\nret\n";
        let syms = [StableSymRef::new(0, "demo::helper", SYM_CALL)];
        let mut a = assemble_source(src, &syms).unwrap();
        a.fixups[0].addend = 1;
        assert!(check(&a, &syms).is_err());
        a.fixups[0].addend = 0;
        a.fixups[0].at -= 1;
        assert!(check(&a, &syms).is_err());
    }
}
