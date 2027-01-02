//! Static pre-flight verifier for MakepadOS bare-metal kernel images (`#![no_std]`,
//! `#![forbid(unsafe_code)]`, zero allocations, zero external dependencies).
//!
//! Used both on the host / `relax_host` right after Relax AOT compilation and inside the kernel
//! itself before staging or `kexec`ing a newly compiled image:
//! - x86_64 ELF64 (`ET_EXEC`, `EM_X86_64`): validates strict W^X, link base, page alignment,
//!   non-overlapping segments, `<= 16 MiB`, entry inside executable text, and walks EVERY
//!   executable `PT_LOAD` with a compact 64-bit instruction-length decoder to reject all
//!   SSE/AVX/VEX/EVEX/x87/MMX instructions at true instruction boundaries while allowing the
//!   state save/restore family (`fxsave`/`fxrstor`, `xsave*`/`xrstor`, `xgetbv`/`xsetbv`) and
//!   `clflush`/`*fence`.
//! - ARM64 Linux `Image`: validates the 64-byte header, `ARM\x64` magic, 16 KiB-aligned
//!   `image_size <= 16 MiB`, and entry `b`/`bl` branch target inside the image.
#![forbid(unsafe_code)]

/// Maximum kernel image size mapped by early boot page tables and accepted by `kexec` (16 MiB).
pub const KEXEC_MAX_BYTES: usize = 16 * 1024 * 1024;
/// Required x86_64 higher-half kernel link base (`linker/x86_64.ld` / `abi::VA_KERNEL_BASE`).
pub const X86_64_KERNEL_LINK_BASE: u64 = 0xFFFF_FFFF_8000_0000;
/// Required ARM64 segment / `image_size` alignment (`linker/aarch64.ld` `ALIGN(16384)`).
pub const ARM64_SEGMENT_ALIGN: u64 = 16 * 1024;

const MAX_VERIFY_SEGMENTS: usize = 16;
const ELF_EHDR_LEN: usize = 64;
const ELF_PHDR_LEN: usize = 56;
const ET_EXEC: u16 = 2;
const EM_X86_64: u16 = 0x3E;
const PT_LOAD: u32 = 1;
const PF_X: u32 = 1;
const PF_W: u32 = 2;
const PAGE_4K: u64 = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KernelVerifyError {
    TooSmall,
    TooLarge,
    InvalidElfHeader,
    WrongMachine,
    WxViolation { seg: usize },
    EntryOutOfText { entry: u64 },
    BadLinkBase { got: u64, expected: u64 },
    BadAlignment { seg: usize, align: u64 },
    ForbiddenX86SimdInsn { va: u64, opcode: [u8; 4] },
    Arm64BadImageMagic,
    Arm64ImageSizeMismatch,
    Arm64PageSizeMismatch { got: u64, expected: u64 },
    Arm64EntryNotBranch,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VerifiedKernelInfo {
    pub entry_va: u64,
    pub link_base: u64,
    pub image_size: u64,
    pub text_bytes: u64,
    pub segment_count: usize,
    /// Translation granule advertised by the ARM64 Image, or zero for unspecified or x86_64.
    pub arm64_page_size: u64,
}

#[derive(Clone, Copy, Default)]
struct LoadSeg {
    flags: u32,
    offset: u64,
    vaddr: u64,
    filesz: u64,
    memsz: u64,
}

fn le16(b: &[u8], off: usize) -> Option<u16> {
    let s = b.get(off..off + 2)?;
    Some(u16::from_le_bytes([s[0], s[1]]))
}

fn le32(b: &[u8], off: usize) -> Option<u32> {
    let s = b.get(off..off + 4)?;
    Some(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn le64(b: &[u8], off: usize) -> Option<u64> {
    let s = b.get(off..off + 8)?;
    Some(u64::from_le_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]]))
}

