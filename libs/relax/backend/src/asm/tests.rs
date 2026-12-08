//! Target-independent tests of the assembler core (template pieces, lexing, labels,
//! directives, expressions). Encoder tests live in tests_x64.rs / tests_arm64.rs.
use super::*;

#[test]
fn template_pieces() {
    let names = vec![("x".to_string(), 1u32)];
    let p = parse_template(&["mov {}, {x:e}", "add {0}, {{1}}"], &names, 1, 2, false).unwrap();
    assert_eq!(p, vec![Piece::Op(0, None), Piece::Text(", ".into()), Piece::Op(1, Some('e')), Piece::Text("\nadd ".into()), Piece::Op(0, None), Piece::Text(", {1}".into())].into_iter().skip(0).collect::<Vec<_>>()[..].iter().cloned().map(|x| x).collect::<Vec<_>>().into_iter().fold(vec![Piece::Text("mov ".into())], |mut a, x| { a.push(x); a }));
    assert!(parse_template(&["{2}"], &[], 0, 2, false).is_err());
    assert!(parse_template(&["}"], &[], 0, 0, false).is_err());
}

#[cfg(feature = "cross-backends")]
#[test]
fn asm_cross_arch_word_is_4_bytes_for_arm64_on_x64() {
    let a64 = assemble(
        TargetArch::Arm64,
        Format::Elf,
        Kind::Object,
        &[Piece::Text(".data\n.word 0x12345678\n".into())],
        &[],
        false,
    )
    .unwrap();
    let a64_data = a64.sections.iter().find(|s| s.name == ".data").unwrap();
    assert_eq!(a64_data.bytes, vec![0x78, 0x56, 0x34, 0x12]);

    let x64 = assemble(
        TargetArch::X64,
        Format::Elf,
        Kind::Object,
        &[Piece::Text(".data\n.word 0x1234\n".into())],
        &[],
        false,
    )
    .unwrap();
    let x64_data = x64.sections.iter().find(|s| s.name == ".data").unwrap();
    assert_eq!(x64_data.bytes, vec![0x34, 0x12]);
}

#[cfg(any(not(target_arch = "aarch64"), feature = "cross-backends"))]
mod slice_3a_x64 {
    use super::*;
    use std::process::Command;

