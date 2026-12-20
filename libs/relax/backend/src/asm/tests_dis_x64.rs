//! Tests of the x64 decoder ([`super::dis_x64`]): classes and spelling of hand-picked encodings,
//! and the round trip with this module's assembler over its own test corpus.
use super::dis::{decode, Class, Insn};
use super::*;

fn asm(src: &str) -> Result<Vec<u8>, AsmError> {
    asm_in(src, false)
}

fn asm_in(src: &str, att: bool) -> Result<Vec<u8>, AsmError> {
    assemble(Arch::X64, Format::Elf, Kind::Global, &[Piece::Text(src.to_string())], &[], att).map(|o| o.sections[0].bytes.clone())
}

fn dec(b: &[u8]) -> Vec<Insn> {
    decode(Arch::X64, b, 0x1000)
}

fn one(b: &[u8]) -> Insn {
    let v = dec(b);
    assert_eq!(v.len(), 1, "{:02x?} decoded to {:?}", b, v);
    assert_eq!(v[0].len as usize, b.len(), "{:02x?}: {:?}", b, v[0]);
    v[0].clone()
}

fn chk(b: &[u8], text: &str, class: Class) -> Insn {
    let i = one(b);
    assert_eq!((i.text().as_str(), i.class), (text, class), "{:02x?}", b);
    i
}

#[test]
fn dis_x64_classes() {
    let i = chk(&[0x48, 0x89, 0x44, 0x24, 0x08], "mov qword ptr [rsp+0x8], rax", Class::StackStore);
    assert!(i.mem && i.stack);
    let i = chk(&[0x48, 0x8b, 0x45, 0xf8], "mov rax, qword ptr [rbp-0x8]", Class::StackLoad);
    assert!(i.mem && i.stack);
    let i = chk(&[0x48, 0x8b, 0x00], "mov rax, qword ptr [rax]", Class::Load);
    assert!(i.mem && !i.stack);
    chk(&[0x89, 0x08], "mov dword ptr [rax], ecx", Class::Store);
    chk(&[0x31, 0xc0], "xor eax, eax", Class::MovImm);
    chk(&[0x31, 0xc8], "xor eax, ecx", Class::Alu);
    chk(&[0x48, 0x89, 0xe5], "mov rbp, rsp", Class::MovReg);
    chk(&[0x0f, 0xb6, 0xc1], "movzx eax, cl", Class::MovReg);
    chk(&[0x48, 0x63, 0xc1], "movsxd rax, ecx", Class::MovReg);
    chk(&[0x48, 0x83, 0xec, 0x28], "sub rsp, 0x28", Class::Alu);
    chk(&[0x48, 0x83, 0xe4, 0xf0], "and rsp, -0x10", Class::Alu);
    chk(&[0x48, 0x01, 0x4c, 0x24, 0x10], "add qword ptr [rsp+0x10], rcx", Class::StackStore);
    chk(&[0x48, 0x3b, 0x45, 0xf0], "cmp rax, qword ptr [rbp-0x10]", Class::StackLoad);
    chk(&[0x48, 0x85, 0xc0], "test rax, rax", Class::Cmp);
    chk(&[0x0f, 0x94, 0xc0], "sete al", Class::Select);
    chk(&[0x48, 0x0f, 0x44, 0xc1], "cmove rax, rcx", Class::Select);
    chk(&[0x48, 0x8d, 0x44, 0x88, 0x10], "lea rax, [rax+rcx*4+0x10]", Class::Addr);
    chk(&[0x50], "push rax", Class::PushPop);
    chk(&[0x41, 0x5f], "pop r15", Class::PushPop);
    chk(&[0xc3], "ret", Class::Ret);
    chk(&[0xcc], "int3", Class::Trap);
    chk(&[0x0f, 0x0b], "ud2", Class::Trap);
    chk(&[0x90], "nop", Class::Nop);
    chk(&[0x0f, 0x1f, 0x44, 0x00, 0x00], "nop dword ptr [rax+rax*1+0x0]", Class::Nop);
    chk(&[0x66, 0x0f, 0x1f, 0x44, 0x00, 0x00], "nop word ptr [rax+rax*1+0x0]", Class::Nop);
    chk(&[0xf3, 0x0f, 0x1e, 0xfa], "endbr64", Class::Nop);
    chk(&[0xf0, 0x48, 0x0f, 0xb1, 0x0a], "lock cmpxchg qword ptr [rdx], rcx", Class::Atomic);
    chk(&[0xf0, 0x83, 0x00, 0x01], "lock add dword ptr [rax], 0x1", Class::Atomic);
    chk(&[0x48, 0x87, 0x08], "xchg qword ptr [rax], rcx", Class::Atomic);
    chk(&[0x0f, 0xae, 0xf0], "mfence", Class::Atomic);
    chk(&[0xff, 0xd0], "call rax", Class::IndirectCall);
    chk(&[0xff, 0xe0], "jmp rax", Class::IndirectBranch);
    chk(&[0xff, 0x24, 0xc5, 0x00, 0x10, 0x00, 0x00], "jmp qword ptr [rax*8+0x1000]", Class::IndirectBranch);
    chk(&[0x48, 0xf7, 0xf1], "div rcx", Class::Div);
    chk(&[0x48, 0x0f, 0xaf, 0xc1], "imul rax, rcx", Class::Mul);
    chk(&[0x48, 0x6b, 0xc1, 0x0c], "imul rax, rcx, 0xc", Class::Mul);
    chk(&[0x48, 0xb8, 1, 2, 3, 4, 5, 6, 7, 8], "movabs rax, 0x807060504030201", Class::MovImm);
    chk(&[0xb8, 0xff, 0xff, 0xff, 0xff], "mov eax, 0xffffffff", Class::MovImm);
    chk(&[0x48, 0xc7, 0x44, 0x24, 0x08, 0xff, 0xff, 0xff, 0xff], "mov qword ptr [rsp+0x8], -0x1", Class::StackStore);
    chk(&[0xf3, 0x48, 0xa5], "rep movsq", Class::Other);
    chk(&[0xf3, 0xaa], "rep stosb", Class::Store);
    chk(&[0x64, 0x48, 0x8b, 0x04, 0x25, 0, 0, 0, 0], "mov rax, qword ptr fs:[0x0]", Class::Load);
    chk(&[0x40, 0x88, 0xf0], "mov al, sil", Class::MovReg);
    chk(&[0x88, 0xe0], "mov al, ah", Class::MovReg);
    // direct branches and rip-relative operands are absolute
    let i = chk(&[0xe8, 0x10, 0x00, 0x00, 0x00], "call 0x1015", Class::Call);
    assert_eq!(i.target, Some(0x1015));
    let i = chk(&[0xeb, 0xfe], "jmp 0x1000", Class::Branch);
    assert_eq!(i.target, Some(0x1000));
    let i = chk(&[0x0f, 0x85, 0x00, 0x01, 0x00, 0x00], "jne 0x1106", Class::CondBranch);
    assert_eq!(i.target, Some(0x1106));
    let i = chk(&[0x48, 0x8d, 0x05, 0x10, 0x00, 0x00, 0x00], "lea rax, [rip+0x10]", Class::Addr);
    assert_eq!(i.pc_ref, Some(0x1017));
    assert!(!i.mem);
    let i = chk(&[0x48, 0x8b, 0x05, 0xf0, 0xff, 0xff, 0xff], "mov rax, qword ptr [rip-0x10]", Class::Load);
    assert_eq!(i.pc_ref, Some(0x1007 - 0x10));
    // vectors
    chk(&[0x66, 0x0f, 0xef, 0xc0], "pxor xmm0, xmm0", Class::MovImm);
    chk(&[0xc5, 0xf9, 0xef, 0xc0], "vpxor xmm0, xmm0, xmm0", Class::MovImm);
    chk(&[0x0f, 0x28, 0xc1], "movaps xmm0, xmm1", Class::MovReg);
    chk(&[0x0f, 0x29, 0x44, 0x24, 0x10], "movaps xmmword ptr [rsp+0x10], xmm0", Class::StackStore);
    chk(&[0xf3, 0x0f, 0x10, 0x45, 0xf8], "movss xmm0, dword ptr [rbp-0x8]", Class::StackLoad);
    chk(&[0xf2, 0x0f, 0x58, 0xc1], "addsd xmm0, xmm1", Class::Fp);
    chk(&[0x0f, 0x58, 0xc1], "addps xmm0, xmm1", Class::Vector);
    chk(&[0xc5, 0xfc, 0x58, 0xc1], "vaddps ymm0, ymm0, ymm1", Class::Vector);
    chk(&[0xc5, 0xfd, 0x6f, 0x00], "vmovdqa ymm0, ymmword ptr [rax]", Class::Load);
    chk(&[0xc4, 0xe2, 0x71, 0xa9, 0xc2], "vfmadd213ss xmm0, xmm1, xmm2", Class::Fp);
    chk(&[0xc4, 0xe2, 0x70, 0xf2, 0xc2], "andn eax, ecx, edx", Class::Alu);
    chk(&[0xc5, 0xf8, 0x77], "vzeroupper", Class::Vector);
    chk(&[0xf2, 0x48, 0x0f, 0x2a, 0xc0], "cvtsi2sd xmm0, rax", Class::Fp);
    chk(&[0x66, 0x48, 0x0f, 0x6e, 0xc0], "movq xmm0, rax", Class::MovReg);
    chk(&[0x66, 0x0f, 0x73, 0xd8, 0x04], "psrldq xmm0, 0x4", Class::Vector);
    chk(&[0x0f, 0xc2, 0xc1, 0x01], "cmpltps xmm0, xmm1", Class::Vector);
    // EVEX
    chk(&[0x62, 0xf1, 0xfe, 0x48, 0x6f, 0x00], "vmovdqu64 zmm0, zmmword ptr [rax]", Class::Load);
    chk(&[0x62, 0xf1, 0x7d, 0x48, 0xef, 0xc0], "vpxord zmm0, zmm0, zmm0", Class::MovImm);
    chk(&[0x62, 0xf1, 0x6c, 0x49, 0x58, 0xcb], "vaddps zmm1 {k1}, zmm2, zmm3", Class::Vector);
    chk(&[0x62, 0xf1, 0x7c, 0x48, 0x10, 0x40, 0x01], "vmovups zmm0, zmmword ptr [rax+0x40]", Class::Load);
    chk(&[0x62, 0xf1, 0x7c, 0x58, 0x58, 0x40, 0x01], "vaddps zmm0, zmm0, dword ptr [rax+0x4]{1to16}", Class::Vector);
}

