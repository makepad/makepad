//! Target-independent tests of the assembler core (template pieces, lexing, labels,
//! directives, expressions). Encoder tests live in tests_x64.rs / tests_arm64.rs.
use super::*;

#[test]
fn assembly_requires_an_enabled_encoder() {
    for arch in [TargetArch::X64, TargetArch::Arm64] {
        let result = assemble(arch, Format::Elf, Kind::Object, &[Piece::Text("nop".into())], &[], false);
        if TEST_ARCHES.contains(&arch) {
            assert!(result.is_ok(), "{arch:?}");
        } else {
            assert!(result.err().unwrap().msg.contains("no assembler"));
        }
    }
}

#[test]
fn template_pieces() {
    let names = vec![("x".to_string(), 1u32)];
    let p = parse_template(&["mov {}, {x:e}", "add {0}, {{1}}"], &names, 1, 2, false).unwrap();
    assert_eq!(p, vec![Piece::Op(0, None), Piece::Text(", ".into()), Piece::Op(1, Some('e')), Piece::Text("\nadd ".into()), Piece::Op(0, None), Piece::Text(", {1}".into())].into_iter().skip(0).collect::<Vec<_>>()[..].iter().cloned().map(|x| x).collect::<Vec<_>>().into_iter().fold(vec![Piece::Text("mov ".into())], |mut a, x| { a.push(x); a }));
    assert!(parse_template(&["{2}"], &[], 0, 2, false).is_err());
    assert!(parse_template(&["}"], &[], 0, 0, false).is_err());
}

/// Macro calls bind positional arguments, then `name=value` keyword arguments in any order;
/// empty and unbound parameters take their defaults, and a bound parameter reaches `.if`.
#[test]
fn macro_keyword_arguments() {
    let data = |call: &str| {
        let src = format!(
            ".macro m a, b=2, c=3, d=4\n.byte \\a, \\b, \\c, \\d\n.endm\n\
             .macro gate on=0\n.if 1 && \\on\n.byte 9\n.else\n.byte 8\n.endif\n.endm\n.data\n{call}\n"
        );
        assemble(TEST_ARCHES[0], Format::Elf, Kind::Object, &[Piece::Text(src)], &[], false)
            .map(|o| o.sections.into_iter().find(|s| s.name == ".data").unwrap().bytes)
    };
    assert_eq!(data("m 1").unwrap(), [1, 2, 3, 4]);
    assert_eq!(data("m 1, d=7, b=5").unwrap(), [1, 5, 3, 7]);
    assert_eq!(data("m c=6, a=1").unwrap(), [1, 2, 6, 4]);
    assert_eq!(data("m 1, , 6, d=7").unwrap(), [1, 2, 6, 7]);
    assert_eq!(data("gate\ngate on=1\ngate 1\ngate on=0").unwrap(), [8, 9, 9, 8]);
    for bad in ["m 1, a=2", "m b=5, 1", "m e=1", "m 1, 2, 3, 4, 5", "m a=1, a=1"] {
        assert!(data(bad).is_err(), "`{bad}` must not assemble");
    }
}