/// Verifies an x86_64 ELF64 kernel:
/// 1. ELF64 `ET_EXEC`, `EM_X86_64`, entry inside an executable `PT_LOAD` at
///    `X86_64_KERNEL_LINK_BASE` (`0xFFFF_FFFF_8000_0000`).
/// 2. Strict W^X across all `PT_LOAD` segments, no overlapping VA page ranges, page-aligned
///    offsets congruent to `p_vaddr`, total mapped size and file size `<= 16 MiB`.
/// 3. Linear 64-bit x86_64 instruction-length decoder over EVERY executable `PT_LOAD`:
///    - ALLOWS `fxsave`/`fxsave64` (`0F AE /0`), `fxrstor`/`fxrstor64` (`0F AE /1`),
///      `clflush`/`clflushopt` (`0F AE /7`), `clwb` (`66 0F AE /6`), and `lfence`/`mfence`/`sfence`
///      (`0F AE /5,/6,/7` with `mod == 3`).
///    - ALLOWS `xsave`/`xrstor`/`xsaveopt` (`0F AE /4,/5,/6`) and `xsavec` (`0F C7 /4`) on memory,
///      each with or without REX.W, and `xgetbv`/`xsetbv` (`0F 01 D0`/`D1`); all without
///      `66`/`F2`/`F3`/`LOCK`, which select another instruction or raise `#UD`.
///    - ALLOWS of the other `0F C7` forms only `cmpxchg8b`/`cmpxchg16b` (`/1`), `vmptrld`/`vmclear`/
///      `vmxon` (none/`66`/`F3` `/6`) on memory, and `rdrand`/`rdseed` (`/6`,`/7` with `mod == 3`).
///    - REJECTS all SSE/SSE2/SSE3/SSSE3/SSE4/MMX (`0F 10..17`, `0F 28..2F`, `0F 50..7F`, `0F 0E`,
///      `0F C2`, `0F C4..C6`, `0F D0..FF`, `0F 38 ..`, `0F 3A ..`), `ldmxcsr`/`stmxcsr`,
///      `xsaves`/`xrstors`, ALL VEX (`C4`/`C5`), ALL EVEX (`62`), ALL x87 (`D8..DF`, `9B`).
pub fn verify_x86_64_kernel_elf(elf: &[u8]) -> Result<VerifiedKernelInfo, KernelVerifyError> {
    if elf.len() < ELF_EHDR_LEN {
        return Err(KernelVerifyError::TooSmall);
    }
    if elf.len() > KEXEC_MAX_BYTES {
        return Err(KernelVerifyError::TooLarge);
    }
    if &elf[0..4] != b"\x7fELF" || elf[4] != 2 || elf[5] != 1 {
        return Err(KernelVerifyError::InvalidElfHeader);
    }
    if le16(elf, 16) != Some(ET_EXEC) {
        return Err(KernelVerifyError::InvalidElfHeader);
    }
    if le16(elf, 18) != Some(EM_X86_64) {
        return Err(KernelVerifyError::WrongMachine);
    }
    let entry_va = le64(elf, 24).ok_or(KernelVerifyError::InvalidElfHeader)?;
    let phoff = le64(elf, 32).ok_or(KernelVerifyError::InvalidElfHeader)?;
    let phentsize = le16(elf, 54).ok_or(KernelVerifyError::InvalidElfHeader)? as u64;
    let phnum = le16(elf, 56).ok_or(KernelVerifyError::InvalidElfHeader)? as usize;
    let ph_bytes = (phnum as u64).checked_mul(ELF_PHDR_LEN as u64).ok_or(KernelVerifyError::InvalidElfHeader)?;
    let ph_end = phoff.checked_add(ph_bytes).ok_or(KernelVerifyError::InvalidElfHeader)?;
    if phentsize != ELF_PHDR_LEN as u64 || phnum == 0 || ph_end > elf.len() as u64 {
        return Err(KernelVerifyError::InvalidElfHeader);
    }
    let phoff_usize = usize::try_from(phoff).map_err(|_| KernelVerifyError::InvalidElfHeader)?;

    let mut segs = [LoadSeg::default(); MAX_VERIFY_SEGMENTS];
    let mut seg_count = 0usize;
    let mut min_va = u64::MAX;
    let mut max_end_va = 0u64;
    let mut text_bytes = 0u64;
    let mut entry_ok = false;

    for i in 0..phnum {
        let ph_start = phoff_usize + i * ELF_PHDR_LEN;
        let ph = elf.get(ph_start..ph_start + ELF_PHDR_LEN).ok_or(KernelVerifyError::InvalidElfHeader)?;
        let p_type = le32(ph, 0).ok_or(KernelVerifyError::InvalidElfHeader)?;
        if p_type != PT_LOAD {
            continue;
        }
        let flags = le32(ph, 4).ok_or(KernelVerifyError::InvalidElfHeader)?;
        let offset = le64(ph, 8).ok_or(KernelVerifyError::InvalidElfHeader)?;
        let vaddr = le64(ph, 16).ok_or(KernelVerifyError::InvalidElfHeader)?;
        let filesz = le64(ph, 32).ok_or(KernelVerifyError::InvalidElfHeader)?;
        let memsz = le64(ph, 40).ok_or(KernelVerifyError::InvalidElfHeader)?;
        let align = le64(ph, 48).ok_or(KernelVerifyError::InvalidElfHeader)?;

        if memsz == 0 {
            if filesz != 0 {
                return Err(KernelVerifyError::InvalidElfHeader);
            }
            continue;
        }
        if seg_count >= MAX_VERIFY_SEGMENTS {
            return Err(KernelVerifyError::InvalidElfHeader);
        }
        if (flags & PF_W) != 0 && (flags & PF_X) != 0 {
            return Err(KernelVerifyError::WxViolation { seg: i });
        }
        if align < PAGE_4K || !align.is_power_of_two() || (offset & (align - 1)) != (vaddr & (align - 1)) {
            return Err(KernelVerifyError::BadAlignment { seg: i, align });
        }
        if filesz > memsz {
            return Err(KernelVerifyError::InvalidElfHeader);
        }
        let file_end = offset.checked_add(filesz).ok_or(KernelVerifyError::InvalidElfHeader)?;
        if file_end > elf.len() as u64 {
            return Err(KernelVerifyError::InvalidElfHeader);
        }
        let va_end = vaddr.checked_add(memsz).ok_or(KernelVerifyError::InvalidElfHeader)?;
        let lo_page = vaddr & !(PAGE_4K - 1);
        let hi_page = va_end.checked_add(PAGE_4K - 1).ok_or(KernelVerifyError::InvalidElfHeader)? & !(PAGE_4K - 1);
        for other in &segs[..seg_count] {
            let o_lo = other.vaddr & !(PAGE_4K - 1);
            let o_end = other.vaddr.checked_add(other.memsz).ok_or(KernelVerifyError::InvalidElfHeader)?;
            let o_hi = o_end.checked_add(PAGE_4K - 1).ok_or(KernelVerifyError::InvalidElfHeader)? & !(PAGE_4K - 1);
            if lo_page < o_hi && o_lo < hi_page {
                return Err(KernelVerifyError::InvalidElfHeader);
            }
        }
        if vaddr < min_va {
            min_va = vaddr;
        }
        if hi_page > max_end_va {
            max_end_va = hi_page;
        }
        if (flags & PF_X) != 0 {
            let text_file_end = vaddr.checked_add(filesz).ok_or(KernelVerifyError::InvalidElfHeader)?;
            if entry_va >= vaddr && entry_va < text_file_end {
                entry_ok = true;
            }
            text_bytes = text_bytes.checked_add(filesz).ok_or(KernelVerifyError::InvalidElfHeader)?;
        }
        segs[seg_count] = LoadSeg { flags, offset, vaddr, filesz, memsz };
        seg_count += 1;
    }

    if seg_count == 0 {
        return Err(KernelVerifyError::InvalidElfHeader);
    }
    if min_va != X86_64_KERNEL_LINK_BASE {
        return Err(KernelVerifyError::BadLinkBase { got: min_va, expected: X86_64_KERNEL_LINK_BASE });
    }
    let image_size = max_end_va.checked_sub(min_va).ok_or(KernelVerifyError::InvalidElfHeader)?;
    if image_size > KEXEC_MAX_BYTES as u64 {
        return Err(KernelVerifyError::TooLarge);
    }
    if !entry_ok {
        return Err(KernelVerifyError::EntryOutOfText { entry: entry_va });
    }

    for seg in &segs[..seg_count] {
        if (seg.flags & PF_X) != 0 && seg.filesz > 0 {
            let off = usize::try_from(seg.offset).map_err(|_| KernelVerifyError::InvalidElfHeader)?;
            let len = usize::try_from(seg.filesz).map_err(|_| KernelVerifyError::InvalidElfHeader)?;
            let code = elf.get(off..off + len).ok_or(KernelVerifyError::InvalidElfHeader)?;
            scan_x86_64_text_no_simd(code, seg.vaddr)?;
        }
    }

    Ok(VerifiedKernelInfo {
        entry_va,
        link_base: min_va,
        image_size,
        text_bytes,
        segment_count: seg_count,
        arm64_page_size: 0,
    })
}