#[test]
fn dis_x64_unknown_and_resync() {
    // an x87 instruction keeps its length; an invalid opcode is one byte and decoding goes on
    let v = dec(&[0xd9, 0xc0, 0x90]);
    assert_eq!(v.len(), 2);
    assert_eq!((v[0].class, v[0].len), (Class::Unknown, 2));
    assert_eq!(v[1].class, Class::Nop);
    let v = dec(&[0x06, 0x90]);
    assert_eq!((v[0].class, v[0].len), (Class::Unknown, 1));
    assert_eq!(v[1].class, Class::Nop);
    // truncated
    let v = dec(&[0x48, 0x8b]);
    assert_eq!((v.len(), v[0].class), (1, Class::Unknown));
    let v = dec(&[]);
    assert!(v.is_empty());
}

fn is_plain(s: &str) -> bool {
    !s.contains('\n') && !s.contains('@') && !s.contains("foo") && !s.contains('.')
}

/// Every instruction the assembler's own test corpus accepts decodes to one instruction whose
/// text assembles and decodes to the same text again.
#[test]
fn dis_x64_roundtrip_corpus() {
    let mut texts = super::tests_x64::corpus();
    texts.extend(super::tests_x64::sse_corpus());
    let (mut n, mut skipped, mut bytes_differ) = (0, 0, 0);
    let mut fails: Vec<String> = Vec::new();
    for src in texts.iter().filter(|s| is_plain(s)) {
        let Ok(b) = asm(src) else {
            skipped += 1;
            continue;
        };
        if b.is_empty() {
            continue;
        }
        let v = dec(&b);
        if v.len() != 1 || v[0].len as usize != b.len() || v[0].class == Class::Unknown {
            fails.push(format!("`{}` {:02x?} decoded as {:?}", src, b, v.iter().map(|i| format!("{} [{}]", i.text(), i.len)).collect::<Vec<_>>()));
            continue;
        }
        n += 1;
        let t = v[0].text();
        match asm(&t) {
            Err(e) => fails.push(format!("`{}` -> `{}` does not assemble: {}", src, t, e)),
            Ok(b2) => {
                if b2 != b {
                    bytes_differ += 1;
                }
                let v2 = dec(&b2);
                if v2.len() != 1 || v2[0].text() != t {
                    fails.push(format!("`{}` -> `{}` -> {:?}", src, t, v2.iter().map(|i| i.text()).collect::<Vec<_>>()));
                }
            }
        }
    }
    eprintln!("dis_x64 roundtrip: {} instructions, {} not assembled, {} re-encoded differently, {} failures", n, skipped, bytes_differ, fails.len());
    for f in fails.iter().take(80) {
        eprintln!("  {}", f);
    }
    assert!(fails.is_empty(), "{} round trip failures", fails.len());
}