/// A difference of labels defined later is the distance of their final places (as LLVM takes
/// `cmp x0, #(.Lend - .Lbegin)` ahead of both labels), also when it sizes what comes before them.
#[test]
fn forward_label_differences() {
    let data = |src: &str| {
        assemble(TEST_ARCHES[0], Format::Elf, Kind::Object, &[Piece::Text(format!(".data\n{src}\n"))], &[], false)
            .map(|o| o.sections.into_iter().find(|s| s.name == ".data").unwrap().bytes)
    };
    assert_eq!(data(".byte .Lend - .Lbegin, 2f - 1f\n.Lbegin: .byte 7, 7, 7\n.Lend:\n1: .short 0\n2:").unwrap(), [3, 2, 7, 7, 7, 0, 0]);
    assert_eq!(data(".rept .Lend - .Lbegin\n.byte 1\n.endr\n.Lbegin: .short 0\n.Lend:").unwrap(), [1, 1, 0, 0]);
    // a label never defined, and a span that grows by its own length
    assert!(data(".Lbegin: .byte .Lnowhere - .Lbegin").is_err());
    assert!(data(".La: .rept .Lb - .La + 1\n.byte 0\n.endr\n.Lb:").is_err());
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

        // Test all 256 IDT stubs from os/kernel/src/arch/x86_64/idt.rs byte-for-byte vs clang.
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
            .join("../../../os/kernel/src/arch/x86_64/smp.rs");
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
        // Every inline/naked/global asm pattern in os/kernel/src/arch/x86_64/ and shared x86_64 files.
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
    // Every raw-string global_asm! block under os/kernel/src/arch/arm64/, then the inline asm!
    // instructions of its files. A sym operand is its symbol; a const operand takes a value of the
    // kind the kernel gives it (0 for struct offsets and the rest). Each block runs for the generic
    // boards and for Apple, where only entry.rs's boot-core `MKP_DROP_TO_EL1 boot=1` passes
    // `.if {board_apple} && \boot`.
    fn rs_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        for e in std::fs::read_dir(dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display())) {
            let p = e.unwrap().path();
            if p.is_dir() { rs_files(&p, out) } else if p.extension().is_some_and(|x| x == "rs") { out.push(p) }
        }
    }
    let kernel_arm64 = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../os/kernel/src/arch/arm64");
    let mut files = Vec::new();
    rs_files(&kernel_arm64, &mut files);
    files.sort();
    let (mut blocks, mut entry, mut failed) = (0, 0, Vec::new());
    for apple in [false, true] {
        let guard = if apple { 0 } else { 0x1000 };
        let value = |name: &str| -> i128 {
            match name {
                "board_apple" => apple as i128,
                "image_flags" => if apple { 0xc } else { 0xa },
                "sctlr_off" => 0x30d0_0800,
                "sctlr_on" | "sctlr" => 0x30d0_1805,
                "mair" => 0x0044_ff00,
                "tcr" => 0x0000_0005_b510_3510,
                "rx_attrs" => 0x0040_0000_0000_0700,
                "ro_attrs" => 0x0060_0000_0000_0780,
                "rw_attrs" => 0x0060_0000_0000_0700,
                "l1_lo" => 0x1000, "l2_lo" => 0x2000, "l0_hi" => 0x6000,
                "l1_k" => 0x7000, "l2_k" => 0x8000, "l3_k" => 0x9000,
                "boot_stack_size" => (256 << 10) + guard,
                "stack_size" => (64 << 10) + guard,
                "max_cpus" => 64,
                // apple_boot's 16 KiB tables
                "switch" => 0x4000, "high" => 0x8000, "k_l2" => 0xc000,
                "k_pages" => 0x10000, "fdt_pages" => 0x14000, "io" => 0x18000,
                "kernel_l1" => 2047, "kernel_l2" => 1984, "io_l1" => 2046, "fdt_l2" => 1985,
                "fdt" => 0xffff_ffff_8200_0000,
                "rx" => 0x0040_0000_0000_0703, "ro" => 0x0060_0000_0000_0783, "rw" => 0x0060_0000_0000_0703,
                "rx_block" => 0x0040_0000_0000_0701,
                "frame" => 816,
                "efault" => -14,
                "eagain" => -11,
                _ => 0,
            }
        };
        for path in &files {
            let src = std::fs::read_to_string(path).unwrap();
            let file = path.strip_prefix(&kernel_arm64).unwrap().display().to_string();
            // `global_asm!(r#"template"#, name = const .., name = sym ..)`; concat! templates are skipped
            for (k, (at, open)) in src.match_indices("global_asm!(").enumerate() {
                let Some(rest) = src[at + open.len()..].trim_start().strip_prefix("r#\"") else { continue };
                let (tpl, tail) = rest.split_once("\"#").unwrap();
                let mut depth = 0;
                let mut operands = vec![String::new()];
                // (comments between the operands are none of them)
                for c in tail.lines().flat_map(|l| l.split("//").next().unwrap().chars().chain(['\n'])) {
                    match c {
                        ')' if depth == 0 => break,
                        ',' if depth == 0 => {
                            operands.push(String::new());
                            continue;
                        }
                        '(' | '[' | '{' => depth += 1,
                        ')' | ']' | '}' => depth -= 1,
                        _ => {}
                    }
                    operands.last_mut().unwrap().push(c);
                }
                let (mut names, mut args) = (Vec::new(), Vec::new());
                for (name, operand) in operands.iter().filter_map(|o| o.split_once('=')) {
                    let (name, operand) = (name.trim(), operand.trim());
                    names.push((name.to_string(), args.len() as u32));
                    args.push(match operand.strip_prefix("sym ") {
                        Some(sym) => Arg::Sym(SymRef::Name(sym.rsplit("::").next().unwrap().trim().into())),
                        None if operand.starts_with("const ") => Arg::Const(value(name)),
                        None => panic!("{file}: operand `{name} = {operand}`"),
                    });
                }
                blocks += 1;
                let out = match parse_template(&[tpl], &names, 0, args.len() as u32, false)
                    .and_then(|p| assemble(TargetArch::Arm64, Format::Elf, Kind::Object, &p, &args, false).map_err(|e| e.to_string())) {
                    Ok(out) => out,
                    Err(e) => {
                        failed.push(format!("{file} global_asm! #{k} (apple: {apple}): {e}"));
                        continue;
                    }
                };
                if file == "entry.rs" {
                    entry += 1;
                    assert!(out.sections.iter().any(|s| s.name == ".head.text"));
                    assert!(out.sections.iter().any(|s| s.name == ".text._start"));
                    let refs = |name: &str| out.fixups.iter()
                        .filter(|f| matches!(&f.target, Value::Sym(SymRef::Name(n), _) if n == name)).count();
                    assert_eq!(refs("mkp_apple_read_ro_ranges"), apple as usize, "apple: {apple}");
                    assert_eq!(refs("mkp_apple_root"), apple as usize, "apple: {apple}");
                }
            }
        }
    }
    assert!(failed.is_empty(), "{} of {blocks} blocks failed:\n{}", failed.len(), failed.join("\n"));
    assert!(entry == 2 && blocks >= 2 * 10, "{entry} entry.rs runs, {blocks} blocks");

    // All inline ARM64 sysregs, dc/ic/tlbi, hvc/smc, barriers used in arm64 kernel files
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