/// Verifies an ARM64 Linux `Image`:
/// 1. `len >= 64`, `len <= KEXEC_MAX_BYTES` (16 MiB), magic `ARM\x64` at offset 56.
/// 2. `image_size` (offset 16) `>= len`, `<= 16 MiB`, and aligned to `ARM64_SEGMENT_ALIGN` (16 KiB).
/// 3. First 4 bytes decode as a valid AArch64 `b` (`000101`) or `bl` (`100101`) branching inside
///    the image (`[4, len)`).
pub fn verify_arm64_kernel_image(img: &[u8]) -> Result<VerifiedKernelInfo, KernelVerifyError> {
    if img.len() < 64 {
        return Err(KernelVerifyError::TooSmall);
    }
    if img.len() > KEXEC_MAX_BYTES {
        return Err(KernelVerifyError::TooLarge);
    }
    if img.get(56..60) != Some(b"ARM\x64") {
        return Err(KernelVerifyError::Arm64BadImageMagic);
    }
    let text_offset = le64(img, 8).ok_or(KernelVerifyError::TooSmall)?;
    let image_size = le64(img, 16).ok_or(KernelVerifyError::TooSmall)?;
    let flags = le64(img, 24).ok_or(KernelVerifyError::TooSmall)?;
    if image_size < img.len() as u64
        || image_size > KEXEC_MAX_BYTES as u64
        || (image_size & (ARM64_SEGMENT_ALIGN - 1)) != 0
    {
        return Err(KernelVerifyError::Arm64ImageSizeMismatch);
    }
    let insn0 = le32(img, 0).ok_or(KernelVerifyError::TooSmall)?;
    let op = insn0 >> 26;
    if op != 0b000101 && op != 0b100101 {
        return Err(KernelVerifyError::Arm64EntryNotBranch);
    }
    let imm26 = ((insn0 as i32) << 6) >> 6;
    let target = (imm26 as i64).checked_mul(4).ok_or(KernelVerifyError::Arm64EntryNotBranch)?;
    if target < 4 || target >= img.len() as i64 {
        return Err(KernelVerifyError::Arm64EntryNotBranch);
    }

    Ok(VerifiedKernelInfo {
        entry_va: text_offset,
        link_base: text_offset,
        image_size,
        text_bytes: img.len() as u64,
        segment_count: 1,
        arm64_page_size: match (flags >> 1) & 3 {
            1 => 4096,
            2 => 16384,
            3 => 65536,
            _ => 0,
        },
    })
}

/// Verifies an Image and checks the header's translation granule against the running kernel.
pub fn verify_arm64_kernel_image_for_page_size(
    img: &[u8],
    expected_page_size: u64,
) -> Result<VerifiedKernelInfo, KernelVerifyError> {
    let info = verify_arm64_kernel_image(img)?;
    if info.arm64_page_size != expected_page_size {
        return Err(KernelVerifyError::Arm64PageSizeMismatch { got: info.arm64_page_size, expected: expected_page_size });
    }
    Ok(info)
}

fn opcode4(text: &[u8], start: usize) -> [u8; 4] {
    let mut out = [0u8; 4];
    let avail = text.len().saturating_sub(start).min(4);
    out[..avail].copy_from_slice(&text[start..start + avail]);
    out
}

fn decode_modrm(text: &[u8], pos: &mut usize) -> Option<(u8, u8, u8)> {
    let modrm = *text.get(*pos)?;
    *pos += 1;
    let m = modrm >> 6;
    let reg = (modrm >> 3) & 7;
    let rm = modrm & 7;
    if m == 3 {
        return Some((m, reg, rm));
    }
    let disp = if rm == 4 {
        let sib = *text.get(*pos)?;
        *pos += 1;
        let base = sib & 7;
        match m {
            0 if base == 5 => 4,
            0 => 0,
            1 => 1,
            _ => 4,
        }
    } else {
        match m {
            0 if rm == 5 => 4,
            0 => 0,
            1 => 1,
            _ => 4,
        }
    };
    let next = pos.checked_add(disp)?;
    if next > text.len() {
        return None;
    }
    *pos = next;
    Some((m, reg, rm))
}

fn consume_imm(text: &[u8], pos: &mut usize, n: usize) -> Option<()> {
    let next = pos.checked_add(n)?;
    if next > text.len() {
        return None;
    }
    *pos = next;
    Some(())
}