/// The texts that do not assemble to one instruction decoding to the same text.
fn not_canonical(texts: &[&str]) -> Vec<String> {
    let mut fails = Vec::new();
    for t in texts {
        match asm(t) {
            Err(e) => fails.push(format!("`{}`: {}", t, e)),
            Ok(b) => {
                let v = dec(&b);
                if v.len() != 1 || v[0].text() != *t {
                    fails.push(format!("`{}` {:02x?} -> {:?}", t, b, v.iter().map(|i| i.text()).collect::<Vec<_>>()));
                }
            }
        }
    }
    for f in &fails {
        eprintln!("  {}", f);
    }
    fails
}

/// The assembler's canonical spelling is the decoder's: `text -> bytes -> text` is the identity.
#[test]
fn dis_x64_canonical_text() {
    let fails = not_canonical(&[
        "mov rax, rbx",
        "mov eax, dword ptr [rsp+0x8]",
        "mov qword ptr [rax+rcx*8+0x10], r15",
        "mov byte ptr [r13+0x0], 0x7",
        "movzx eax, word ptr [rdi]",
        "lea r9, [rax+rax*2]",
        "add rsp, -0x80",
        "imul r10, qword ptr [rsi+0x20], 0x1000",
        "shl rax, 0x5",
        "shr edx, cl",
        "sar r8, 1",
        "bt rax, 0x3",
        "cmovl ecx, edx",
        "setne r9b",
        "push 0x12345678",
        "movabs r11, 0x1122334455667788",
        "vaddps ymm1, ymm2, ymmword ptr [rax+0x20]",
        "vfmadd231pd ymm0, ymm1, ymm2",
        "vpshufb xmm3, xmm4, xmm5",
        "pshufd xmm0, xmm1, 0x1b",
        "movd xmm0, eax",
        "pextrd eax, xmm1, 0x2",
        "vextracti128 xmm0, ymm1, 0x1",
        "vbroadcastss ymm0, dword ptr [rax]",
        "cvttsd2si rax, xmm0",
        "vcvtps2pd ymm0, xmm1",
        "popcnt rax, rcx",
        "tzcnt eax, dword ptr [rbx]",
    ]);
    assert!(fails.is_empty());
}

