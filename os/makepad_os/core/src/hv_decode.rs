//! Deterministic O(1) x86_64 guest MMIO instruction decoder (`MOV`, `MOVZX`, `MOVSX`, `MOVSXD`,
//! `MOV moffs`).
//!
//! Pure `#![forbid(unsafe_code)]`, `#![no_std]`, allocation-free, host-testable.
#![forbid(unsafe_code)]

use crate::hal::HalError;
use crate::hv::VcpuRegs;

/// Maximum length of a valid x86_64 instruction in bytes.
pub const X86_MAX_INSN_LEN: usize = 15;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MmioOp {
    Read { dst_reg: u8, size: u8, sign_extend: bool },
    Write { src: MmioWriteSrc, size: u8 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MmioWriteSrc {
    Reg(u8),
    Imm(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecodedMmio {
    pub op: MmioOp,
    pub insn_len: u8,
}

/// Decodes the instruction at guest RIP that faulted on an MMIO GPA.
///
/// Supports:
/// - `0x88` / `0x89` (`MOV r/m, r`)
/// - `0x8A` / `0x8B` (`MOV r, r/m`)
/// - `0xC6` / `0xC7` (`MOV r/m, imm`)
/// - `0x0F 0xB6` / `0x0F 0xB7` (`MOVZX`)
/// - `0x0F 0xBE` / `0x0F 0xBF` (`MOVSX`)
/// - `0x63` with `REX.W` (`MOVSXD r64, r/m32`)
/// - `0xA0..=0xA3` (`MOV moffs`)
/// with optional `0x66` (operand-size), `0x67` (address-size), segment overrides, `REX`
/// (`0x40..=0x4F`), `ModRM` + `SIB` + `disp8`/`disp32`.
pub fn decode_mmio(bytes: &[u8], is_64bit: bool) -> Result<DecodedMmio, HalError> {
    decode_mmio_with_dst_width(bytes, is_64bit).map(|(decoded, _)| decoded)
}

/// Same as `decode_mmio`, additionally returning `dst_width` (1, 2, 4, or 8 bytes) for
/// `MmioOp::Read` so the hypervisor preserves upper bits on 8/16-bit `MOV` while zero-extending
/// 32-bit `MOV` / `MOVZX` / `MOVSX` destinations into 64-bit registers per x86_64 semantics.
pub fn decode_mmio_with_dst_width(bytes: &[u8], is_64bit: bool) -> Result<(DecodedMmio, u8), HalError> {
    let limit = bytes.len().min(X86_MAX_INSN_LEN);
    let buf = &bytes[..limit];
    let mut pos = 0usize;

    let mut op_size_66 = false;
    let mut addr_size_67 = false;

    // 1. Legacy prefixes
    while pos < buf.len() {
        match buf[pos] {
            0x66 => {
                op_size_66 = true;
                pos += 1;
            }
            0x67 => {
                addr_size_67 = true;
                pos += 1;
            }
            0x26 | 0x2E | 0x36 | 0x3E | 0x64 | 0x65 => {
                pos += 1; // segment override
            }
            // LOCK (0xF0) / REPNE (0xF2) / REP (0xF3) are not valid on MMIO MOV/MOVZX/MOVSX.
            0xF0 | 0xF2 | 0xF3 => return Err(HalError::Unsupported),
            _ => break,
        }
    }

    // 2. Optional REX prefix in 64-bit mode (must immediately precede opcode).
    let mut rex_present = false;
    let mut rex_w = false;
    let mut rex_r = false;
    if is_64bit && pos < buf.len() && (0x40..=0x4F).contains(&buf[pos]) {
        let rex = buf[pos];
        rex_present = true;
        rex_w = rex & 0x08 != 0;
        rex_r = rex & 0x04 != 0;
        pos += 1;
    }

    let op_size: u8 = if is_64bit && rex_w {
        8
    } else if op_size_66 {
        2
    } else {
        4
    };

    let opcode = *buf.get(pos).ok_or(HalError::InvalidArg)?;
    pos += 1;

    let parse_modrm_mem = |pos: &mut usize| -> Result<u8, HalError> {
        let modrm = *buf.get(*pos).ok_or(HalError::InvalidArg)?;
        *pos += 1;
        let mod_bits = modrm >> 6;
        let reg = (modrm >> 3) & 7;
        let rm = modrm & 7;

        // Register-register encoding cannot fault on an MMIO GPA.
        if mod_bits == 3 {
            return Err(HalError::Unsupported);
        }

        if !is_64bit && addr_size_67 {
            // 16-bit addressing mode.
            match mod_bits {
                0 if rm == 6 => *pos += 2,
                0 => {}
                1 => *pos += 1,
                2 => *pos += 2,
                _ => return Err(HalError::Unsupported),
            }
        } else {
            // 32-bit or 64-bit addressing mode (identical ModRM/SIB/disp byte lengths).
            if rm == 4 {
                let sib = *buf.get(*pos).ok_or(HalError::InvalidArg)?;
                *pos += 1;
                let base = sib & 7;
                match mod_bits {
                    0 if base == 5 => *pos += 4,
                    0 => {}
                    1 => *pos += 1,
                    2 => *pos += 4,
                    _ => return Err(HalError::Unsupported),
                }
            } else {
                match mod_bits {
                    0 if rm == 5 => *pos += 4, // disp32 or RIP-relative disp32
                    0 => {}
                    1 => *pos += 1,
                    2 => *pos += 4,
                    _ => return Err(HalError::Unsupported),
                }
            }
        }

        if *pos > buf.len() {
            return Err(HalError::InvalidArg);
        }
        Ok(reg)
    };

    let (op, dst_width) = match opcode {
        // MOV r/m8, r8
        0x88 => {
            let reg = parse_modrm_mem(&mut pos)?;
            if !rex_present && reg >= 4 {
                return Err(HalError::Unsupported); // AH/CH/DH/BH
            }
            let src_reg = reg | (u8::from(rex_r) << 3);
            (MmioOp::Write { src: MmioWriteSrc::Reg(src_reg), size: 1 }, 0)
        }
        // MOV r/m16/32/64, r16/32/64
        0x89 => {
            let reg = parse_modrm_mem(&mut pos)?;
            let src_reg = reg | (u8::from(rex_r) << 3);
            (MmioOp::Write { src: MmioWriteSrc::Reg(src_reg), size: op_size }, 0)
        }
        // MOV r8, r/m8
        0x8A => {
            let reg = parse_modrm_mem(&mut pos)?;
            if !rex_present && reg >= 4 {
                return Err(HalError::Unsupported); // AH/CH/DH/BH
            }
            let dst_reg = reg | (u8::from(rex_r) << 3);
            (MmioOp::Read { dst_reg, size: 1, sign_extend: false }, 1)
        }
        // MOV r16/32/64, r/m16/32/64
        0x8B => {
            let reg = parse_modrm_mem(&mut pos)?;
            let dst_reg = reg | (u8::from(rex_r) << 3);
            (MmioOp::Read { dst_reg, size: op_size, sign_extend: false }, op_size)
        }
        // MOVSXD r64, r/m32 (64-bit mode with REX.W)
        0x63 if is_64bit && rex_w => {
            let reg = parse_modrm_mem(&mut pos)?;
            let dst_reg = reg | (u8::from(rex_r) << 3);
            (MmioOp::Read { dst_reg, size: 4, sign_extend: true }, 8)
        }
        // MOV r/m8, imm8 (ModRM.reg == 0)
        0xC6 => {
            let reg = parse_modrm_mem(&mut pos)?;
            if reg != 0 {
                return Err(HalError::Unsupported);
            }
            let imm = *buf.get(pos).ok_or(HalError::InvalidArg)?;
            pos += 1;
            (MmioOp::Write { src: MmioWriteSrc::Imm(u64::from(imm)), size: 1 }, 0)
        }
        // MOV r/m16/32/64, imm16/32 (ModRM.reg == 0; sign-extended to 64 bits when REX.W)
        0xC7 => {
            let reg = parse_modrm_mem(&mut pos)?;
            if reg != 0 {
                return Err(HalError::Unsupported);
            }
            let imm = match op_size {
                2 => {
                    let slice = buf.get(pos..pos + 2).ok_or(HalError::InvalidArg)?;
                    pos += 2;
                    u64::from(u16::from_le_bytes([slice[0], slice[1]]))
                }
                4 => {
                    let slice = buf.get(pos..pos + 4).ok_or(HalError::InvalidArg)?;
                    pos += 4;
                    u64::from(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
                }
                8 => {
                    let slice = buf.get(pos..pos + 4).ok_or(HalError::InvalidArg)?;
                    pos += 4;
                    let raw = i32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]);
                    raw as i64 as u64
                }
                _ => return Err(HalError::Unsupported),
            };
            (MmioOp::Write { src: MmioWriteSrc::Imm(imm), size: op_size }, 0)
        }
        // MOV AL / rAX, moffs8/16/32/64 and MOV moffs8/16/32/64, AL / rAX
        0xA0..=0xA3 => {
            let addr_bytes = match (is_64bit, addr_size_67) {
                (true, false) => 8,
                (true, true) | (false, false) => 4,
                (false, true) => 2,
            };
            pos += addr_bytes;
            if pos > buf.len() {
                return Err(HalError::InvalidArg);
            }
            match opcode {
                0xA0 => (MmioOp::Read { dst_reg: 0, size: 1, sign_extend: false }, 1),
                0xA1 => (MmioOp::Read { dst_reg: 0, size: op_size, sign_extend: false }, op_size),
                0xA2 => (MmioOp::Write { src: MmioWriteSrc::Reg(0), size: 1 }, 0),
                0xA3 => (MmioOp::Write { src: MmioWriteSrc::Reg(0), size: op_size }, 0),
                _ => unreachable!(),
            }
        }
        // Two-byte opcodes: MOVZX (0F B6/B7), MOVSX (0F BE/BF)
        0x0F => {
            let op2 = *buf.get(pos).ok_or(HalError::InvalidArg)?;
            pos += 1;
            let (mem_size, sign_extend) = match op2 {
                0xB6 => (1u8, false), // MOVZX r16/32/64, r/m8
                0xB7 => (2u8, false), // MOVZX r16/32/64, r/m16
                0xBE => (1u8, true),  // MOVSX r16/32/64, r/m8
                0xBF => (2u8, true),  // MOVSX r16/32/64, r/m16
                _ => return Err(HalError::Unsupported),
            };
            let reg = parse_modrm_mem(&mut pos)?;
            let dst_reg = reg | (u8::from(rex_r) << 3);
            (MmioOp::Read { dst_reg, size: mem_size, sign_extend }, op_size)
        }
        _ => return Err(HalError::Unsupported),
    };

    if pos > X86_MAX_INSN_LEN {
        return Err(HalError::InvalidArg);
    }
    Ok((DecodedMmio { op, insn_len: pos as u8 }, dst_width))
}

/// Applies the result of an `MmioOp::Read` to `regs`, preserving upper register bytes on
/// 8/16-bit destination writes and zero-extending 32-bit destination writes into 64-bit GPRs.
pub fn apply_mmio_read(regs: &mut VcpuRegs, op: MmioOp, dst_width: u8, value: u64) {
    let MmioOp::Read { dst_reg, size, sign_extend } = op else { return };
    let extended = if sign_extend {
        match size {
            1 => (value as u8 as i8 as i64) as u64,
            2 => (value as u16 as i16 as i64) as u64,
            4 => (value as u32 as i32 as i64) as u64,
            _ => value,
        }
    } else {
        match size {
            1 => value & 0xFF,
            2 => value & 0xFFFF,
            4 => value & 0xFFFF_FFFF,
            _ => value,
        }
    };
    let width = if dst_width == 0 { size } else { dst_width };
    let out = match width {
        1 => (regs.get_gpr(dst_reg) & !0xFF) | (extended & 0xFF),
        2 => (regs.get_gpr(dst_reg) & !0xFFFF) | (extended & 0xFFFF),
        4 => extended & 0xFFFF_FFFF,
        _ => extended,
    };
    regs.set_gpr(dst_reg, out);
}

/// Extracts the masked write payload from `regs` or immediate operand for an `MmioOp::Write`.
pub fn eval_mmio_write(regs: &VcpuRegs, op: MmioOp) -> u64 {
    let MmioOp::Write { src, size } = op else { return 0 };
    let raw = match src {
        MmioWriteSrc::Reg(r) => regs.get_gpr(r),
        MmioWriteSrc::Imm(v) => v,
    };
    match size {
        1 => raw & 0xFF,
        2 => raw & 0xFFFF,
        4 => raw & 0xFFFF_FFFF,
        _ => raw,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hv_decode_mov_variants_and_bounds() {
        // 1-byte store: `mov byte ptr [rax], cl` -> 88 08
        assert_eq!(
            decode_mmio(&[0x88, 0x08], true),
            Ok(DecodedMmio { op: MmioOp::Write { src: MmioWriteSrc::Reg(1), size: 1 }, insn_len: 2 })
        );
        // 1-byte store with REX for sil (reg 6): `mov byte ptr [r8], sil` -> 41 88 30 (REX.B)
        assert_eq!(
            decode_mmio(&[0x41, 0x88, 0x30], true),
            Ok(DecodedMmio { op: MmioOp::Write { src: MmioWriteSrc::Reg(6), size: 1 }, insn_len: 3 })
        );
        // 1-byte load with REX.R for r11b: `mov r11b, byte ptr [rdx + 0x10]` -> 44 8A 5A 10
        assert_eq!(
            decode_mmio(&[0x44, 0x8A, 0x5A, 0x10], true),
            Ok(DecodedMmio { op: MmioOp::Read { dst_reg: 11, size: 1, sign_extend: false }, insn_len: 4 })
        );
        // 2-byte store (0x66): `mov word ptr [rdi + 0x12345678], bx` -> 66 89 9F 78 56 34 12
        assert_eq!(
            decode_mmio(&[0x66, 0x89, 0x9F, 0x78, 0x56, 0x34, 0x12], true),
            Ok(DecodedMmio { op: MmioOp::Write { src: MmioWriteSrc::Reg(3), size: 2 }, insn_len: 7 })
        );
        // 4-byte store with SIB + disp8: `mov dword ptr [r8 + r9*4 + 8], eax` -> 43 89 44 88 08
        assert_eq!(
            decode_mmio(&[0x43, 0x89, 0x44, 0x88, 0x08], true),
            Ok(DecodedMmio { op: MmioOp::Write { src: MmioWriteSrc::Reg(0), size: 4 }, insn_len: 5 })
        );
        // 8-byte load RIP-relative with REX.W + REX.R: `mov r12, qword ptr [rip + 0x100]` -> 4C 8B 25 00 01 00 00
        assert_eq!(
            decode_mmio(&[0x4C, 0x8B, 0x25, 0x00, 0x01, 0x00, 0x00], true),
            Ok(DecodedMmio { op: MmioOp::Read { dst_reg: 12, size: 8, sign_extend: false }, insn_len: 7 })
        );
        // 4-byte load SIB disp32 (mod=0, base=5): `mov ebx, dword ptr [0xD0000004]` -> 8B 1C 25 04 00 00 D0
        assert_eq!(
            decode_mmio(&[0x8B, 0x1C, 0x25, 0x04, 0x00, 0x00, 0xD0], true),
            Ok(DecodedMmio { op: MmioOp::Read { dst_reg: 3, size: 4, sign_extend: false }, insn_len: 7 })
        );
        // Immediate writes: C6 (imm8), C7 (imm16, imm32, REX.W sign-extended imm32)
        assert_eq!(
            decode_mmio(&[0xC6, 0x00, 0xAB], true),
            Ok(DecodedMmio { op: MmioOp::Write { src: MmioWriteSrc::Imm(0xAB), size: 1 }, insn_len: 3 })
        );
        assert_eq!(
            decode_mmio(&[0x66, 0xC7, 0x06, 0x34, 0x12], true),
            Ok(DecodedMmio { op: MmioOp::Write { src: MmioWriteSrc::Imm(0x1234), size: 2 }, insn_len: 5 })
        );
        assert_eq!(
            decode_mmio(&[0xC7, 0x40, 0x04, 0x78, 0x56, 0x34, 0x12], true),
            Ok(DecodedMmio { op: MmioOp::Write { src: MmioWriteSrc::Imm(0x1234_5678), size: 4 }, insn_len: 7 })
        );
        assert_eq!(
            decode_mmio(&[0x48, 0xC7, 0x00, 0xFF, 0xFF, 0xFF, 0xFF], true),
            Ok(DecodedMmio { op: MmioOp::Write { src: MmioWriteSrc::Imm(u64::MAX), size: 8 }, insn_len: 7 })
        );

        // MOVZX r32/r64, r/m8 and r/m16
        let (d, w) = decode_mmio_with_dst_width(&[0x0F, 0xB6, 0x00], true).unwrap();
        assert_eq!((d, w), (DecodedMmio { op: MmioOp::Read { dst_reg: 0, size: 1, sign_extend: false }, insn_len: 3 }, 4));
        let (d, w) = decode_mmio_with_dst_width(&[0x4C, 0x0F, 0xB7, 0x56, 0x08], true).unwrap();
        assert_eq!((d, w), (DecodedMmio { op: MmioOp::Read { dst_reg: 10, size: 2, sign_extend: false }, insn_len: 5 }, 8));

        // MOVSX r32/r64, r/m8 and r/m16, plus register sign-extension semantics.
        let (d, w) = decode_mmio_with_dst_width(&[0x0F, 0xBE, 0x08], true).unwrap();
        assert_eq!((d, w), (DecodedMmio { op: MmioOp::Read { dst_reg: 1, size: 1, sign_extend: true }, insn_len: 3 }, 4));
        let mut regs = VcpuRegs { rcx: 0xAAAA_BBBB_CCCC_DDDD, ..VcpuRegs::default() };
        apply_mmio_read(&mut regs, d.op, w, 0x80);
        assert_eq!(regs.rcx, 0x0000_0000_FFFF_FF80, "32-bit MOVSX sign-extends to 32 and zeroes upper 32");

        let (d, w) = decode_mmio_with_dst_width(&[0x48, 0x0F, 0xBF, 0x10], true).unwrap();
        assert_eq!((d, w), (DecodedMmio { op: MmioOp::Read { dst_reg: 2, size: 2, sign_extend: true }, insn_len: 4 }, 8));
        apply_mmio_read(&mut regs, d.op, w, 0x8001);
        assert_eq!(regs.rdx, 0xFFFF_FFFF_FFFF_8001, "64-bit MOVSX sign-extends to 64");

        // MOV moffs (64-bit and 32-bit addressing).
        assert_eq!(
            decode_mmio(&[0xA0, 1, 2, 3, 4, 5, 6, 7, 8], true),
            Ok(DecodedMmio { op: MmioOp::Read { dst_reg: 0, size: 1, sign_extend: false }, insn_len: 9 })
        );
        assert_eq!(
            decode_mmio(&[0x48, 0xA3, 1, 2, 3, 4, 5, 6, 7, 8], true),
            Ok(DecodedMmio { op: MmioOp::Write { src: MmioWriteSrc::Reg(0), size: 8 }, insn_len: 10 })
        );
        assert_eq!(
            decode_mmio(&[0x67, 0xA1, 0x00, 0x00, 0x00, 0xD0], true),
            Ok(DecodedMmio { op: MmioOp::Read { dst_reg: 0, size: 4, sign_extend: false }, insn_len: 6 })
        );
        assert_eq!(
            decode_mmio(&[0xA2, 0x00, 0x00, 0x00, 0xD0], false),
            Ok(DecodedMmio { op: MmioOp::Write { src: MmioWriteSrc::Reg(0), size: 1 }, insn_len: 5 })
        );

        // Truncated / malformed / unsupported instructions never panic and return Err.
        assert_eq!(decode_mmio(&[], true), Err(HalError::InvalidArg));
        assert_eq!(decode_mmio(&[0x48], true), Err(HalError::InvalidArg));
        assert_eq!(decode_mmio(&[0x89], true), Err(HalError::InvalidArg));
        assert_eq!(decode_mmio(&[0x89, 0x44], true), Err(HalError::InvalidArg)); // missing SIB
        assert_eq!(decode_mmio(&[0x89, 0x44, 0x24], true), Err(HalError::InvalidArg)); // missing disp8
        assert_eq!(decode_mmio(&[0x8B, 0x05, 0x01, 0x02], true), Err(HalError::InvalidArg)); // short disp32
        assert_eq!(decode_mmio(&[0xC7, 0x00, 0x01, 0x02], true), Err(HalError::InvalidArg)); // short imm32
        assert_eq!(decode_mmio(&[0xA1, 1, 2, 3, 4], true), Err(HalError::InvalidArg)); // short 64-bit moffs
        assert_eq!(decode_mmio(&[0x89, 0xC0], true), Err(HalError::Unsupported)); // reg-reg
        assert_eq!(decode_mmio(&[0xC7, 0x08, 0, 0, 0, 0], true), Err(HalError::Unsupported)); // C7 /1
        assert_eq!(decode_mmio(&[0x90], true), Err(HalError::Unsupported)); // NOP
        assert_eq!(decode_mmio(&[0x0F, 0x0B], true), Err(HalError::Unsupported)); // UD2
        assert_eq!(decode_mmio(&[0xF0, 0x89, 0x00], true), Err(HalError::Unsupported)); // LOCK MOV
    }
}