    static CLANG_COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    fn elf_sections(b: &[u8]) -> Vec<(String, Vec<u8>)> {
        let u16at = |o: usize| u16::from_le_bytes([b[o], b[o + 1]]) as usize;
        let u32at = |o: usize| u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]) as usize;
        let u64at = |o: usize| u64::from_le_bytes(b[o..o + 8].try_into().unwrap()) as usize;
        let shoff = u64at(0x28);
        let shentsize = u16at(0x3A);
        let shnum = u16at(0x3C);
        let shstrndx = u16at(0x3E);
        let sh = |i: usize| shoff + i * shentsize;
        let stroff = u64at(sh(shstrndx) + 0x18);
        let mut out = Vec::new();
        for i in 0..shnum {
            let name_off = u32at(sh(i));
            let mut e = stroff + name_off;
            while b[e] != 0 {
                e += 1;
            }
            let name = String::from_utf8_lossy(&b[stroff + name_off..e]).into_owned();
            let ty = u32at(sh(i) + 4);
            let off = u64at(sh(i) + 0x18);
            let size = u64at(sh(i) + 0x20);
            if ty == 1 {
                out.push((name, b[off..off + size].to_vec()));
            }
        }
        out
    }

    fn clang_assemble_x64(src: &str, section: &str) -> Option<Vec<u8>> {
        if !Command::new("clang").arg("--version").output().is_ok_and(|o| o.status.success()) {
            return None;
        }
        let dir = std::env::temp_dir();
        let pid = std::process::id();
        let n = CLANG_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let sp = dir.join(format!("relax_3a_{}_{}.s", pid, n));
        let op = dir.join(format!("relax_3a_{}_{}.o", pid, n));
        std::fs::write(&sp, src).unwrap();
        let out = Command::new("clang")
            .args(["-c", "-x", "assembler", "--target=x86_64-unknown-linux-gnu", "-o"])
            .arg(&op)
            .arg(&sp)
            .output()
            .unwrap();
        let _ = std::fs::remove_file(&sp);
        assert!(out.status.success(), "clang failed:\n{}\nsrc:\n{}", String::from_utf8_lossy(&out.stderr), src);
        let data = std::fs::read(&op).unwrap();
        let _ = std::fs::remove_file(&op);
        let secs = elf_sections(&data);
        Some(secs.into_iter().find(|(nm, _)| nm == section).map(|(_, b)| b).unwrap_or_default())
    }

    #[test]
    fn asm_if_else_endif_idt_stubs_match_llvm() {
        // Test .ifdef / .ifndef / .elseif / .else / nested skipped branches first.
        let cond_src = r#"
            .set FOO, 1
            .ifdef FOO
                .byte 0x11
            .else
                totally_invalid_skipped_opcode ???
            .endif
            .ifndef BAR
                .if (2 == 3) && (1 == 1)
                    .byte 0xFF
                    .if 1
                        bad_nested_skipped
                    .endif
                .elseif (2 != 3) && ((4 == 4) || (0 == 1))
                    .byte 0x22
                .else
                    .byte 0xEE
                .endif
            .endif
        "#;
        let out = assemble(TargetArch::X64, Format::Elf, Kind::Global, &[Piece::Text(cond_src.into())], &[], false).unwrap();
        assert_eq!(out.sections[0].bytes, vec![0x11, 0x22]);

        // Test all 256 IDT stubs from os/makepad_os/kernel/src/arch/x86_64/idt.rs byte-for-byte vs clang.
        let pieces = parse_template(
            &[
                ".if ({n} == 8) || ({n} == 10) || ({n} == 11) || ({n} == 12) || ({n} == 13) || ({n} == 14) || ({n} == 17) || ({n} == 21) || ({n} == 29) || ({n} == 30)",
                ".else",
                "push 0",
                ".endif",
                "push {n}",
                "jmp {common}",
            ],
            &[("n".into(), 0), ("common".into(), 1)],
            0,
            2,
            false,
        )
        .unwrap();

        let mut clang_src = String::from(".intel_syntax noprefix\n");
        let mut ours_all: Vec<Vec<u8>> = Vec::with_capacity(256);
        for n in 0u32..=255 {
            let out = assemble(
                TargetArch::X64,
                Format::Elf,
                Kind::Global,
                &pieces,
                &[Arg::Const(n as i128), Arg::Sym(SymRef::Name("common_trap_entry".into()))],
                false,
            )
            .unwrap_or_else(|e| panic!("vector {n}: {e}"));
            let b = out.sections[0].bytes.clone();
            let has_err = matches!(n, 8 | 10..=14 | 17 | 21 | 29 | 30);
            if has_err {
                assert_ne!(&b[..2], &[0x6A, 0x00], "vector {n} must not push dummy 0");
            } else {
                assert_eq!(&b[..2], &[0x6A, 0x00], "vector {n} must push dummy 0");
            }
            ours_all.push(b);
            clang_src.push_str(&format!(
                ".section s{n},\"ax\"\n\
                 .if ({n} == 8) || ({n} == 10) || ({n} == 11) || ({n} == 12) || ({n} == 13) || ({n} == 14) || ({n} == 17) || ({n} == 21) || ({n} == 29) || ({n} == 30)\n\
                 .else\n\
                 push 0\n\
                 .endif\n\
                 push {n}\n\
                 jmp common_trap_entry\n"
            ));
        }

        if Command::new("clang").arg("--version").output().is_ok_and(|o| o.status.success()) {
            let dir = std::env::temp_dir();
            let pid = std::process::id();
            let uniq = CLANG_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let sp = dir.join(format!("relax_idt_{}_{}.s", pid, uniq));
            let op = dir.join(format!("relax_idt_{}_{}.o", pid, uniq));
            std::fs::write(&sp, &clang_src).unwrap();
            let status = Command::new("clang")
                .args(["-c", "-x", "assembler", "--target=x86_64-unknown-linux-gnu", "-o"])
                .arg(&op)
                .arg(&sp)
                .output()
                .unwrap();
            let _ = std::fs::remove_file(&sp);
            assert!(status.status.success(), "clang failed: {}", String::from_utf8_lossy(&status.stderr));
            let data = std::fs::read(&op).unwrap();
            let _ = std::fs::remove_file(&op);
            let secs = elf_sections(&data);
            for n in 0usize..256 {
                let want = &secs.iter().find(|(nm, _)| nm == &format!("s{n}")).unwrap().1;
                assert_eq!(ours_all[n], *want, "IDT stub vector {n} mismatch vs clang");
            }
        }
    }

    #[test]
    fn asm_x64_privileged_oracle_vs_llvm() {
        let intel_cases: &[&str] = &[
            "in al, dx",
            "in ax, dx",
            "in eax, dx",
            "in al, 0x92",
            "in ax, 0x92",
            "in eax, 0x92",
            "out dx, al",
            "out dx, ax",
            "out dx, eax",
            "out 0x92, al",
            "out 0x92, ax",
            "out 0x92, eax",
            "mov rax, cr0",
            "mov rbx, cr2",
            "mov rcx, cr3",
            "mov rdx, cr4",
            "mov r8, cr0",
            "mov rax, cr8",
            "mov r15, cr8",
            "mov cr0, rax",
            "mov cr3, rdi",
            "mov cr4, rsi",
            "mov cr8, r9",
            "mov ax, cs",
            "mov r8w, cs",
            "mov eax, cs",
            "mov r8d, cs",
            "mov rax, cs",
            "mov r8, cs",
            "mov word ptr [rdi], ds",
            "mov [rdi], ds",
            "mov ds, ax",
            "mov es, bx",
            "mov ss, cx",
            "mov fs, dx",
            "mov gs, r8w",
            "mov ds, eax",
            "mov ds, rax",
            "mov ds, word ptr [rdi]",
            "mov ds, [rdi]",
            "lgdt [rdi]",
            "lidt [rdi]",
            "sgdt [rdi]",
            "sidt [rdi]",
            "lgdt [r8 + 0x10]",
            "ltr ax",
            "ltr r8w",
            "ltr word ptr [rdi]",
            "ltr [rdi]",
            "str ax",
            "str r8w",
            "str eax",
            "str rax",
            "str r8",
            "str word ptr [rdi]",
            "str [rdi]",
            "invlpg [rdi]",
            "invlpg [r12 + 0x1000]",
            "retfq",
        ];
        let att_cases: &[&str] = &[
            "inb %dx, %al",
            "inw %dx, %ax",
            "inl %dx, %eax",
            "inb $0x92, %al",
            "outb %al, %dx",
            "outw %ax, %dx",
            "outl %eax, %dx",
            "outb %al, $0x92",
            "movq %cr0, %rax",
            "movq %rdi, %cr3",
            "movq %cr4, %r8",
            "movw %ax, %ds",
            "movw %cs, %ax",
            "lgdt (%rdi)",
            "lidt (%rdi)",
            "ltr %ax",
            "str %ax",
            "invlpg (%rdi)",
            "lretq",
        ];

        let run_suite = |cases: &[&str], att: bool| {
            let mut clang_src = String::from(if att { ".att_syntax prefix\n" } else { ".intel_syntax noprefix\n" });
            let mut ours_list = Vec::with_capacity(cases.len());
            for (i, ins) in cases.iter().enumerate() {
                let out = assemble(TargetArch::X64, Format::Elf, Kind::Global, &[Piece::Text((*ins).into())], &[], att)
                    .unwrap_or_else(|e| panic!("failed to assemble `{ins}` (att={att}): {e}"));
                ours_list.push(out.sections[0].bytes.clone());
                clang_src.push_str(&format!(".section s{i},\"ax\"\n{ins}\n"));
            }
            if Command::new("clang").arg("--version").output().is_ok_and(|o| o.status.success()) {
                let dir = std::env::temp_dir();
                let pid = std::process::id();
                let uniq = CLANG_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let sp = dir.join(format!("relax_priv_{}_{}.s", pid, uniq));
                let op = dir.join(format!("relax_priv_{}_{}.o", pid, uniq));
                std::fs::write(&sp, &clang_src).unwrap();
                let res = Command::new("clang")
                    .args(["-c", "-x", "assembler", "--target=x86_64-unknown-linux-gnu", "-o"])
                    .arg(&op)
                    .arg(&sp)
                    .output()
                    .unwrap();
                let _ = std::fs::remove_file(&sp);
                assert!(res.status.success(), "clang failed: {}", String::from_utf8_lossy(&res.stderr));
                let data = std::fs::read(&op).unwrap();
                let _ = std::fs::remove_file(&op);
                let secs = elf_sections(&data);
                for (i, ins) in cases.iter().enumerate() {
                    let want = &secs.iter().find(|(nm, _)| nm == &format!("s{i}")).unwrap().1;
                    assert_eq!(ours_list[i], *want, "`{ins}` (att={att}) mismatch: ours={:02x?} clang={:02x?}", ours_list[i], want);
                }
            }
        };
        run_suite(intel_cases, false);
        run_suite(att_cases, true);
    }

    #[test]
    fn smp_trampoline_bytes_verified() {
        // Read the real smp.rs from this checkout and extract AP_TRAMPOLINE_16_32 and the global_asm! .code64 tail.
        let smp_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../os/makepad_os/kernel/src/arch/x86_64/smp.rs");
        let smp_src = std::fs::read_to_string(&smp_path).expect("read smp.rs");

        // Extract AP_TRAMPOLINE_16_32 bytes from smp.rs
        let arr_start = smp_src.find("const AP_TRAMPOLINE_16_32: [u8; 96] = [").expect("AP_TRAMPOLINE_16_32");
        let body_start = smp_src[arr_start..].find('[').unwrap() + arr_start;
        let body_start = smp_src[body_start + 1..].find('[').unwrap() + body_start + 2;
        let body_end = smp_src[body_start..].find("];").unwrap() + body_start;
        let mut preamble = Vec::new();
        for line in smp_src[body_start..body_end].lines() {
            let code = line.split("//").next().unwrap_or("");
            for tok in code.split(',') {
                let t = tok.trim();
                if let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
                    preamble.push(u8::from_str_radix(hex, 16).unwrap());
                }
            }
        }
        assert_eq!(preamble.len(), 96, "AP_TRAMPOLINE_16_32 must be 96 bytes");

        // Verify mailbox offsets & jump targets encoded in AP_TRAMPOLINE_16_32:
        // lgdtl 0x80A0 at offset 0x12..0x14
        assert_eq!(u16::from_le_bytes([preamble[0x12], preamble[0x13]]), 0x80A0);
        // ljmpl $0x08, $0x8026 at offset 0x20..0x26
        assert_eq!(u32::from_le_bytes(preamble[0x20..0x24].try_into().unwrap()), 0x8026);
        assert_eq!(u16::from_le_bytes([preamble[0x24], preamble[0x25]]), 0x0008);
        // movl 0x8F00, %eax (ApBootMailbox::pml4_phys) at offset 0x3C..0x40
        assert_eq!(u32::from_le_bytes(preamble[0x3C..0x40].try_into().unwrap()), 0x8F00);
        // ljmpl $0x18, $0x8060 at offset 0x5A..0x60
        assert_eq!(u32::from_le_bytes(preamble[0x5A..0x5E].try_into().unwrap()), 0x8060);
        assert_eq!(u16::from_le_bytes([preamble[0x5E], preamble[0x5F]]), 0x0018);

        // Extract the global_asm! .code64 tail from smp.rs and assemble with Relax!
        let asm_marker = "global_asm!(\n    r#\"";
        let asm_start = smp_src.find(asm_marker).expect("global_asm! in smp.rs") + asm_marker.len();
        let asm_end = smp_src[asm_start..].find("\"#,").unwrap() + asm_start;
        let tail_asm = &smp_src[asm_start..asm_end];
        assert!(!tail_asm.contains(".code16") && !tail_asm.contains(".code32"), "smp.rs global_asm! must be 64-bit only");

        let out = assemble(TargetArch::X64, Format::Elf, Kind::Object, &[Piece::Text(tail_asm.into())], &[], true)
            .expect("Relax must assemble smp.rs .code64 tail");
        let tail_sec = out.sections.iter().find(|s| s.name == ".rodata.ap_trampoline").unwrap();
        assert_eq!(tail_sec.bytes.len(), 70);

        let mut combined = preamble.clone();
        combined.extend_from_slice(&tail_sec.bytes);
        assert_eq!(combined.len(), 166);

        // Compare combined 166 bytes byte-for-byte against clang assembling the full original .code16/.code32/.code64 source!
        let reference_asm = r#"
            .att_syntax prefix
            .section .rodata.ap_trampoline, "a"
            .balign 16
            .code16
        ap_trampoline_start:
            cli
            cld
            xorw %ax, %ax
            movw %ax, %ds
            inb $0x92, %al
            orb $0x02, %al
            andb $0xFE, %al
            outb %al, $0x92
            lgdtl ap_tramp_gdt_ptr - ap_trampoline_start + 0x8000
            movl %cr0, %eax
            orl $1, %eax
            movl %eax, %cr0
            ljmpl $0x08, $(ap_tramp_pm32 - ap_trampoline_start + 0x8000)
            .code32
        ap_tramp_pm32:
            movw $0x10, %ax
            movw %ax, %ds
            movw %ax, %es
            movw %ax, %ss
            movl %cr4, %eax
            orl $0xA0, %eax
            movl %eax, %cr4
            movl 0x8F00, %eax
            movl %eax, %cr3
            movl $0xC0000080, %ecx
            rdmsr
            orl $0x900, %eax
            wrmsr
            movl $0x80010033, %eax
            movl %eax, %cr0
            ljmpl $0x18, $(ap_tramp_lm64 - ap_trampoline_start + 0x8000)
            .code64
        ap_tramp_lm64:
            movq 0x8F08, %rsp
            movq 0x8F18, %rdi
            movq 0x8F10, %rax
            xorl %ebp, %ebp
            pushq $0
            jmpq *%rax
            .balign 8
        ap_tramp_gdt:
            .quad 0
            .quad 0x00CF9B000000FFFF
            .quad 0x00CF93000000FFFF
            .quad 0x00AF9B000000FFFF
        ap_tramp_gdt_ptr:
            .word 31
            .long ap_tramp_gdt - ap_trampoline_start + 0x8000
        ap_trampoline_end:
        "#;
        if let Some(clang_bytes) = clang_assemble_x64(reference_asm, ".rodata.ap_trampoline") {
            assert_eq!(combined, clang_bytes, "combined AP trampoline must match clang byte-for-byte");
        }
    }

    #[test]
    fn asm_all_real_kernel_x64_blocks() {
        // Every inline/naked/global asm pattern in os/makepad_os/kernel/src/arch/x86_64/ and shared x86_64 files.
        let r0 = Arg::Reg(PReg::int(0));
        let r1 = Arg::Reg(PReg::int(1));
        let r2 = Arg::Reg(PReg::int(2));
        let r6 = Arg::Reg(PReg::int(6));
        let r7 = Arg::Reg(PReg::int(7));
        let blocks: Vec<(&str, Vec<Piece>, Vec<Arg>, Kind)> = vec![
            (
                "gdt::init",
                parse_template(
                    &[
                        "lgdt [{ptr}]",
                        "push {cs}",
                        "lea {tmp}, [rip + 2f]",
                        "push {tmp}",
                        ".byte 0x48, 0xCB",
                        "2:",
                        "mov ds, {ds:x}",
                        "mov es, {ds:x}",
                        "mov ss, {ds:x}",
                        "mov fs, {zero:x}",
                        "mov gs, {zero:x}",
                        "ltr {tr:x}",
                    ],
                    &[("ptr".into(), 0), ("cs".into(), 1), ("tmp".into(), 2), ("ds".into(), 3), ("zero".into(), 4), ("tr".into(), 5)],
                    0,
                    6,
                    false,
                )
                .unwrap(),
                vec![r7.clone(), Arg::Const(0x08), r0.clone(), r1.clone(), r2.clone(), r6.clone()],
                Kind::Inline,
            ),
            (
                "idt::common_trap_entry",
                parse_template(
                    &[
                        "push r15", "push r14", "push r13", "push r12", "push r11", "push r10", "push r9", "push r8",
                        "push rbp", "push rdi", "push rsi", "push rdx", "push rcx", "push rbx", "push rax", "cld",
                        "2:", "mov rdi, rsp", "mov rbp, rsp", "and rsp, -16", "call {stage}", "mov rsp, rbp",
                        "test rax, rax", "jz 3f", "mov rsi, rsp", "mov rdi, rax", "mov ecx, 22", "rep movsq",
                        "mov rsp, rax", "jmp 2b", "3:",
                        "pop rax", "pop rbx", "pop rcx", "pop rdx", "pop rsi", "pop rdi", "pop rbp", "pop r8",
                        "pop r9", "pop r10", "pop r11", "pop r12", "pop r13", "pop r14", "pop r15",
                        "add rsp, 16", "iretq",
                    ],
                    &[("stage".into(), 0)],
                    0,
                    1,
                    false,
                )
                .unwrap(),
                vec![Arg::Sym(SymRef::Name("x64_trap_stage".into()))],
                Kind::Global,
            ),
            (
                "context::switch_context",
                parse_template(
                    &[
                        "push rbp", "push rbx", "push r12", "push r13", "push r14", "push r15",
                        "fxsave64 [rcx]", "mov [rdi], rsp", "mov rsp, rsi", "fxrstor64 [r8]",
                        "mov byte ptr [rdx], 0",
                        "pop r15", "pop r14", "pop r13", "pop r12", "pop rbx", "pop rbp", "ret",
                    ],
                    &[],
                    0,
                    0,
                    false,
                )
                .unwrap(),
                vec![],
                Kind::Global,
            ),
            (
                "arch::x86_64::mod_and_percpu",
                parse_template(
                    &[
                        "out dx, al", "in al, dx", "in eax, dx", "rdmsr", "wrmsr",
                        "mov {0}, cr0", "mov {0}, cr2", "mov {0}, cr3", "mov cr0, {0}",
                        "mov {0}, cr4", "mov cr4, {0}", "mov cr3, {0}", "invlpg [{0}]",
                        "mov {0}, rbx", "cpuid", "xchg {0}, rbx",
                        "sfence", "mfence", "clflush [{0}]", "rdtsc",
                        "pushfq", "pop {0}", "cli", "sti", "hlt",
                        "mov {0:x}, cs", "str {0:x}", "lidt [{0}]", "int3",
                        "mov {0}, gs:[0]", "rdrand {0}", "setc {1:l}",
                        "lea {0}, [rip + 2f]", "mov [{1}], {0}", "xor eax, eax",
                        "mov dword ptr [{1}], {0:e}", "movzx {0:e}, byte ptr [{1}]",
                        "2:", "mov qword ptr [{1}], 0",
                    ],
                    &[],
                    2,
                    2,
                    false,
                )
                .unwrap(),
                vec![r0.clone(), r1.clone()],
                Kind::Inline,
            ),
        ];
        for (name, pieces, args, kind) in blocks {
            assemble(TargetArch::X64, Format::Elf, kind, &pieces, &args, false)
                .unwrap_or_else(|e| panic!("x64 kernel block `{name}` failed: {e}"));
        }
    }
}