/// AVX-512 in the decoder's spelling: the opmask instructions and the EVEX forms (zmm, xmm16-31,
/// `{k}{z}` write masks, `{1toN}` broadcasts, compressed displacements), and a few VEX forms
/// beside them that keep their encoding.
const EVEX_CORPUS: &[&str] = &[
        "kmovw k1, k2", "kmovb k3, k4", "kmovd k5, k6", "kmovq k7, k0", "kmovw k1, word ptr [rax]", "kmovb k1, byte ptr [rsp+0x8]",
        "kmovd k2, dword ptr [r12]", "kmovq k3, qword ptr [r13+0x10]", "kmovw word ptr [rax], k1", "kmovb byte ptr [rcx+rdx*2], k6",
        "kmovd dword ptr [r9-0x8], k5", "kmovq qword ptr [r15+0x100], k7", "kmovw k1, eax", "kmovb k2, r9d", "kmovd k3, ecx",
        "kmovq k4, r10", "kmovw eax, k1", "kmovb r8d, k2", "kmovd edx, k3", "kmovq rax, k4", "kandw k1, k2, k3", "kandb k1, k2, k3",
        "kandd k1, k2, k3", "kandq k1, k2, k3", "kandnw k4, k5, k6", "kandnb k4, k5, k6", "kandnd k4, k5, k6", "kandnq k4, k5, k6",
        "korw k7, k0, k1", "korb k7, k0, k1", "kord k7, k0, k1", "korq k7, k0, k1", "kxorw k1, k1, k1", "kxorb k2, k3, k4",
        "kxord k2, k3, k4", "kxorq k2, k3, k4", "kxnorw k1, k1, k1", "kxnorb k2, k3, k4", "kxnord k2, k3, k4", "kxnorq k2, k3, k4",
        "kaddw k1, k2, k3", "kaddb k1, k2, k3", "kaddd k1, k2, k3", "kaddq k1, k2, k3", "knotw k1, k2", "knotb k1, k2", "knotd k1, k2",
        "knotq k1, k2", "kortestw k1, k2", "kortestb k1, k2", "kortestd k1, k2", "kortestq k1, k2", "ktestw k1, k2", "ktestb k1, k2",
        "ktestd k1, k2", "ktestq k1, k2", "kshiftlw k1, k2, 0x3", "kshiftlb k1, k2, 0x7", "kshiftld k1, k2, 0x1f", "kshiftlq k1, k2, 0x3f",
        "kshiftrw k1, k2, 0x3", "kshiftrb k1, k2, 0x7", "kshiftrd k1, k2, 0x1f", "kshiftrq k1, k2, 0x3f", "kunpckbw k1, k2, k3",
        "kunpckwd k1, k2, k3", "kunpckdq k1, k2, k3", "vmovdqu8 zmm0, zmmword ptr [rax]", "vmovdqu8 zmmword ptr [rdi] {k1}, zmm1",
        "vmovdqu16 ymm17 {k1}{z}, ymmword ptr [rdi+0x20]", "vmovdqu16 xmm2, xmm3", "vmovdqu32 xmm31, xmmword ptr [r13+0x10]",
        "vmovdqu32 zmmword ptr [rsi+0x40] {k2}, zmm30", "vmovdqu64 zmm0, zmmword ptr [rax]", "vmovdqu64 zmm0, zmmword ptr [rdi+0x40]",
        "vmovdqu64 zmm0, zmmword ptr [rdi+0x4]", "vmovdqu64 zmm0, zmmword ptr [rdi-0x2000]", "vmovdqu64 zmm0, zmmword ptr [rdi+0x2000]",
        "vmovdqu64 zmm0, zmmword ptr [rdi+0x1fc0]", "vmovdqu32 ymm0, ymmword ptr [rbp+0x0]", "vmovdqu32 ymm0, ymmword ptr [r13+0x0]",
        "vmovdqu64 zmm9, zmmword ptr [rsp]", "vmovdqu64 zmm9, zmmword ptr [rip+0x40]", "vmovdqa32 zmm1, zmm2",
        "vmovdqa64 zmm3 {k1}{z}, zmm4", "vmovdqa64 zmmword ptr [rax+rcx*8+0x80], zmm5", "vmovdqa32 zmm16, zmmword ptr [r8+r15*4-0x40]",
        "vmovups zmm0, zmmword ptr [rax+0x40]", "vmovups zmmword ptr [rax] {k1}, zmm1", "vmovupd zmm2 {k3}{z}, zmmword ptr [rbx]",
        "vmovaps zmm4, zmm5", "vmovapd ymm16, ymm17", "vmovaps xmm16, xmmword ptr [rax]", "vmovapd zmmword ptr [rsp+0x80], zmm31",
        "vmovd xmm16, eax", "vmovd xmm17, dword ptr [rax+0x4]", "vmovd eax, xmm16", "vmovd dword ptr [rax], xmm20", "vmovd r15d, xmm31",
        "vmovq xmm16, rax", "vmovq rcx, xmm31", "vmovq xmm16, qword ptr [rax+0x8]", "vmovq qword ptr [rax], xmm16", "vmovq xmm16, xmm17",
        "vpbroadcastb zmm0, xmm1", "vpbroadcastb zmm0 {k1}{z}, byte ptr [rax+0x3]", "vpbroadcastw ymm16, word ptr [rax+0x2]",
        "vpbroadcastd zmm0, dword ptr [rdi+0x8]", "vpbroadcastq zmm1, xmm2", "vpbroadcastq zmm1, qword ptr [rsp+0x40]",
        "vpbroadcastb zmm0, eax", "vpbroadcastw xmm16, ecx", "vpbroadcastd zmm1 {k1}, r9d", "vpbroadcastq zmm2, rax",
        "vpbroadcastd ymm0, eax", "vbroadcastss zmm0, xmm1", "vbroadcastss zmm0, dword ptr [rax+0x4]",
        "vbroadcastsd zmm0, qword ptr [rax+0x8]", "vbroadcastsd ymm16, xmm17", "vbroadcasti32x4 zmm0, xmmword ptr [rax+0x10]",
        "vbroadcasti64x4 zmm0, ymmword ptr [rax]", "vbroadcastf32x4 ymm1, xmmword ptr [rax]",
        "vbroadcastf64x4 zmm2 {k1}, ymmword ptr [rax+0x20]", "vextracti32x4 xmm0, zmm1, 0x1",
        "vextracti32x4 xmmword ptr [rax+0x10] {k1}, ymm2, 0x1", "vextracti64x4 ymm0, zmm1, 0x1",
        "vextracti64x4 ymmword ptr [rax+0x20], zmm1, 0x1", "vextractf32x4 xmm16, zmm17, 0x3", "vextracti64x2 xmm0, zmm1, 0x2",
        "vextracti32x8 ymm0 {k1}{z}, zmm1, 0x1", "vextractf64x4 ymm2, zmm3, 0x0", "vextractf64x2 xmm0, ymm1, 0x1",
        "vextractf32x8 ymmword ptr [rax], zmm1, 0x1", "vinserti32x4 zmm0, zmm1, xmm2, 0x1",
        "vinserti32x4 ymm0 {k1}{z}, ymm1, xmmword ptr [rax+0x10], 0x1", "vinserti64x4 zmm0, zmm1, ymm2, 0x1",
        "vinserti64x4 zmm0, zmm1, ymmword ptr [rax+0x20], 0x1", "vinsertf32x4 zmm3, zmm4, xmm5, 0x2", "vinsertf64x4 zmm3, zmm4, ymm5, 0x1",
        "vinserti64x2 zmm1, zmm2, xmm3, 0x3", "vinserti32x8 zmm1, zmm2, ymm3, 0x1", "vinsertf64x2 ymm1, ymm2, xmm3, 0x1",
        "vinsertf32x8 zmm1, zmm2, ymmword ptr [rax], 0x1", "vshufi32x4 zmm0, zmm1, zmm2, 0x44",
        "vshufi64x2 zmm0, zmm1, zmmword ptr [rax+0x40], 0x1", "vshuff32x4 ymm0, ymm1, ymm2, 0x1",
        "vshuff64x2 zmm0, zmm1, qword ptr [rax+0x8]{1to8}, 0x4e", "vpaddb zmm0, zmm1, zmm2",
        "vpaddw ymm16 {k1}{z}, ymm17, ymmword ptr [rax+0x20]", "vpaddd zmm0, zmm1, dword ptr [rdi+0x4]{1to16}",
        "vpaddd zmm0, zmm1, dword ptr [rdi+0x2]{1to16}", "vpaddd zmm0, zmm1, zmmword ptr [rdi+0x4]",
        "vpaddq zmm31, zmm30, zmmword ptr [r8+r9*2+0x40]", "vpaddd xmm0, xmm1, xmm2", "vpsubb xmm16, xmm17, xmm18",
        "vpsubw zmm0, zmm1, zmm2", "vpsubd zmm0 {k7}, zmm1, zmm2", "vpsubq ymm0, ymm1, qword ptr [rax]{1to4}", "vpaddsb zmm0, zmm1, zmm2",
        "vpaddsw zmm0, zmm1, zmm2", "vpaddusb zmm0, zmm1, zmm2", "vpaddusw zmm0, zmm1, zmm2", "vpsubsb zmm0, zmm1, zmm2",
        "vpsubsw zmm0, zmm1, zmm2", "vpsubusb zmm0, zmm1, zmm2", "vpsubusw zmm0, zmm1, zmm2", "vpmullw zmm0, zmm1, zmm2",
        "vpmulld zmm0, zmm1, zmm2", "vpmullq zmm0, zmm1, qword ptr [rax]{1to8}", "vpmuludq zmm0, zmm1, zmm2", "vpmuldq zmm0, zmm1, zmm2",
        "vpmulhw zmm0, zmm1, zmm2", "vpmulhuw zmm0, zmm1, zmm2", "vpmulhrsw zmm0, zmm1, zmm2", "vpminsb zmm0, zmm1, zmm2",
        "vpminub zmm0, zmm1, zmm2", "vpminsw zmm0, zmm1, zmm2", "vpminuw zmm0, zmm1, zmm2", "vpminsd zmm0, zmm1, zmm2",
        "vpminud zmm0, zmm1, zmm2", "vpminsq zmm0, zmm1, zmm2", "vpminuq zmm0, zmm1, zmm2", "vpmaxsb zmm0, zmm1, zmm2",
        "vpmaxub zmm0, zmm1, zmm2", "vpmaxsw zmm0, zmm1, zmm2", "vpmaxuw zmm0, zmm1, zmm2", "vpmaxsd zmm0, zmm1, zmm2",
        "vpmaxud zmm0, zmm1, zmm2", "vpmaxsq zmm0, zmm1, zmm2", "vpmaxuq ymm16, ymm17, qword ptr [rax]{1to4}", "vpavgb zmm0, zmm1, zmm2",
        "vpavgw zmm0, zmm1, zmm2", "vpandd zmm0, zmm1, zmm2", "vpandq zmm0 {k1}{z}, zmm1, qword ptr [rax+0x8]{1to8}",
        "vpandnd zmm0, zmm1, zmm2", "vpandnq zmm0, zmm1, zmm2", "vpord zmm0, zmm1, zmm2", "vporq zmm0, zmm1, zmm2",
        "vpxord zmm0, zmm0, zmm0", "vpxorq xmm16, xmm16, xmm16", "vpandd xmm0, xmm1, xmm2", "vpsllw zmm0, zmm1, xmm2",
        "vpsllw zmm0 {k1}, zmm1, xmmword ptr [rax+0x10]", "vpslld zmm0, zmm1, xmm2", "vpsllq ymm16, ymm17, xmm18",
        "vpsrlw zmm0, zmm1, xmm2", "vpsrld zmm0, zmm1, xmm2", "vpsrlq zmm0, zmm1, xmm2", "vpsraw zmm0, zmm1, xmm2",
        "vpsrad zmm0, zmm1, xmm2", "vpsraq zmm0, zmm1, xmm2", "vpsllw zmm0, zmm1, 0x3", "vpslld zmm0 {k1}{z}, zmm1, 0x5",
        "vpsllq zmm16, zmm17, 0x3f", "vpsrlw zmm0, zmm1, 0x1", "vpsrld zmm0, zmm1, 0x2", "vpsrlq zmm0, zmm1, 0x3", "vpsraw zmm0, zmm1, 0x4",
        "vpsrad zmm0, zmm1, 0x5", "vpsraq zmm0, zmm1, 0x6", "vpsraq xmm0, xmm1, 0x6", "vpslldq zmm0, zmm1, 0x4", "vpsrldq zmm0, zmm1, 0x8",
        "vprold zmm0, zmm1, 0x7", "vprolq zmm0, zmm1, 0x7", "vprord zmm0, zmm1, 0x9", "vprorq zmm0, zmm1, 0x9", "vpsllvd zmm0, zmm1, zmm2",
        "vpsllvq zmm0, zmm1, zmm2", "vpsrlvd zmm0, zmm1, zmm2", "vpsrlvq zmm0, zmm1, zmm2", "vpsravd zmm0, zmm1, zmm2",
        "vpcmpeqb k1, zmm0, zmm1", "vpcmpeqw k1 {k2}, zmm0, zmmword ptr [rax]", "vpcmpeqd k1, zmm0, dword ptr [rax+0x4]{1to16}",
        "vpcmpeqq k1, ymm16, ymm17", "vpcmpgtb k0, xmm16, xmm17", "vpcmpgtw k1, zmm0, zmm1", "vpcmpgtd k1, zmm0, zmm1",
        "vpcmpgtq k7, zmm0, zmm1", "vpcmpeqd k1, xmm0, xmm1", "vpcmpb k1, zmm0, zmm1, 0x1", "vpcmpub k1, zmm0, zmm1, 0x2",
        "vpcmpw k1, zmm0, zmm1, 0x4", "vpcmpuw k1, zmm0, zmm1, 0x5", "vpcmpd k1 {k2}, zmm0, zmm1, 0x5",
        "vpcmpud k1, zmm0, dword ptr [rax]{1to16}, 0x6", "vpcmpq k1, zmm0, zmm1, 0x0", "vpcmpuq k1, zmm0, zmm1, 0x7",
        "vptestmb k1, zmm0, zmm1", "vptestmw k1, zmm0, zmm1", "vptestmd k1, zmm0, zmm1", "vptestmq k1, zmm0, zmm1",
        "vptestnmb k1, zmm0, zmm1", "vptestnmw k1, zmm0, zmm1", "vptestnmd k1, zmm0, zmm1",
        "vptestnmq k1 {k3}, zmm0, qword ptr [rax]{1to8}", "vpshufb zmm0, zmm1, zmm2", "vpshufd zmm0, zmm1, 0x1b",
        "vpshufd zmm0 {k1}{z}, dword ptr [rax+0x8]{1to16}, 0x1b", "vpshufhw zmm0, zmm1, 0x1b", "vpshuflw zmm0, zmm1, 0x1b",
        "vpermd zmm0, zmm1, zmm2", "vpermq zmm0, zmm1, zmm2", "vpermq ymm0, ymm1, ymm2", "vpermq zmm0, zmm1, 0x4e",
        "vpermq zmm0, qword ptr [rax]{1to8}, 0x4e", "vpermb zmm0, zmm1, zmm2", "vpermw zmm0, zmm1, zmm2", "vpermt2d zmm0, zmm1, zmm2",
        "vpermt2q zmm0, zmm1, zmm2", "vpermt2b zmm0, zmm1, zmm2", "vpermt2w zmm0, zmm1, zmm2", "vpermi2d zmm0, zmm1, zmm2",
        "vpermi2q zmm0, zmm1, zmm2", "vpermi2b zmm0, zmm1, zmm2", "vpermi2w zmm0, zmm1, zmm2", "vpermps zmm0, zmm1, zmm2",
        "vpermpd zmm0, zmm1, zmm2", "vpermpd zmm0, zmm1, 0x1b", "vpermt2ps zmm0, zmm1, zmm2", "vpermt2pd zmm0, zmm1, zmm2",
        "vpermi2ps zmm0, zmm1, zmm2", "vpermi2pd zmm0, zmm1, zmm2", "vpternlogd zmm0, zmm1, zmm2, 0xff",
        "vpternlogq zmm0 {k1}, zmm1, qword ptr [rax]{1to8}, 0x96", "vpackuswb zmm0, zmm1, zmm2", "vpacksswb zmm0, zmm1, zmm2",
        "vpackssdw zmm0, zmm1, zmm2", "vpackusdw zmm0, zmm1, zmm2", "vpunpcklbw zmm0, zmm1, zmm2", "vpunpckhbw zmm0, zmm1, zmm2",
        "vpunpcklwd zmm0, zmm1, zmm2", "vpunpckhwd zmm0, zmm1, zmm2", "vpunpckldq zmm0, zmm1, zmm2", "vpunpckhdq zmm0, zmm1, zmm2",
        "vpunpcklqdq zmm0, zmm1, zmm2", "vpunpckhqdq zmm0, zmm1, zmm2", "vpmaddwd zmm0, zmm1, zmm2", "vpmaddubsw zmm0, zmm1, zmm2",
        "vpsadbw zmm0, zmm1, zmm2", "vpalignr zmm0, zmm1, zmm2, 0x4", "valignd zmm0, zmm1, zmm2, 0x3", "valignq zmm0, zmm1, zmm2, 0x1",
        "vpblendmb zmm0 {k1}, zmm1, zmm2", "vpblendmw zmm0 {k1}, zmm1, zmm2", "vpblendmd zmm0 {k1}, zmm1, zmm2",
        "vpblendmq zmm0 {k1}, zmm1, zmm2", "vpabsb zmm0, zmm1", "vpabsw zmm0, zmm1", "vpabsd zmm0, dword ptr [rax]{1to16}",
        "vpabsq zmm0, zmm1", "vaddps zmm1 {k1}, zmm2, zmm3", "vaddps zmm0, zmm0, dword ptr [rax+0x4]{1to16}", "vaddpd zmm0, zmm1, zmm2",
        "vaddss xmm16, xmm17, dword ptr [rax+0x100]", "vaddsd xmm0 {k1}{z}, xmm1, xmm2", "vsubps zmm0, zmm1, zmm2",
        "vsubpd zmm0, zmm1, zmm2", "vsubss xmm16, xmm17, xmm18", "vsubsd xmm16, xmm17, qword ptr [rax+0x8]", "vmulps zmm0, zmm1, zmm2",
        "vmulpd zmm0, zmm1, zmm2", "vmulss xmm16, xmm17, xmm18", "vmulsd xmm16, xmm17, xmm18", "vdivps zmm0, zmm1, zmm2",
        "vdivpd zmm0, zmm1, zmm2", "vdivss xmm16, xmm17, xmm18", "vdivsd xmm16, xmm17, xmm18", "vminps zmm0, zmm1, zmm2",
        "vminpd zmm0, zmm1, zmm2", "vmaxps zmm0, zmm1, zmm2", "vmaxpd ymm16, ymm17, qword ptr [rax]{1to4}", "vsqrtps zmm0, zmm1",
        "vsqrtpd zmm0, qword ptr [rax]{1to8}", "vsqrtss xmm16, xmm17, xmm18", "vsqrtsd xmm16, xmm17, qword ptr [rax+0x8]",
        "vxorps zmm0, zmm1, zmm2", "vxorpd zmm0, zmm1, zmm2", "vandps zmm0, zmm1, zmm2", "vandpd zmm0, zmm1, zmm2",
        "vandnps zmm0, zmm1, zmm2", "vorps ymm16, ymm17, ymm18", "vorpd zmm0, zmm1, zmm2", "vunpcklps zmm0, zmm1, zmm2",
        "vunpckhpd zmm0, zmm1, zmm2", "vfmadd132ps zmm0, zmm1, zmm2", "vfmadd213ps zmm0 {k1}, zmm1, dword ptr [rax]{1to16}",
        "vfmadd231ps zmm0, zmm1, zmm2", "vfmadd132pd zmm0, zmm1, zmm2", "vfmadd213pd zmm0, zmm1, zmm2", "vfmadd231pd zmm0, zmm1, zmm2",
        "vfmsub132ps zmm0, zmm1, zmm2", "vfmsub213ps zmm0, zmm1, zmm2", "vfmsub231ps zmm0, zmm1, zmm2", "vfmsub132pd zmm0, zmm1, zmm2",
        "vfmsub213pd zmm0, zmm1, zmm2", "vfmsub231pd zmm0, zmm1, zmm2", "vfnmadd132ps zmm0, zmm1, zmm2", "vfnmadd213ps zmm0, zmm1, zmm2",
        "vfnmadd231ps zmm0, zmm1, zmm2", "vfnmadd132pd zmm0, zmm1, zmm2", "vfnmadd213pd zmm0, zmm1, zmm2",
        "vfnmadd231pd zmm0, zmm1, zmmword ptr [rax+0x40]", "vfnmsub231pd zmm0, zmm1, zmm2", "vfmadd231ss xmm16, xmm17, dword ptr [rax+0x4]",
        "vfnmadd213sd xmm16, xmm17, xmm18", "vcmpltps k1, zmm0, zmm1", "vcmpeqpd k2 {k1}, zmm0, zmmword ptr [rax]",
        "vcmpps k1, zmm0, zmm1, 0x1f", "vcmpless k1, xmm0, dword ptr [rax+0x4]", "vcmpunordsd k3, xmm16, xmm17", "vcvtdq2ps zmm0, zmm1",
        "vcvtps2dq zmm0, dword ptr [rax]{1to16}", "vcvttps2dq zmm0 {k1}{z}, zmm1", "vblendmps zmm0 {k1}, zmm1, zmm2",
        "vblendmpd zmm0 {k1}, zmm1, zmm2", "vshufps zmm0, zmm1, zmm2, 0x44", "vshufpd zmm0, zmm1, qword ptr [rax]{1to8}, 0x55",
];