mod self_host {
    use super::*;

    fn source(path: &str) -> String {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        std::fs::read_to_string(root.join(path)).unwrap_or_else(|e| panic!("{path}: {e}"))
    }

    // The inline and naked sites start with a comma-separated run of Rust string
    // literals. Stop at the operand list, leaving placeholders to parse_template.
    fn templates(path: &str, marker: &str) -> Vec<String> {
        // (a site inside a string literal has escaped quotes: text of a generated source, not a site)
        source(path).split(marker).skip(1).filter(|rest| !rest.starts_with("\\\"")).map(|mut rest| {
            let mut lines = Vec::new();
            while let Some(line) = rest.trim_start().strip_prefix('"') {
                let (s, tail) = line.split_once('"').unwrap();
                lines.push(s);
                let Some(tail) = tail.trim_start().strip_prefix(',') else { break };
                rest = tail;
            }
            assert!(!lines.is_empty(), "expected template in {path} after {marker}");
            lines.join("\n").replace("\\n", "\n")
        }).collect()
    }

    fn run(arch: TargetArch, format: Format, kind: Kind, src: &str, operands: &[(&str, Arg)]) -> Assembled {
        let names: Vec<_> = operands.iter().enumerate().map(|(i, (s, _))| (s.to_string(), i as u32)).collect();
        let args: Vec<_> = operands.iter().map(|(_, a)| a.clone()).collect();
        let pieces = parse_template(&[src], &names, args.len() as u32, args.len() as u32, false).unwrap();
        assemble_with_cfi(arch, format, kind, &pieces, &args, false)
            .unwrap_or_else(|e| panic!("{arch:?} {format:?}: {e}\n{src}"))
    }

    fn sym(name: &str) -> Arg {
        Arg::Sym(SymRef::Name(name.into()))
    }

    fn reg(n: u8) -> Arg {
        Arg::Reg(PReg::int(n))
    }

    #[test]
    fn heap_naked_trampolines() {
        let heap = templates("compiler/src/inspect/heap.rs", "::naked_asm!(");
        assert_eq!(heap.len(), 36);
        for &arch in TEST_ARCHES {
            let start = if arch.is_arm64() { 18 } else { 0 };
            for src in &heap[start..start + 18] {
                let cell = src.contains("{t}");
                let operand = if cell { "t" } else { "f" };
                let a = run(arch, Format::MachO, Kind::Global, src, &[(operand, sym(operand))]);
                let kinds: Vec<_> = a.output.fixups.iter().map(|f| f.kind).collect();
                match (arch.is_arm64(), cell) {
                    (true, true) => assert_eq!(kinds, [FixKind::A64Page21, FixKind::A64Lo12 { scale: 3 }]),
                    (true, false) => assert_eq!(kinds, [FixKind::A64Branch26]),
                    (false, true) => assert_eq!(kinds, [FixKind::X64Rel32 { tail: 0 }]),
                    (false, false) => assert_eq!(kinds, [FixKind::X64Branch32]),
                }
            }
        }
    }