/// Decodes every instruction in an x86_64 64-bit executable segment linearly, rejecting any
/// SIMD/VEX/EVEX/MMX/x87 instruction strictly at true instruction boundaries.
pub fn scan_x86_64_text_no_simd(text: &[u8], base_va: u64) -> Result<(), KernelVerifyError> {
    let mut pos = 0usize;
    while pos < text.len() {
        let start = pos;
        let va = base_va.wrapping_add(start as u64);
        let mut pfx_66 = false;
        let mut pfx_67 = false;
        let mut pfx_f2 = false;
        let mut pfx_f3 = false;
        let mut pfx_lock = false;
        let mut pfx_count = 0usize;

        while pos < text.len() {
            match text[pos] {
                0x66 => pfx_66 = true,
                0x67 => pfx_67 = true,
                0xF2 => pfx_f2 = true,
                0xF3 => pfx_f3 = true,
                0xF0 => pfx_lock = true,
                0x26 | 0x2E | 0x36 | 0x3E | 0x64 | 0x65 => {}
                _ => break,
            }
            pos += 1;
            pfx_count += 1;
            if pfx_count > 14 {
                return Err(KernelVerifyError::InvalidElfHeader);
            }
        }

        let mut rex_w = false;
        if pos < text.len() && (text[pos] & 0xF0) == 0x40 {
            rex_w = (text[pos] & 0x08) != 0;
            pos += 1;
        }

        let Some(&op) = text.get(pos) else {
            return Err(KernelVerifyError::InvalidElfHeader);
        };
        pos += 1;

        let imm_z = if pfx_66 && !rex_w { 2usize } else { 4usize };
        let no_pfx = !pfx_66 && !pfx_f2 && !pfx_f3 && !pfx_lock;
        let imm_v = if rex_w { 8usize } else if pfx_66 { 2usize } else { 4usize };

        match op {
            // VEX (C4, C5), EVEX (62), x87 FPU (D8..=DF), x87 FWAIT (9B): strictly forbidden.
            0x62 | 0x9B | 0xC4 | 0xC5 | 0xD8..=0xDF => {
                return Err(KernelVerifyError::ForbiddenX86SimdInsn { va, opcode: opcode4(text, start) });
            }

            // Two-byte opcode map (0x0F ...).
            0x0F => {
                let Some(&op2) = text.get(pos) else {
                    return Err(KernelVerifyError::InvalidElfHeader);
                };
                pos += 1;
                match op2 {
                    // Forbidden SIMD/SSE/MMX/3DNow/SSSE3/SSE4 maps and instructions.
                    // Note: 0F 38 allows ONLY Intel VMX `66 0F 38 80/81` (INVEPT/INVVPID);
                    // 0F 78/79 allows ONLY bare-prefix Intel VMX VMREAD/VMWRITE.
                    0x0E
                    | 0x10..=0x17
                    | 0x28..=0x2F
                    | 0x3A
                    | 0x50..=0x77
                    | 0x7A..=0x7F
                    | 0xC2
                    | 0xC4..=0xC6
                    | 0xD0..=0xFF => {
                        return Err(KernelVerifyError::ForbiddenX86SimdInsn { va, opcode: opcode4(text, start) });
                    }

                    // 0F 38 map: allow ONLY `66 0F 38 80` (INVEPT) and `66 0F 38 81` (INVVPID).
                    0x38 => {
                        let Some(&op3) = text.get(pos) else {
                            return Err(KernelVerifyError::InvalidElfHeader);
                        };
                        pos += 1;
                        if pfx_66 && !pfx_f2 && !pfx_f3 && (op3 == 0x80 || op3 == 0x81) {
                            decode_modrm(text, &mut pos).ok_or(KernelVerifyError::InvalidElfHeader)?;
                        } else {
                            return Err(KernelVerifyError::ForbiddenX86SimdInsn { va, opcode: opcode4(text, start) });
                        }
                    }

                    // Intel VMX VMREAD (0F 78) and VMWRITE (0F 79): bare prefix only (reject 66/F2/F3 SSE4a).
                    0x78 | 0x79 => {
                        if !pfx_66 && !pfx_f2 && !pfx_f3 {
                            decode_modrm(text, &mut pos).ok_or(KernelVerifyError::InvalidElfHeader)?;
                        } else {
                            return Err(KernelVerifyError::ForbiddenX86SimdInsn { va, opcode: opcode4(text, start) });
                        }
                    }

                    // Grp15 (0F AE /r): strict allowlist for fxsave/fxrstor/xsave/xrstor/xsaveopt/
                    // clflush/clwb/*fence/rdwr*base.
                    0xAE => {
                        let (m, reg, _rm) = decode_modrm(text, &mut pos)
                            .ok_or(KernelVerifyError::InvalidElfHeader)?;
                        let allowed = if m != 3 {
                            // mem forms: fxsave (/0), fxrstor (/1), xsave (/4), xrstor (/5), xsaveopt (/6),
                            // clflush/clflushopt (/7), clwb (66 /6)
                            let no_rep = !pfx_f2 && !pfx_f3;
                            (no_rep && !pfx_66 && (reg == 0 || reg == 1))
                                || (no_pfx && matches!(reg, 4..=6))
                                || (no_rep && reg == 7)
                                || (no_rep && pfx_66 && reg == 6)
                        } else {
                            // reg forms: lfence (/5), mfence (/6), sfence (/7), rd/wr fs/gs base (F3 /0..3)
                            (!pfx_66 && !pfx_f2 && !pfx_f3 && matches!(reg, 5..=7))
                                || (pfx_f3 && !pfx_66 && !pfx_f2 && reg <= 3)
                        };
                        if !allowed {
                            return Err(KernelVerifyError::ForbiddenX86SimdInsn { va, opcode: opcode4(text, start) });
                        }
                    }

                    // Grp7 (0F 01 /r): allow sgdt/sidt/lgdt/lidt/invlpg/swapgs/rdtscp, and xgetbv (D0) /
                    // xsetbv (D1) without a 66/F2/F3/LOCK prefix.
                    0x01 => {
                        let (m, reg, rm) = decode_modrm(text, &mut pos)
                            .ok_or(KernelVerifyError::InvalidElfHeader)?;
                        if m == 3 && reg == 2 && (rm == 0 || rm == 1) && !no_pfx {
                            return Err(KernelVerifyError::ForbiddenX86SimdInsn { va, opcode: opcode4(text, start) });
                        }
                    }

                    // Grp9 (0F C7 /r): strict allowlist.
                    0xC7 => {
                        let (m, reg, _rm) = decode_modrm(text, &mut pos)
                            .ok_or(KernelVerifyError::InvalidElfHeader)?;
                        let allowed = if m != 3 {
                            match reg {
                                // cmpxchg8b/cmpxchg16b, usually with LOCK
                                1 => !pfx_66 && !pfx_f2 && !pfx_f3,
                                // xsavec
                                4 => no_pfx,
                                // vmptrld (no prefix), vmclear (66), vmxon (F3)
                                6 => !pfx_f2 && !pfx_lock && !(pfx_66 && pfx_f3),
                                _ => false,
                            }
                        } else {
                            // rdrand (/6), rdseed (/7); 66 selects the 16-bit destination
                            matches!(reg, 6 | 7) && !pfx_f2 && !pfx_f3 && !pfx_lock
                        };
                        if !allowed {
                            return Err(KernelVerifyError::ForbiddenX86SimdInsn { va, opcode: opcode4(text, start) });
                        }
                    }

                    // MOV CRn / DRn (0F 20..=23): always a 1-byte register ModRM (no SIB/disp).
                    0x20..=0x23 => {
                        consume_imm(text, &mut pos, 1).ok_or(KernelVerifyError::InvalidElfHeader)?;
                    }

                    // No ModRM, no immediate.
                    0x05..=0x09 | 0x0B | 0x30..=0x35 | 0x37 | 0xA0..=0xA2 | 0xA8..=0xAA | 0xC8..=0xCF => {}

                    // Jcc rel32.
                    0x80..=0x8F => {
                        consume_imm(text, &mut pos, 4).ok_or(KernelVerifyError::InvalidElfHeader)?;
                    }

                    // ModRM + imm8 (SHLD, SHRD, Grp8 BT/BTS/BTR/BTC).
                    0xA4 | 0xAC | 0xBA => {
                        decode_modrm(text, &mut pos).ok_or(KernelVerifyError::InvalidElfHeader)?;
                        consume_imm(text, &mut pos, 1).ok_or(KernelVerifyError::InvalidElfHeader)?;
                    }

                    // ModRM only (integer / system instructions).
                    0x00
                    | 0x02..=0x03
                    | 0x0D
                    | 0x18..=0x1F
                    | 0x40..=0x4F
                    | 0x90..=0x9F
                    | 0xA3
                    | 0xA5
                    | 0xAB
                    | 0xAD
                    | 0xAF
                    | 0xB0..=0xB9
                    | 0xBB..=0xC1
                    | 0xC3 => {
                        decode_modrm(text, &mut pos).ok_or(KernelVerifyError::InvalidElfHeader)?;
                    }

                    _ => return Err(KernelVerifyError::InvalidElfHeader),
                }
            }

            // 1-byte opcodes: ModRM only.
            0x00..=0x03
            | 0x08..=0x0B
            | 0x10..=0x13
            | 0x18..=0x1B
            | 0x20..=0x23
            | 0x28..=0x2B
            | 0x30..=0x33
            | 0x38..=0x3B
            | 0x63
            | 0x84..=0x8F
            | 0xD0..=0xD3
            | 0xFE
            | 0xFF => {
                decode_modrm(text, &mut pos).ok_or(KernelVerifyError::InvalidElfHeader)?;
            }

            // 1-byte opcodes: no operands.
            0x50..=0x5F
            | 0x6C..=0x6F
            | 0x90..=0x99
            | 0x9C..=0x9F
            | 0xA4..=0xA7
            | 0xAA..=0xAF
            | 0xC3
            | 0xC9
            | 0xCB
            | 0xCC
            | 0xCF
            | 0xD7
            | 0xEC..=0xEF
            | 0xF1
            | 0xF4..=0xF5
            | 0xF8..=0xFD => {}

            // 1-byte opcodes: imm8 only.
            0x04
            | 0x0C
            | 0x14
            | 0x1C
            | 0x24
            | 0x2C
            | 0x34
            | 0x3C
            | 0x6A
            | 0x70..=0x7F
            | 0xA8
            | 0xB0..=0xB7
            | 0xCD
            | 0xE0..=0xE7
            | 0xEB => {
                consume_imm(text, &mut pos, 1).ok_or(KernelVerifyError::InvalidElfHeader)?;
            }

            // 1-byte opcodes: imm_z (16-bit if 0x66 without REX.W, else 32-bit).
            0x05 | 0x0D | 0x15 | 0x1D | 0x25 | 0x2D | 0x35 | 0x3D | 0x68 | 0xA9 => {
                consume_imm(text, &mut pos, imm_z).ok_or(KernelVerifyError::InvalidElfHeader)?;
            }

            // CALL/JMP rel32.
            0xE8 | 0xE9 => {
                consume_imm(text, &mut pos, 4).ok_or(KernelVerifyError::InvalidElfHeader)?;
            }

            // RET/RETF imm16.
            0xC2 | 0xCA => {
                consume_imm(text, &mut pos, 2).ok_or(KernelVerifyError::InvalidElfHeader)?;
            }

            // ENTER imm16, imm8.
            0xC8 => {
                consume_imm(text, &mut pos, 3).ok_or(KernelVerifyError::InvalidElfHeader)?;
            }

            // MOV AL/rAX, moffs (64-bit address unless 0x67 overrides to 32-bit).
            0xA0..=0xA3 => {
                let moffs = if pfx_67 { 4 } else { 8 };
                consume_imm(text, &mut pos, moffs).ok_or(KernelVerifyError::InvalidElfHeader)?;
            }

            // MOV r, imm16/32/64.
            0xB8..=0xBF => {
                consume_imm(text, &mut pos, imm_v).ok_or(KernelVerifyError::InvalidElfHeader)?;
            }

            // ModRM + imm8.
            0x6B | 0x80 | 0x83 | 0xC0..=0xC1 | 0xC6 => {
                decode_modrm(text, &mut pos).ok_or(KernelVerifyError::InvalidElfHeader)?;
                consume_imm(text, &mut pos, 1).ok_or(KernelVerifyError::InvalidElfHeader)?;
            }

            // ModRM + imm_z.
            0x69 | 0x81 | 0xC7 => {
                decode_modrm(text, &mut pos).ok_or(KernelVerifyError::InvalidElfHeader)?;
                consume_imm(text, &mut pos, imm_z).ok_or(KernelVerifyError::InvalidElfHeader)?;
            }

            // Grp3 r/m8 (0xF6): TEST (/0, /1) has imm8; NOT/NEG/MUL/IMUL/DIV/IDIV have no imm.
            0xF6 => {
                let (_m, reg, _rm) = decode_modrm(text, &mut pos).ok_or(KernelVerifyError::InvalidElfHeader)?;
                if reg <= 1 {
                    consume_imm(text, &mut pos, 1).ok_or(KernelVerifyError::InvalidElfHeader)?;
                }
            }

            // Grp3 r/m (0xF7): TEST (/0, /1) has imm_z; NOT/NEG/MUL/IMUL/DIV/IDIV have no imm.
            0xF7 => {
                let (_m, reg, _rm) = decode_modrm(text, &mut pos).ok_or(KernelVerifyError::InvalidElfHeader)?;
                if reg <= 1 {
                    consume_imm(text, &mut pos, imm_z).ok_or(KernelVerifyError::InvalidElfHeader)?;
                }
            }

            _ => return Err(KernelVerifyError::InvalidElfHeader),
        }

        if pos <= start {
            return Err(KernelVerifyError::InvalidElfHeader);
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::vec;
    use std::vec::Vec;

    pub(crate) fn build_minimal_x86_64_elf(text: &[u8], flags: u32, vaddr: u64, entry: u64, align: u64) -> Vec<u8> {
        let bias = 4096usize;
        let mut elf = vec![0u8; bias + text.len().max(1)];
        elf[0..4].copy_from_slice(b"\x7fELF");
        elf[4] = 2; // 64-bit
        elf[5] = 1; // little-endian
        elf[6] = 1; // EV_CURRENT
        elf[16..18].copy_from_slice(&ET_EXEC.to_le_bytes());
        elf[18..20].copy_from_slice(&EM_X86_64.to_le_bytes());
        elf[20..24].copy_from_slice(&1u32.to_le_bytes());
        elf[24..32].copy_from_slice(&entry.to_le_bytes());
        elf[32..40].copy_from_slice(&64u64.to_le_bytes());
        elf[52..54].copy_from_slice(&64u16.to_le_bytes());
        elf[54..56].copy_from_slice(&56u16.to_le_bytes());
        elf[56..58].copy_from_slice(&1u16.to_le_bytes());

        // Single PT_LOAD program header at offset 64.
        let ph = 64usize;
        elf[ph..ph + 4].copy_from_slice(&PT_LOAD.to_le_bytes());
        elf[ph + 4..ph + 8].copy_from_slice(&flags.to_le_bytes());
        elf[ph + 8..ph + 16].copy_from_slice(&(bias as u64).to_le_bytes());
        elf[ph + 16..ph + 24].copy_from_slice(&vaddr.to_le_bytes());
        elf[ph + 24..ph + 32].copy_from_slice(&vaddr.to_le_bytes());
        elf[ph + 32..ph + 40].copy_from_slice(&(text.len() as u64).to_le_bytes());
        elf[ph + 40..ph + 48].copy_from_slice(&(text.len() as u64).to_le_bytes());
        elf[ph + 48..ph + 56].copy_from_slice(&align.to_le_bytes());
        elf[bias..bias + text.len()].copy_from_slice(text);
        elf
    }

    #[test]
    fn kernel_verify_x86_64_accepts_fxsave_rejects_movups_vex_x87() {
        let base = X86_64_KERNEL_LINK_BASE;
        // Valid kernel code containing:
        // - mov rax, 0xC4C562D8D9DEDF0F (immediate full of VEX/EVEX/x87-looking bytes!)
        // - fxsave64 [rdi] (48 0F AE 07)
        // - fxrstor64 [rsi] (48 0F AE 0E)
        // - clflush [rdi] (0F AE 3F)
        // - lfence / mfence / sfence (0F AE E8 / F0 / F8)
        // - lgdt [rax] (0F 01 10), mov cr3, rax (0F 22 D8), ret (C3)
        let good_text: &[u8] = &[
            0x48, 0xB8, 0x0F, 0xDF, 0xDE, 0xD9, 0xD8, 0x62, 0xC5, 0xC4, // movabs rax, 0xC4C562D8D9DEDF0F
            0x48, 0x0F, 0xAE, 0x07, // fxsave64 [rdi]
            0x48, 0x0F, 0xAE, 0x0E, // fxrstor64 [rsi]
            0x0F, 0xAE, 0x3F, // clflush [rdi]
            0x0F, 0xAE, 0xE8, // lfence
            0x0F, 0xAE, 0xF0, // mfence
            0x0F, 0xAE, 0xF8, // sfence
            0x0F, 0x01, 0x10, // lgdt [rax]
            0x0F, 0x22, 0xD8, // mov cr3, rax
            0xC3, // ret
        ];
        let elf = build_minimal_x86_64_elf(good_text, 5, base, base, 4096);
        let info = verify_x86_64_kernel_elf(&elf).expect("fxsave64/fxrstor64 and immediate bytes must pass");
        assert_eq!(info.entry_va, base);
        assert_eq!(info.link_base, base);
        assert_eq!(info.text_bytes, good_text.len() as u64);

        // Reject movups xmm0, [rdi] (0F 10 07)
        let mut movups = good_text.to_vec();
        let bad_off = movups.len() as u64;
        movups.extend_from_slice(&[0x0F, 0x10, 0x07, 0xC3]);
        let err = verify_x86_64_kernel_elf(&build_minimal_x86_64_elf(&movups, 5, base, base, 4096)).unwrap_err();
        assert_eq!(err, KernelVerifyError::ForbiddenX86SimdInsn { va: base + bad_off, opcode: [0x0F, 0x10, 0x07, 0xC3] });

        // Reject VEX vzeroupper (C5 F8 77)
        let vex = [0x90u8, 0xC5, 0xF8, 0x77, 0xC3];
        let err = verify_x86_64_kernel_elf(&build_minimal_x86_64_elf(&vex, 5, base, base, 4096)).unwrap_err();
        assert_eq!(err, KernelVerifyError::ForbiddenX86SimdInsn { va: base + 1, opcode: [0xC5, 0xF8, 0x77, 0xC3] });

        // Reject 3-byte VEX (C4 E2 7D 18 07)
        let vex3 = [0xC4, 0xE2, 0x7D, 0x18, 0x07];
        assert!(matches!(
            verify_x86_64_kernel_elf(&build_minimal_x86_64_elf(&vex3, 5, base, base, 4096)),
            Err(KernelVerifyError::ForbiddenX86SimdInsn { va, .. }) if va == base
        ));

        // Reject EVEX (62 F1 7C 48 28 C0)
        let evex = [0x62, 0xF1, 0x7C, 0x48, 0x28, 0xC0];
        assert!(matches!(
            verify_x86_64_kernel_elf(&build_minimal_x86_64_elf(&evex, 5, base, base, 4096)),
            Err(KernelVerifyError::ForbiddenX86SimdInsn { va, .. }) if va == base
        ));

        // Reject x87 fldz (D9 EE)
        let x87 = [0x90, 0x90, 0xD9, 0xEE, 0xC3];
        assert!(matches!(
            verify_x86_64_kernel_elf(&build_minimal_x86_64_elf(&x87, 5, base, base, 4096)),
            Err(KernelVerifyError::ForbiddenX86SimdInsn { va, .. }) if va == base + 2
        ));

        // Reject ldmxcsr [rdi] (0F AE 17)
        let ldmxcsr = [0x0F, 0xAE, 0x17, 0xC3];
        assert!(matches!(
            verify_x86_64_kernel_elf(&build_minimal_x86_64_elf(&ldmxcsr, 5, base, base, 4096)),
            Err(KernelVerifyError::ForbiddenX86SimdInsn { .. })
        ));
    }

    /// Scans `insn` after a `nop` and before `ud2; ret`.
    fn scan_one(insn: &[u8]) -> Result<(), KernelVerifyError> {
        let mut text = vec![0x90];
        text.extend_from_slice(insn);
        text.extend_from_slice(&[0x0F, 0x0B, 0xC3]);
        scan_x86_64_text_no_simd(&text, X86_64_KERNEL_LINK_BASE)
    }

    fn assert_accepted(insn: &[u8]) {
        assert_eq!(scan_one(insn), Ok(()), "{insn:02X?}");
    }

    fn assert_forbidden(insn: &[u8]) {
        let va = X86_64_KERNEL_LINK_BASE + 1;
        assert!(matches!(scan_one(insn), Err(KernelVerifyError::ForbiddenX86SimdInsn { va: at, .. }) if at == va),
            "{insn:02X?}: {:?}", scan_one(insn));
    }

    #[test]
    fn kernel_verify_x86_64_accepts_xsave_family_on_memory_without_prefixes() {
        // xsave, xrstor, xsaveopt, xsavec
        for (op, reg) in [(0xAE, 4u8), (0xAE, 5), (0xAE, 6), (0xC7, 4)] {
            // [rdi], [rsp], [rip+disp32], [rdi+disp8], [rdi+disp32]
            for (rm, tail) in [(0x07u8, &[][..]), (0x04, &[0x24]), (0x05, &[0x0F; 4]), (0x47, &[0x0F]), (0x87, &[0x0F; 4])] {
                let mut insn = vec![0x0F, op, rm | reg << 3];
                insn.extend_from_slice(tail);
                assert_accepted(&insn);
                // REX.W (the *64 form), REX.B (r8..r15 base), both
                for rex in [0x48, 0x41, 0x49] {
                    let mut wide = vec![rex];
                    wide.extend_from_slice(&insn);
                    assert_accepted(&wide);
                }
                for pfx in [0xF2, 0xF3, 0xF0] {
                    let mut bad = vec![pfx, 0x48];
                    bad.extend_from_slice(&insn);
                    assert_forbidden(&bad);
                }
            }
        }
        // 66 turns xsaveopt into clwb; the others have no 66 form.
        assert_accepted(&[0x66, 0x0F, 0xAE, 0x37]);
        for insn in [[0x66, 0x0F, 0xAE, 0x27], [0x66, 0x0F, 0xAE, 0x2F], [0x66, 0x0F, 0xC7, 0x27]] {
            assert_forbidden(&insn);
        }
        // Register forms: 0F AE /4 and 0F C7 /4 have none, 0F AE /5 and /6 are fences.
        assert_forbidden(&[0x0F, 0xAE, 0xE7]);
        assert_forbidden(&[0x0F, 0xC7, 0xE7]);
        assert_forbidden(&[0x48, 0x0F, 0xC7, 0xE7]);
        // A truncated operand is malformed.
        assert_eq!(scan_x86_64_text_no_simd(&[0x0F, 0xC7, 0xA7, 0, 0], 0), Err(KernelVerifyError::InvalidElfHeader));
    }

    #[test]
    fn kernel_verify_x86_64_accepts_xgetbv_xsetbv_without_prefixes() {
        for modrm in [0xD0, 0xD1] {
            assert_accepted(&[0x0F, 0x01, modrm]);
            assert_accepted(&[0x48, 0x0F, 0x01, modrm]);
            for pfx in [0x66, 0xF2, 0xF3, 0xF0] {
                assert_forbidden(&[pfx, 0x0F, 0x01, modrm]);
            }
        }
    }

    #[test]
    fn kernel_verify_x86_64_0f_c7_is_an_exact_allowlist() {
        // Every ModRM under every mandatory prefix, with and without REX.W.
        for modrm in 0..=0xFFu8 {
            let (mem, reg) = (modrm < 0xC0, (modrm >> 3) & 7);
            for pfx in [None, Some(0x66), Some(0xF3), Some(0xF2), Some(0xF0)] {
                for rex in [None, Some(0x48)] {
                    let mut insn: Vec<u8> = pfx.into_iter().chain(rex).chain([0x0F, 0xC7, modrm]).collect();
                    let (m, rm) = (modrm >> 6, modrm & 7);
                    if mem && rm == 4 {
                        insn.push(0x24);
                    }
                    let disp = match m { 1 => 1, 2 => 4, 0 if rm == 5 => 4, _ => 0 };
                    insn.resize(insn.len() + disp, 0x0F);
                    let valid = match (mem, reg, pfx) {
                        (true, 1, None | Some(0xF0)) => true, // cmpxchg8b/16b, lock cmpxchg8b/16b
                        (true, 4, None) => true, // xsavec
                        (true, 6, None | Some(0x66 | 0xF3)) => true, // vmptrld, vmclear, vmxon
                        (false, 6 | 7, None | Some(0x66)) => true, // rdrand, rdseed
                        _ => false,
                    };
                    if valid { assert_accepted(&insn) } else { assert_forbidden(&insn) }
                }
            }
        }
        // Two prefixes never combine into an accepted form.
        assert_forbidden(&[0x66, 0xF3, 0x0F, 0xC7, 0x37]);
        assert_forbidden(&[0xF0, 0x66, 0x0F, 0xC7, 0x37]);
    }

    #[test]
    fn kernel_verify_x86_64_rejects_wx_and_bad_entry() {
        let base = X86_64_KERNEL_LINK_BASE;
        let ret = [0xC3u8];

        // W^X violation (PF_R | PF_W | PF_X = 7)
        let wx = build_minimal_x86_64_elf(&ret, 7, base, base, 4096);
        assert_eq!(verify_x86_64_kernel_elf(&wx), Err(KernelVerifyError::WxViolation { seg: 0 }));

        // Entry outside executable text
        let bad_entry = build_minimal_x86_64_elf(&ret, 5, base, base + 0x100, 4096);
        assert_eq!(verify_x86_64_kernel_elf(&bad_entry), Err(KernelVerifyError::EntryOutOfText { entry: base + 0x100 }));

        // Wrong link base
        let bad_base = build_minimal_x86_64_elf(&ret, 5, 0xFFFF_8000_0000_0000, 0xFFFF_8000_0000_0000, 4096);
        assert_eq!(
            verify_x86_64_kernel_elf(&bad_base),
            Err(KernelVerifyError::BadLinkBase { got: 0xFFFF_8000_0000_0000, expected: base })
        );

        // Bad alignment (< 4096)
        let bad_align = build_minimal_x86_64_elf(&ret, 5, base, base, 256);
        assert_eq!(verify_x86_64_kernel_elf(&bad_align), Err(KernelVerifyError::BadAlignment { seg: 0, align: 256 }));
    }

    #[test]
    fn verify_arm64_page_size_header_flags_unit() {
        let mut img = [0u8; 128];
        img[..4].copy_from_slice(&0x1400_0010u32.to_le_bytes());
        img[16..24].copy_from_slice(&ARM64_SEGMENT_ALIGN.to_le_bytes());
        img[56..60].copy_from_slice(b"ARM\x64");
        for (flags, granule) in [(0x8u64, 0), (0xa, 4096), (0xc, 16384), (0xe, 65536)] {
            img[24..32].copy_from_slice(&flags.to_le_bytes());
            assert_eq!(verify_arm64_kernel_image_for_page_size(&img, granule).unwrap().arm64_page_size, granule);
            let other = if granule == 4096 { 16384 } else { 4096 };
            assert_eq!(verify_arm64_kernel_image_for_page_size(&img, other),
                Err(KernelVerifyError::Arm64PageSizeMismatch { got: granule, expected: other }));
        }
    }

    #[test]
    fn kernel_verify_arm64_image_header_and_align_16k() {
        let make_img = |branch: u32, image_size: u64, magic: &[u8; 4]| {
            let mut img = vec![0u8; 128];
            img[0..4].copy_from_slice(&branch.to_le_bytes());
            img[16..24].copy_from_slice(&image_size.to_le_bytes());
            img[56..60].copy_from_slice(magic);
            img
        };
        // `b +64` -> imm26 = 16 -> 0x1400_0010
        let valid = make_img(0x1400_0010, ARM64_SEGMENT_ALIGN * 2, b"ARM\x64");
        let info = verify_arm64_kernel_image(&valid).expect("valid 16 KiB-aligned ARM64 Image");
        assert_eq!(info.image_size, ARM64_SEGMENT_ALIGN * 2);

        // Bad magic
        let bad_magic = make_img(0x1400_0010, ARM64_SEGMENT_ALIGN, b"NOPE");
        assert_eq!(verify_arm64_kernel_image(&bad_magic), Err(KernelVerifyError::Arm64BadImageMagic));

        // Non-16 KiB-aligned image_size (4 KiB only)
        let bad_size = make_img(0x1400_0010, 4096, b"ARM\x64");
        assert_eq!(verify_arm64_kernel_image(&bad_size), Err(KernelVerifyError::Arm64ImageSizeMismatch));

        // Non-branch entry instruction (NOP = 0xD503_201F)
        let bad_entry = make_img(0xD503_201F, ARM64_SEGMENT_ALIGN, b"ARM\x64");
        assert_eq!(verify_arm64_kernel_image(&bad_entry), Err(KernelVerifyError::Arm64EntryNotBranch));

        // Branch target outside image
        let oob_entry = make_img(0x1400_1000, ARM64_SEGMENT_ALIGN, b"ARM\x64");
        assert_eq!(verify_arm64_kernel_image(&oob_entry), Err(KernelVerifyError::Arm64EntryNotBranch));
    }
}