#[test]
fn dis_x64_evex_canonical_text() {
    assert!(not_canonical(EVEX_CORPUS).is_empty());
}

/// Encodings as LLVM's assembler gives them: VEX kept for xmm0-15 / ymm0-15 without masks, the
/// compressed 8-bit displacement (a multiple of the access, or of the element for broadcasts and
/// compress / expand, else disp32), and the forms the decoder does not spell.
#[test]
fn dis_x64_evex_bytes() {
    let cases: &[(&str, &[u8])] = &[
        ("vaddps xmm0, xmm1, xmm2", &[0xc5, 0xf0, 0x58, 0xc2]),
        ("vpaddd ymm0, ymm1, ymmword ptr [rdi+0x40]", &[0xc5, 0xf5, 0xfe, 0x47, 0x40]),
        ("vmovdqu ymm0, ymmword ptr [rax]", &[0xc5, 0xfe, 0x6f, 0x00]),
        ("vpermq ymm0, ymm1, 0x4e", &[0xc4, 0xe3, 0xfd, 0x00, 0xc1, 0x4e]),
        ("vpcmpeqb xmm0, xmm1, xmm2", &[0xc5, 0xf1, 0x74, 0xc2]),
        ("vpbroadcastd ymm0, xmm1", &[0xc4, 0xe2, 0x7d, 0x58, 0xc1]),
        ("vmovq xmm0, rax", &[0xc4, 0xe1, 0xf9, 0x6e, 0xc0]),
        ("vpsllvd ymm0, ymm1, ymm2", &[0xc4, 0xe2, 0x75, 0x47, 0xc2]),
        ("vpsllvq xmm0, xmm1, xmmword ptr [rax+0x40]", &[0xc4, 0xe2, 0xf1, 0x47, 0x40, 0x40]),
        ("vpsrlvd ymm8, ymm9, ymm10", &[0xc4, 0x42, 0x35, 0x45, 0xc2]),
        ("vpsrlvq ymm0, ymm1, ymm2", &[0xc4, 0xe2, 0xf5, 0x45, 0xc2]),
        ("vpsravd ymm0, ymm1, ymmword ptr [rax]", &[0xc4, 0xe2, 0x75, 0x46, 0x00]),
        ("vpsravq ymm0, ymm1, ymm2", &[0x62, 0xf2, 0xf5, 0x28, 0x46, 0xc2]),
        ("vpmaddubsw ymm0, ymm1, ymm2", &[0xc4, 0xe2, 0x75, 0x04, 0xc2]),
        ("pmaddubsw xmm0, xmm1", &[0x66, 0x0f, 0x38, 0x04, 0xc1]),
        ("vaddps xmm16, xmm1, xmm2", &[0x62, 0xe1, 0x74, 0x08, 0x58, 0xc2]),
        ("vpaddb zmm0 {k1}{z}, zmm1, zmmword ptr [rdi+0x40]", &[0x62, 0xf1, 0x75, 0xc9, 0xfc, 0x47, 0x01]),
        ("vmovdqu64 zmm0, zmmword ptr [rdi+0x40]", &[0x62, 0xf1, 0xfe, 0x48, 0x6f, 0x47, 0x01]),
        ("vmovdqu64 zmm0, zmmword ptr [rdi+0x4]", &[0x62, 0xf1, 0xfe, 0x48, 0x6f, 0x87, 0x04, 0x00, 0x00, 0x00]),
        ("vmovdqu64 zmm0, zmmword ptr [rdi-0x2000]", &[0x62, 0xf1, 0xfe, 0x48, 0x6f, 0x47, 0x80]),
        ("vmovdqu64 zmm0, zmmword ptr [rdi+0x2000]", &[0x62, 0xf1, 0xfe, 0x48, 0x6f, 0x87, 0x00, 0x20, 0x00, 0x00]),
        ("vmovdqu32 ymm0, ymmword ptr [r13+0x0]", &[0x62, 0xd1, 0x7e, 0x28, 0x6f, 0x45, 0x00]),
        ("vmovdqu32 xmm16, xmmword ptr [rax+0x10]", &[0x62, 0xe1, 0x7e, 0x08, 0x6f, 0x40, 0x01]),
        ("vpaddd zmm0, zmm1, dword ptr [rdi+0x4]{1to16}", &[0x62, 0xf1, 0x75, 0x58, 0xfe, 0x47, 0x01]),
        ("vpaddd zmm0, zmm1, dword ptr [rdi+0x2]{1to16}", &[0x62, 0xf1, 0x75, 0x58, 0xfe, 0x87, 0x02, 0x00, 0x00, 0x00]),
        ("vpaddq zmm0, zmm1, qword ptr [rdi+0x400]{1to8}", &[0x62, 0xf1, 0xf5, 0x58, 0xd4, 0x87, 0x00, 0x04, 0x00, 0x00]),
        ("vaddss xmm16, xmm17, dword ptr [rax+0x100]", &[0x62, 0xe1, 0x76, 0x00, 0x58, 0x40, 0x40]),
        ("vaddss xmm16, xmm17, dword ptr [rax+0x200]", &[0x62, 0xe1, 0x76, 0x00, 0x58, 0x80, 0x00, 0x02, 0x00, 0x00]),
        ("vpsllw zmm0 {k1}, zmm1, xmmword ptr [rax+0x10]", &[0x62, 0xf1, 0x75, 0x49, 0xf1, 0x40, 0x01]),
        ("vinserti32x4 zmm0, zmm1, xmmword ptr [rax+0x10], 0x1", &[0x62, 0xf3, 0x75, 0x48, 0x38, 0x40, 0x01, 0x01]),
        ("vinserti64x4 zmm0, zmm1, ymmword ptr [rax+0x20], 0x1", &[0x62, 0xf3, 0xf5, 0x48, 0x3a, 0x40, 0x01, 0x01]),
        ("vpbroadcastb zmm0, byte ptr [rax+0x3]", &[0x62, 0xf2, 0x7d, 0x48, 0x78, 0x40, 0x03]),
        ("vpbroadcastq zmm1, qword ptr [rsp+0x40]", &[0x62, 0xf2, 0xfd, 0x48, 0x59, 0x4c, 0x24, 0x08]),
        ("vmovd xmm17, dword ptr [rax+0x4]", &[0x62, 0xe1, 0x7d, 0x08, 0x6e, 0x48, 0x01]),
        ("vmovq qword ptr [r8+0x8], xmm31", &[0x62, 0x41, 0xfd, 0x08, 0xd6, 0x78, 0x01]),
        ("vmovdqu32 zmmword ptr [rsi+0x40] {k2}, zmm30", &[0x62, 0x61, 0x7e, 0x4a, 0x7f, 0x76, 0x01]),
        ("vpcompressd zmmword ptr [rdi+0x8] {k1}, zmm0", &[0x62, 0xf2, 0x7d, 0x49, 0x8b, 0x47, 0x02]),
        ("vpcompressq zmm1 {k2}{z}, zmm2", &[0x62, 0xf2, 0xfd, 0xca, 0x8b, 0xd1]),
        ("vpcompressb zmmword ptr [rdi+0x3] {k1}, zmm0", &[0x62, 0xf2, 0x7d, 0x49, 0x63, 0x47, 0x03]),
        ("vpcompressw ymmword ptr [rdi+0x6], ymm17", &[0x62, 0xe2, 0xfd, 0x28, 0x63, 0x4f, 0x03]),
        ("vpexpandd zmm0 {k1}{z}, zmmword ptr [rdi+0x4]", &[0x62, 0xf2, 0x7d, 0xc9, 0x89, 0x47, 0x01]),
        ("vpexpandq zmm0, zmmword ptr [rdi+0x8]", &[0x62, 0xf2, 0xfd, 0x48, 0x89, 0x47, 0x01]),
        ("vpexpandb zmm0 {k1}{z}, zmmword ptr [rdi+0x3]", &[0x62, 0xf2, 0x7d, 0xc9, 0x62, 0x47, 0x03]),
        ("vpexpandw xmm16 {k1}, xmm17", &[0x62, 0xa2, 0xfd, 0x09, 0x62, 0xc1]),
        ("vpmovm2b zmm0, k1", &[0x62, 0xf2, 0x7e, 0x48, 0x28, 0xc1]),
        ("vpmovm2w ymm16, k2", &[0x62, 0xe2, 0xfe, 0x28, 0x28, 0xc2]),
        ("vpmovm2d zmm0, k1", &[0x62, 0xf2, 0x7e, 0x48, 0x38, 0xc1]),
        ("vpmovm2q xmm31, k7", &[0x62, 0x62, 0xfe, 0x08, 0x38, 0xff]),
        ("vpmovb2m k1, zmm0", &[0x62, 0xf2, 0x7e, 0x48, 0x29, 0xc8]),
        ("vpmovw2m k2, ymm16", &[0x62, 0xb2, 0xfe, 0x28, 0x29, 0xd0]),
        ("vpmovd2m k1, zmm0", &[0x62, 0xf2, 0x7e, 0x48, 0x39, 0xc8]),
        ("vpmovq2m k7, xmm31", &[0x62, 0x92, 0xfe, 0x08, 0x39, 0xff]),
        ("vcvtqq2pd zmm0, zmm1", &[0x62, 0xf1, 0xfe, 0x48, 0xe6, 0xc1]),
        ("vcvtqq2pd zmm0 {k1}{z}, qword ptr [rax+0x8]{1to8}", &[0x62, 0xf1, 0xfe, 0xd9, 0xe6, 0x40, 0x01]),
        ("vcvtpd2qq zmm0, qword ptr [rax+0x8]{1to8}", &[0x62, 0xf1, 0xfd, 0x58, 0x7b, 0x40, 0x01]),
        ("vcvtpd2qq ymm16, ymm17", &[0x62, 0xa1, 0xfd, 0x28, 0x7b, 0xc1]),
        ("vpsravq zmm0, zmm1, zmm2", &[0x62, 0xf2, 0xf5, 0x48, 0x46, 0xc2]),
        ("vpsravq zmm0, zmm1, qword ptr [rax]{1to8}", &[0x62, 0xf2, 0xf5, 0x58, 0x46, 0x00]),
        ("vcmpps k1, zmm0, dword ptr [rax]{1to16}, 0x2", &[0x62, 0xf1, 0x7c, 0x58, 0xc2, 0x08, 0x02]),
        ("vpsllw zmm0, zmmword ptr [rax+0x40], 0x3", &[0x62, 0xf1, 0x7d, 0x48, 0x71, 0x70, 0x01, 0x03]),
        ("vpslld zmm0, dword ptr [rax+0x4]{1to16}, 0x3", &[0x62, 0xf1, 0x7d, 0x58, 0x72, 0x70, 0x01, 0x03]),
        ("vpslldq zmm0, zmmword ptr [rax+0x40], 0x4", &[0x62, 0xf1, 0x7d, 0x48, 0x73, 0x78, 0x01, 0x04]),
        ("vpermq ymm0, ymm1, ymm2", &[0x62, 0xf2, 0xf5, 0x28, 0x36, 0xc2]),
        ("vpbroadcastd ymm0, eax", &[0x62, 0xf2, 0x7d, 0x28, 0x7c, 0xc0]),
        ("vpandd xmm0, xmm1, xmm2", &[0x62, 0xf1, 0x75, 0x08, 0xdb, 0xc2]),
        ("kmovw k1, eax", &[0xc5, 0xf8, 0x92, 0xc8]),
        ("kmovq k1, rax", &[0xc4, 0xe1, 0xfb, 0x92, 0xc8]),
        ("kmovd r8d, k1", &[0xc5, 0x7b, 0x93, 0xc1]),
        ("kmovb k1, r9d", &[0xc4, 0xc1, 0x79, 0x92, 0xc9]),
        ("kandw k1, k2, k3", &[0xc5, 0xec, 0x41, 0xcb]),
        ("kandq k1, k2, k3", &[0xc4, 0xe1, 0xec, 0x41, 0xcb]),
        ("kshiftlw k1, k2, 0x3", &[0xc4, 0xe3, 0xf9, 0x32, 0xca, 0x03]),
        ("kshiftrd k1, k2, 0x1", &[0xc4, 0xe3, 0x79, 0x31, 0xca, 0x01]),
        ("vmovups zmm0, zmmword ptr fs:[rax+0x40]", &[0x64, 0x62, 0xf1, 0x7c, 0x48, 0x10, 0x40, 0x01]),
        ("vmovups zmm0, zmmword ptr [eax+0x40]", &[0x67, 0x62, 0xf1, 0x7c, 0x48, 0x10, 0x40, 0x01]),
    ];
    for &(src, want) in cases {
        assert_eq!(asm(src).unwrap_or_else(|e| panic!("`{}`: {}", src, e)), want, "{}", src);
    }
    // AT&T: `{%k1}` and `{1toN}` decorators, the operands reversed
    for (att, intel) in [
        ("vaddps (%rax){1to16}, %zmm1, %zmm2 {%k1}{z}", "vaddps zmm2 {k1}{z}, zmm1, dword ptr [rax]{1to16}"),
        ("vmovdqu32 %zmm0, 0x40(%rdi) {%k1}", "vmovdqu32 zmmword ptr [rdi+0x40] {k1}, zmm0"),
        ("vpcmpeqd %zmm1, %zmm0, %k1 {%k2}", "vpcmpeqd k1 {k2}, zmm0, zmm1"),
        ("kmovw %eax, %k1", "kmovw k1, eax"),
        ("kshiftlq $5, %k2, %k1", "kshiftlq k1, k2, 0x5"),
    ] {
        assert_eq!(asm_in(att, true).unwrap_or_else(|e| panic!("`{}`: {}", att, e)), asm(intel).unwrap(), "{}", att);
    }
}