    #[test]
    fn stack_switches_and_seh() {
        let path = "base/src/stack.rs";
        let stack = templates(path, "::asm!(");
        assert_eq!(stack.len(), 4);
        for &arch in TEST_ARCHES {
            let switch = &stack[usize::from(!arch.is_arm64())];
            let a = run(arch, Format::Elf, Kind::Inline, switch, &[("sp", reg(8)), ("f", reg(9)), ("ret", reg(10))]);
            assert!(a.output.fixups.is_empty(), "3f must resolve inside the block");
            if !arch.is_arm64() {
                let args = [("top", reg(8)), ("lo", reg(9)), ("base", reg(10)), ("last_frame", reg(11)), ("ret", reg(3))];
                run(arch, Format::Coff, Kind::Inline, &stack[2], &args);
                run(arch, Format::Elf, Kind::Inline, &stack[3], &[]);
                for path in [path, "compiler/src/value_tests.rs"] {
                    let seh = templates(path, "::global_asm!(");
                    let a = run(arch, Format::Coff, Kind::Global, &seh[0], &[]);
                    assert_eq!(a.output.seh.len(), 1);
                    assert!(a.cfi.is_empty());
                }
            }
        }
    }

    #[test]
    fn inline_runtime_and_inspection() {
        let inline = |path| templates(path, "::asm!(");
        let alloc = inline("base/src/zone_alloc/arena.rs");
        let tls = inline("compiler/src/os/tls.rs");
        let jit = inline("compiler/src/jit.rs");
        let heap = inline("compiler/src/inspect/heap.rs");
        let threads = inline("compiler/src/inspect/threads.rs");
        for &arch in TEST_ARCHES {
            let args = [("", reg(8)), ("", reg(9)), ("", reg(10)), ("", reg(11))];
            let one = |s: &str| run(arch, Format::Elf, Kind::Inline, s, &args);
            if arch.is_arm64() {
                run(arch, Format::MachO, Kind::Inline, &alloc[1], &[("t", reg(9)), ("k", reg(10)), ("v", reg(11))]);
                for s in [&tls[1], &tls[2], &jit[1], &heap[0], &threads[0]] {
                    one(s);
                }
                for path in ["compiler/src/os/fault.rs", "compiler/src/os/mem.rs", "backend/src/exec.rs", "codegen/src/interp.rs"] {
                    for s in inline(path) {
                        one(&s);
                    }
                }
                let a = run(arch, Format::MachO, Kind::Inline, "cbz {target}, 2f\nisb\n2:", &[("target", reg(9))]);
                assert!(a.output.fixups.is_empty());
                assert_eq!(a.output.sections[0].bytes.len(), 8);
            } else {
                for s in [&alloc[0], &tls[0], &jit[0], &heap[1], &threads[1], &threads[2], &threads[3], &threads[4]] {
                    one(s);
                }
                one(&inline("compiler/std/core/arch/x86_64.rs")[0]);
                let operands = [("rbp", reg(8)), ("poll", sym("poll"))];
                let inline = run(arch, Format::Elf, Kind::Inline, &threads[5], &operands);
                assert!(inline.cfi.is_empty());
                assert_eq!(inline.inline_cfa_adjustments, [(1, 8), (5, 8), (17, -8), (18, -8)]);
                // In a complete function the same adjustments have a known base.
                let poll = format!(".cfi_startproc\n{}\n.cfi_endproc", threads[5]);
                let a = run(arch, Format::Elf, Kind::Global, &poll, &operands);
                assert_eq!(a.cfi[0].ops, [(1, CfiOp::DefCfaOffset(16)), (5, CfiOp::DefCfaOffset(24)),
                    (17, CfiOp::DefCfaOffset(16)), (18, CfiOp::DefCfaOffset(8))]);
            }
        }
    }