#[cfg(any(target_arch = "aarch64", feature = "cross-backends"))]
#[test]
fn asm_all_real_kernel_arm64_blocks() {
    // Verify EVERY real global_asm! and inline asm! block from os/makepad_os/kernel/src/arch/arm64/
    let kernel_arm64 = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../os/makepad_os/kernel/src/arch/arm64");

    let extract_raw_asm = |rel: &str, needle: &str| -> String {
        let src = std::fs::read_to_string(kernel_arm64.join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"));
        let pos = src.find(needle).unwrap_or_else(|| panic!("{rel}: missing `{needle}`"));
        let start = src[pos..].find("r#\"").unwrap() + pos + 3;
        let end = src[start..].find("\"#").unwrap() + start;
        src[start..end].to_string()
    };

    // 1. entry.rs global_asm!
    let entry_tpl = extract_raw_asm("entry.rs", "global_asm!(");
    let entry_names: Vec<(String, u32)> = [
        "apple_main", "image_flags", "sctlr_off", "sctlr_on", "mair", "tcr",
        "rx_attrs", "ro_attrs", "rw_attrs", "l0_lo", "l1_lo", "l2_lo",
        "l0_hi", "l1_k", "l2_k", "l3_k", "tables", "boot_stack",
        "sec_stacks", "stack_size", "main", "secondary_main",
    ]
    .iter()
    .enumerate()
    .map(|(i, s)| ((*s).to_string(), i as u32))
    .collect();
    let entry_args = vec![
        Arg::Sym(SymRef::Name("apple_boot".into())),
        Arg::Const(0xa),
        Arg::Const(0x30d0_0800),
        Arg::Const(0x30d0_1805),
        Arg::Const(0x0044_ff00),
        Arg::Const(0x0000_0005_b510_3510),
        Arg::Const(0x0040_0000_0000_0700),
        Arg::Const(0x0060_0000_0000_0780),
        Arg::Const(0x0060_0000_0000_0700),
        Arg::Const(0),
        Arg::Const(0x1000),
        Arg::Const(0x2000),
        Arg::Const(0x6000),
        Arg::Const(0x7000),
        Arg::Const(0x8000),
        Arg::Const(0x9000),
        Arg::Sym(SymRef::Name("BOOT_TABLES".into())),
        Arg::Sym(SymRef::Name("BOOT_STACK".into())),
        Arg::Sym(SymRef::Name("SECONDARY_STACKS".into())),
        Arg::Const(65536),
        Arg::Sym(SymRef::Name("arm64_main".into())),
        Arg::Sym(SymRef::Name("arm64_secondary_main".into())),
    ];
    let p = parse_template(&[&entry_tpl], &entry_names, 0, entry_args.len() as u32, false).unwrap();
    let entry_out = assemble(TargetArch::Arm64, Format::Elf, Kind::Object, &p, &entry_args, false)
        .expect("entry.rs global_asm! must assemble cleanly");
    assert!(entry_out.sections.iter().any(|s| s.name == ".head.text"));
    assert!(entry_out.sections.iter().any(|s| s.name == ".text._start"));

    // 2. apple_boot.rs (both global_asm! blocks)
    let apple_src = std::fs::read_to_string(kernel_arm64.join("apple_boot.rs")).unwrap();
    let mut off = 0;
    let mut apple_blocks = Vec::new();
    while let Some(pos) = apple_src[off..].find("global_asm!(") {
        let abs = off + pos;
        let s = apple_src[abs..].find("r#\"").unwrap() + abs + 3;
        let e = apple_src[s..].find("\"#").unwrap() + s;
        apple_blocks.push(&apple_src[s..e]);
        off = e + 2;
    }
    assert_eq!(apple_blocks.len(), 2);
    assemble(TargetArch::Arm64, Format::Elf, Kind::Object, &[Piece::Text(apple_blocks[0].into())], &[], false)
        .expect("apple_boot.rs block 1");
    let ab2_names: Vec<(String, u32)> = [
        "tables", "switch", "high", "k_l2", "k_pages", "fdt_pages", "io",
        "kernel_l1", "kernel_l2", "io_l1", "fdt_l2", "fdt",
        "rx", "ro", "rw", "rx_block", "mair", "tcr", "sctlr",
    ]
    .iter()
    .enumerate()
    .map(|(i, s)| ((*s).to_string(), i as u32))
    .collect();
    let ab2_args = vec![
        Arg::Sym(SymRef::Name("TABLES".into())),
        Arg::Const(0x4000), Arg::Const(0x8000), Arg::Const(0xc000), Arg::Const(0x10000), Arg::Const(0x14000), Arg::Const(0x18000),
        Arg::Const(2047), Arg::Const(1984), Arg::Const(2046), Arg::Const(1985), Arg::Const(0xffff_ffff_8200_0000u64 as i128),
        Arg::Const(0x0040_0000_0000_0703), Arg::Const(0x0060_0000_0000_0783), Arg::Const(0x0060_0000_0000_0703),
        Arg::Const(0x0040_0000_0000_0701), Arg::Const(0x0044_ff00), Arg::Const(0x0000_0005_b510_3510), Arg::Const(0x30d0_1805),
    ];
    let p = parse_template(&[apple_blocks[1]], &ab2_names, 0, ab2_args.len() as u32, false).unwrap();
    assemble(TargetArch::Arm64, Format::Elf, Kind::Object, &p, &ab2_args, false).expect("apple_boot.rs block 2");

    // 3. vectors.rs, context.rs, kexec.rs, apple_aic.rs, pal_arm64.rs
    let vec_tpl = extract_raw_asm("vectors.rs", "global_asm!(");
    let p = parse_template(&[&vec_tpl], &[("frame".into(), 0), ("trap".into(), 1)], 0, 2, false).unwrap();
    assemble(TargetArch::Arm64, Format::Elf, Kind::Object, &p, &[Arg::Const(816), Arg::Sym(SymRef::Name("arm64_trap".into()))], false)
        .expect("vectors.rs");

    for (file, needle) in [
        ("context.rs", "global_asm!("),
        ("kexec.rs", "global_asm!("),
        ("apple_aic.rs", "global_asm!("),
        ("pal_arm64.rs", "global_asm!("),
    ] {
        let tpl = extract_raw_asm(file, needle);
        assemble(TargetArch::Arm64, Format::Elf, Kind::Object, &[Piece::Text(tpl)], &[], false)
            .unwrap_or_else(|e| panic!("arm64 {file}: {e}"));
    }

    // 4. All inline ARM64 sysregs, dc/ic/tlbi, hvc/smc, barriers used in arm64 kernel files
    let inline_tpl = r#"
        mrs x0, cntfrq_el0
        isb
        mrs x0, cntvct_el0
        msr cntp_tval_el0, x0
        mov x1, #1
        msr cntp_ctl_el0, x1
        msr cntp_ctl_el0, xzr
        dsb ishst
        wfe
        wfi
        yield
        sev
        mrs x9, tcr_el1
        orr x9, x9, #0x80
        msr tcr_el1, x9
        tlbi vaae1is, x0
        tlbi vmalle1is
        dsb ish
        dsb sy
        mrs x0, ctr_el0
        dc civac, x0
        dc cvac, x0
        dc ivac, x0
        dc cvau, x0
        ic ivau, x0
        ic iallu
        mrs x0, mpidr_el1
        msr S3_5_C15_C0_0, x0
        msr S3_5_C15_C0_1, x0
        mrs x0, cntv_ctl_el0
        mrs x1, S3_5_C15_C1_1
        msr cntv_ctl_el0, x0
        msr S3_5_C15_C1_1, x1
        mrs x0, S3_0_C12_C12_5
        msr S3_0_C12_C12_5, x0
        msr S3_0_C4_C6_0, x0
        msr S3_0_C12_C12_3, xzr
        msr S3_0_C12_C12_4, xzr
        msr S3_0_C12_C12_7, x0
        mrs x0, S3_0_C12_C12_0
        msr S3_0_C12_C12_1, x0
        msr S3_0_C12_C11_5, x0
        mrs x0, tpidr_el1
        mrs x0, daif
        msr daifset, #2
        msr daif, x0
        msr daifclr, #2
        msr daifset, #0xf
        hvc #0
        smc #0
        br x0
    "#;
    assemble(TargetArch::Arm64, Format::Elf, Kind::Inline, &[Piece::Text(inline_tpl.into())], &[], false)
        .expect("arm64 inline kernel asm");
}