#[test]
fn dis_x64_evex_errors() {
    for (src, want) in [
        ("vaddps zmm0 {k0}, zmm1, zmm2", "k0"),
        ("vaddps zmm0 {z}, zmm1, zmm2", "write mask"),
        ("vmovdqu32 zmmword ptr [rax] {k1}{z}, zmm0", "{z}"),
        ("vpcompressd zmmword ptr [rax] {k1}{z}, zmm0", "{z}"),
        ("vextracti32x4 xmmword ptr [rax] {k1}{z}, zmm0, 0x1", "{z}"),
        ("vpcmpeqd k1 {k2}{z}, zmm0, zmm1", "{z}"),
        ("vaddps zmm0, zmm1 {k1}, zmm2", "destination"),
        ("vpsadbw zmm0 {k1}, zmm1, zmm2", "write mask"),
        ("vmovd xmm16 {k1}, eax", "write mask"),
        ("vpmovd2m k1 {k2}, zmm0", "write mask"),
        ("kmovw k1 {k2}, k3", "unsupported operands"),
        ("add eax {k1}, ebx", "unsupported operands"),
        ("vaddps zmm0, zmm1, dword ptr [rax]{1to8}", "broadcast"),
        ("vaddps zmm0, zmm1, dword ptr [rax]{1to3}", "broadcast"),
        ("vpaddb zmm0, zmm1, dword ptr [rax]{1to16}", "broadcast"),
        ("vaddps zmm0, zmm1, zmmword ptr [rax]{1to16}", "size mismatch"),
        ("vaddps zmm0, zmm1, zmm2{1to16}", "memory operand"),
        ("vaddps zmm0, zmm1, zmm2, {rn-sae}", "rounding"),
        ("vmovd zmm0, eax", "512-bit"),
        ("vextracti64x4 xmm0, ymm1, 0x1", "256-bit"),
        ("vaddps zmm0, zmm1, ymm2", "size mismatch"),
        ("vpermq zmm0, zmm1, ymm2", "size mismatch"),
        ("vmovdqu32 zmm0, ymmword ptr [rax]", "size mismatch"),
        ("vpmovm2d zmm0, zmmword ptr [rax]", "unsupported operands"),
        ("vbroadcasti32x4 zmm0, xmm1", "unsupported operands"),
        ("kmovw k1, rax", "unsupported operands"),
        ("kmovq k1, eax", "unsupported operands"),
        ("kandw k1, k2", "unsupported operands"),
        ("vpand zmm0, zmm1, zmm2", "zmm"),
        ("addps xmm16, xmm1", "xmm16"),
    ] {
        let e = asm(src).unwrap_err();
        assert!(e.msg.contains(want), "`{}`: got `{}`, wanted `{}`", src, e.msg, want);
    }
}