    #[test]
    fn kernel_assembly_fixtures() {
        let path = "compiler/src/aot_kernel_tests.rs";
        let text = source(path);
        let globals: Vec<_> = text.split("::global_asm!(r#\"").skip(1)
            .map(|s| s.split_once("\"#").unwrap().0).collect();
        assert_eq!(globals.len(), 19);
        let naked = templates(path, "::naked_asm!(");
        let inline = templates(path, "::asm!(");
        for &arch in TEST_ARCHES {
            let arm = arch.is_arm64();
            let i = usize::from(!arm);
            run(arch, Format::Elf, Kind::Inline, &inline[i], &[("", reg(8)), ("", sym("__bss_end"))]);
            run(arch, Format::Elf, Kind::Global, &naked[i], &[]);
            // The x64 startup uses a macro defined in the preceding global block.
            for block in &globals {
                if block.contains(".macro park_cpu") || block.contains("\n    b ") != arm {
                    continue;
                }
                if block.contains("CFG_BYTES:") {
                    let args = [("on", Arg::Const(1)), ("off", Arg::Const(0)), ("not_on", Arg::Const(0)), ("flags", Arg::Const(0xc))];
                    let a = run(arch, Format::Elf, Kind::Object, block, &args);
                    assert!(a.output.defs.iter().any(|d| d.name == "CFG_BYTES" && d.global));
                    assert!(a.output.sections.iter().any(|s| s.bytes == [1, 0, 0, 0xc]));
                    continue;
                }
                let src = if block.contains("park_cpu") { format!("{}\n{block}", globals[1]) } else { block.to_string() };
                let a = run(arch, Format::Elf, Kind::Object, &src, &[]);
                assert!(a.output.defs.iter().any(|d| d.name == "_start" && d.global));
            }
        }
    }

    #[test]
    fn compiler_and_backend_assembly_fixtures() {
        let inline = |path| templates(path, "::asm!(");
        let global = |path| templates(path, "::global_asm!(");
        let lint = "compiler/src/check_lint_tests.rs";
        for &arch in TEST_ARCHES {
            let arm = arch.is_arm64();
            let i = usize::from(arm);
            let block = |s: &str, args: &[(&str, Arg)]| run(arch, Format::Elf, Kind::Inline, s, args);
            let regs = [("", reg(10)), ("", reg(11))];
            let backend = if arm { "backend/src/arm64.rs" } else { "backend/src/x64.rs" };
            for s in inline(backend) {
                block(&s, &[("catch", sym("catch_domain_frame"))]);
            }
            if arm {
                for path in ["backend/tests/reg_pressure.rs", "compiler/tests/fp_env.rs", "compiler/tests/strict_errors/inline_asm.rs"] {
                    for s in inline(path) {
                        block(&s, &regs);
                    }
                }
            } else {
                for path in ["compiler/tests/global_asm_left_out/app/src/main.rs", "compiler/tests/global_asm_left_out/user/src/lib.rs"] {
                    run(arch, Format::Elf, Kind::Global, &global(path)[0], &[]);
                }
                // Negative fixture: uses an AVX-512 VPOPCNTDQ op Relax deliberately leaves unsupported.
                let wide = global("compiler/tests/global_asm_left_out/wide/src/lib.rs");
                let pieces = parse_template(&[&wide[0]], &[], 0, 0, false).unwrap();
                let e = assemble(arch, Format::Elf, Kind::Global, &pieces, &[], false).unwrap_err();
                assert!(e.msg.contains("zmm registers need EVEX, which this instruction has no form for"), "{e}");
                // Positive fixture: EVEX zmm loads/stores now assemble cleanly.
                let avx = inline("compiler/tests/x86_avx512_detect_runs_asm.rs");
                block(&avx[0], &[("src", reg(10)), ("dst", reg(11))]);
            }
            for s in ["", "nop", &inline(lint)[i]] {
                block(s, &regs);
            }
            run(arch, Format::Elf, Kind::Global, &global(lint)[0], &[("a", Arg::Const(3)), ("f", sym("named_by_asm"))]);
            run(arch, Format::Elf, Kind::Global, &global("compiler/tests/strict_errors/global_asm.rs")[0], &[]);
            run(arch, Format::Elf, Kind::Global, ".p2align 2\nrestored_asm_label:\n  ret", &[]);
            let barrier = templates("compiler/tests/barrier_live_values.rs", "asm!(");
            block(&barrier[i], &[("i", reg(10)), ("o", reg(11))]);
            for path in ["compiler/tests/live/m10_raw_asm/v0.rs", "compiler/tests/live/m10_raw_asm/v1.rs"] {
                block(&inline(path)[i], &[("t", reg(8)), ("s", reg(9)), ("d", reg(10)), ("k", reg(11))]);
            }
            let comments = inline("compiler/tests/asm_comment_operand.rs");
            for s in &comments[..5] {
                block(s, &regs);
            }
            block(&comments[5 + i], &regs);
            let goto = inline("compiler/tests/asm_goto_label.rs");
            let labels = [("", sym(".Lfirst")), ("", sym(".Lsecond"))];
            block(&goto[i], &[("", reg(8)), labels[0].clone(), labels[1].clone()]);
            block(&goto[2 + i], &labels);
            block(&goto[4 + i], &labels);
            block(&inline("compiler/tests/n01_round35_asm_goto.rs")[i], &labels);
        }
    }

    // Two entries exercise both PC-relative fixups at distinct locations.
    // Optimized tests also check the full multi-megabyte pool layout.
    const POOL_ENTRIES: u32 = if cfg!(debug_assertions) { 2 } else { 262144 };

    // The interpreter global templates also use gsym! (Apple's leading
    // underscore) and a two-instruction page-address macro.
    fn glue(src: &str, index: usize, format: Format) -> String {
        let body = src.split("std::arch::global_asm!(").nth(index + 1).unwrap().split_once("\n);").unwrap().0;
        let mut lines = Vec::new();
        let apple = format == Format::MachO;
        for line in body.lines().map(str::trim) {
            if line.is_empty() || line.starts_with("//") || line.contains(" = sym ") {
                continue;
            }
            if line.starts_with("concat!(") {
                let (_, tail) = line.split_once("gsym!(\"").unwrap();
                let (name, _) = tail.split_once('"').unwrap();
                let name = if apple { format!("_{name}") } else { name.into() };
                lines.push(if line.contains(".globl ") { format!(".globl {name}") }
                    else if line.contains("\":\"") { format!("{name}:") }
                    else { format!("  b {name}") });
            } else if line.starts_with("adrp_add_x16!(") {
                let name = line.split('"').nth(1).unwrap();
                lines.push(if apple { format!("adrp x16, _{name}@PAGE\nadd x16, x16, _{name}@PAGEOFF") }
                    else { format!("adrp x16, {name}\nadd x16, x16, :lo12:{name}") });
            } else {
                lines.push(line.strip_prefix('"').unwrap().strip_suffix("\",").unwrap().replace("\\\\", "\\"));
            }
        }
        lines.join("\n").replace(".rept 262144", &format!(".rept {POOL_ENTRIES}"))
    }

    #[test]
    fn interpreter_pools_and_calls() {
        let interp = source("codegen/src/interp.rs");
        for &arch in TEST_ARCHES {
            for format in [Format::Elf, Format::MachO] {
                let src = glue(&interp, usize::from(!arch.is_arm64()), format);
                let a = run(arch, format, Kind::Global, &src, &[("enter", sym("enter")), ("resume_target", sym("resume_target"))]);
                assert_eq!(a.output.defs.iter().filter(|d| d.global).count(), 5);
                assert_eq!(a.output.fixups.len(), if arch.is_arm64() { 4 } else { 0 });
                if arch.is_arm64() {
                    let offset = |suffix| a.output.defs.iter().find(|d| d.name.ends_with(suffix)).unwrap().offset;
                    assert_eq!(offset("relax_interp_call") - offset("relax_interp_pool"), POOL_ENTRIES * 8);
                }
            }
        }
    }

    #[cfg(any(target_arch = "aarch64", feature = "cross-backends"))]
    #[test]
    fn static_entry_glue() {
        let src = glue(&source("compiler/src/static_glue.rs"), 0, Format::MachO);
        let args = ["table", "rt_compile", "panic_site", "panic_bounds", "panic_impl", "resume"].map(|s| (s, sym(s)));
        let a = run(TargetArch::Arm64, Format::MachO, Kind::Global, &src, &args);
        let offset = |name| a.output.defs.iter().find(|d| d.name == name).unwrap().offset;
        assert_eq!(offset("_relax_sg_lazy_entry") - offset("_relax_sg_stubs"), POOL_ENTRIES * 8);
        assert_eq!(a.output.defs.iter().filter(|d| d.global).count(), 10);
    }
}
