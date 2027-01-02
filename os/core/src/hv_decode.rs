//! Deterministic O(1) x86_64 guest MMIO instruction decoder (`MOV`, `MOVZX`, `MOVSX`, `MOVSXD`,
//! `MOV moffs`), and one-iteration-per-exit execution of the string instructions (`MOVS`, `STOS`,
//! `INS`, `OUTS`) that touch MMIO or a port.
//!
//! Pure `#![forbid(unsafe_code)]`, `#![no_std]`, allocation-free, host-testable.
#![forbid(unsafe_code)]

use crate::hal::HalError;
use crate::hv::{VcpuExitReason, VcpuRegs, VcpuSegment, VcpuSregs};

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

// ---------------------------------------------------------------------------------------------
// String instructions
// ---------------------------------------------------------------------------------------------

const RFLAGS_DF: u64 = 1 << 10;
const RFLAGS_VM: u64 = 1 << 17;
const CR0_PE: u64 = 1 << 0;
const EFER_LMA: u64 = 1 << 10;
const CS_ATTRIB_L: u16 = 1 << 9;
const CS_ATTRIB_D: u16 = 1 << 10;
/// Writable in a data segment, readable in a code segment.
const SEG_ATTRIB_RW: u16 = 1 << 1;
const SEG_ATTRIB_EXPAND_DOWN: u16 = 1 << 2;
const SEG_ATTRIB_CODE: u16 = 1 << 3;
const SEG_ATTRIB_S: u16 = 1 << 4;
const SEG_ATTRIB_P: u16 = 1 << 7;
const SEG_ATTRIB_B: u16 = 1 << 10;
const GUEST_PAGE: u64 = 4096;

/// Default operand and address size of the running code segment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodeSize {
    /// Real mode, virtual-8086 mode and 16-bit protected mode.
    Bits16,
    Bits32,
    Bits64,
}

impl CodeSize {
    pub const fn of(sregs: &VcpuSregs) -> Self {
        if sregs.efer & EFER_LMA != 0 && sregs.cs.attrib & CS_ATTRIB_L != 0 {
            Self::Bits64
        } else if sregs.cs.attrib & CS_ATTRIB_D != 0 {
            Self::Bits32
        } else {
            Self::Bits16
        }
    }

    /// Linear address of `offset` in a segment. 64-bit code only has FS and GS bases.
    pub const fn linear(self, base: u64, offset: u64) -> u64 {
        self.wrap(base.wrapping_add(offset))
    }

    /// Linear addresses and RIP are 32 bits wide outside 64-bit mode.
    const fn wrap(self, value: u64) -> u64 {
        match self {
            Self::Bits64 => value,
            _ => value & 0xFFFF_FFFF,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StringKind {
    Movs,
    Stos,
    Ins,
    Outs,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SegReg {
    Es,
    Cs,
    Ss,
    Ds,
    Fs,
    Gs,
}

impl SegReg {
    const fn of(self, sregs: &VcpuSregs) -> &VcpuSegment {
        match self {
            Self::Es => &sregs.es,
            Self::Cs => &sregs.cs,
            Self::Ss => &sregs.ss,
            Self::Ds => &sregs.ds,
            Self::Fs => &sregs.fs,
            Self::Gs => &sregs.gs,
        }
    }
}

/// Only [`decode_string`] makes one, so the widths are always valid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StringInsn {
    kind: StringKind,
    /// Element size: 1, 2, 4 or 8 bytes.
    width: u8,
    /// Bytes of RSI, RDI and RCX in use: 2, 4 or 8.
    addr_width: u8,
    rep: bool,
    /// Segment of the `MOVS`/`OUTS` source. The destination is always ES.
    src_seg: SegReg,
    insn_len: u8,
    code: CodeSize,
}

/// Decodes `MOVS` (`A4`/`A5`), `STOS` (`AA`/`AB`), `INS` (`6C`/`6D`) and `OUTS` (`6E`/`6F`) with
/// any prefixes. Every other instruction is `Unsupported`: use [`decode_mmio_with_dst_width`].
pub fn decode_string(bytes: &[u8], code: CodeSize) -> Result<StringInsn, HalError> {
    let is_64 = code == CodeSize::Bits64;
    let mut op_size_66 = false;
    let mut addr_size_67 = false;
    let mut rep = false;
    let mut rex_w = false;
    let mut src_seg = SegReg::Ds;

    for (pos, &byte) in bytes.iter().take(X86_MAX_INSN_LEN).enumerate() {
        let seg = match byte {
            0x26 => Some(SegReg::Es),
            0x2E => Some(SegReg::Cs),
            0x36 => Some(SegReg::Ss),
            0x3E => Some(SegReg::Ds),
            0x64 => Some(SegReg::Fs),
            0x65 => Some(SegReg::Gs),
            _ => None,
        };
        if let Some(seg) = seg {
            // 64-bit mode ignores the ES, CS, SS and DS overrides.
            if !is_64 || matches!(seg, SegReg::Fs | SegReg::Gs) {
                src_seg = seg;
            }
            rex_w = false;
            continue;
        }
        let kind = match byte {
            0x66 => {
                op_size_66 = true;
                rex_w = false;
                continue;
            }
            0x67 => {
                addr_size_67 = true;
                rex_w = false;
                continue;
            }
            // REPNE (F2) is defined for CMPS and SCAS only, so it ends up as `Unsupported`.
            0xF3 => {
                rep = true;
                rex_w = false;
                continue;
            }
            // Only a REX directly before the opcode counts. R, X and B select nothing here.
            0x40..=0x4F if is_64 => {
                rex_w = byte & 0x08 != 0;
                continue;
            }
            0xA4 | 0xA5 => StringKind::Movs,
            0xAA | 0xAB => StringKind::Stos,
            0x6C | 0x6D => StringKind::Ins,
            0x6E | 0x6F => StringKind::Outs,
            _ => return Err(HalError::Unsupported),
        };
        let is_port = matches!(kind, StringKind::Ins | StringKind::Outs);
        let width = if byte & 1 == 0 {
            1
        } else if rex_w && !is_port {
            8
        } else if rex_w || op_size_66 == (code == CodeSize::Bits16) {
            4
        } else {
            2
        };
        let addr_width = match (code, addr_size_67) {
            (CodeSize::Bits64, false) => 8,
            (CodeSize::Bits64, true) | (CodeSize::Bits32, false) | (CodeSize::Bits16, true) => 4,
            (CodeSize::Bits32, true) | (CodeSize::Bits16, false) => 2,
        };
        return Ok(StringInsn { kind, width, addr_width, rep, src_seg, insn_len: pos as u8 + 1, code });
    }
    Err(HalError::InvalidArg)
}

/// What backs a guest-physical page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StringPage<R> {
    /// No memory slot: the access belongs to the VMM.
    Mmio,
    /// A read-only slot, for a write. The write is dropped.
    Rom,
    Ram(R),
}

/// Guest-physical memory as a string instruction sees it.
pub trait StringMem {
    /// Host access to one page.
    type Ram: Copy;
    /// Looks up the page that holds `gpa`, and for `write` makes it ready. All that can fail
    /// fails here, before any byte of the element is written.
    fn page(&mut self, gpa: u64, write: bool) -> Result<StringPage<Self::Ram>, HalError>;
    /// The range never crosses the page.
    fn read_ram(&mut self, page: Self::Ram, offset: usize, dst: &mut [u8]);
    /// The range never crosses the page.
    fn write_ram(&mut self, page: Self::Ram, offset: usize, src: &[u8]);
}

/// What the vCPU does after a part of a string instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StringNext {
    /// Enter the guest again. RIP is still on the instruction if iterations are left.
    Resume,
    /// Exit to the VMM with an `IoOut` or `MmioWrite` of `StringInsn::width` bytes. The registers
    /// are already past the iteration.
    Write { reason: VcpuExitReason, gpa_or_port: u64, data: u64 },
    /// Exit to the VMM with an `IoIn` or `MmioRead` of `StringInsn::width` bytes, and pass the
    /// value to [`StringRead::complete`]. The registers have not changed.
    Read { reason: VcpuExitReason, gpa_or_port: u64, read: StringRead },
}

/// An iteration that waits for its source element from the VMM.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StringRead {
    insn: StringInsn,
    /// The checked destination in memory. `OUTS` has none.
    dst: Option<Span>,
}

impl StringRead {
    /// Continues with the element. This can need a second exit, for the destination.
    pub fn complete(self, regs: &mut VcpuRegs, mem: &mut impl StringMem, data: u64) -> Result<StringNext, HalError> {
        self.insn.finish(regs, self.dst, mem, data)
    }
}

/// Guest-physical address of an element, which can go on in a second page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Span {
    gpa: u64,
    /// Bytes before the page boundary.
    first: usize,
    next: Option<u64>,
}

/// Where the source element comes from.
enum Source {
    Value(u64),
    Device(VcpuExitReason, u64),
}

enum Target<R> {
    Mmio(u64),
    Pages(StringPage<R>, Option<StringPage<R>>),
}

impl Span {
    const fn offset(&self) -> usize {
        (self.gpa % GUEST_PAGE) as usize
    }

    fn target<M: StringMem>(&self, mem: &mut M, write: bool) -> Result<Target<M::Ram>, HalError> {
        let page = mem.page(self.gpa, write)?;
        let Some(next) = self.next else {
            return Ok(match page {
                StringPage::Mmio => Target::Mmio(self.gpa),
                page => Target::Pages(page, None),
            });
        };
        let next = mem.page(next, write)?;
        // One exit carries one access to one device, and the next page can be another device.
        if matches!(page, StringPage::Mmio) || matches!(next, StringPage::Mmio) {
            return Err(HalError::Unsupported);
        }
        Ok(Target::Pages(page, Some(next)))
    }
}

impl StringInsn {
    /// Element size: 1, 2, 4 or 8 bytes.
    pub const fn width(&self) -> u8 {
        self.width
    }

    pub const fn kind(&self) -> StringKind {
        self.kind
    }

    /// Starts the iteration that `regs` is at. Port and MMIO accesses come back as an exit, and
    /// accesses to RAM happen here. An error leaves registers and guest memory unchanged.
    ///
    /// `walk` translates a linear address for a load or, with `true`, for a store, and checks that
    /// the guest page tables allow it.
    pub fn begin(
        &self,
        regs: &mut VcpuRegs,
        sregs: &VcpuSregs,
        walk: &mut impl FnMut(u64, bool) -> Result<u64, HalError>,
        mem: &mut impl StringMem,
    ) -> Result<StringNext, HalError> {
        if self.rep && regs.rcx & self.addr_mask() == 0 {
            self.leave(regs);
            return Ok(StringNext::Resume);
        }
        let dst = match self.kind {
            StringKind::Outs => None,
            _ => Some(self.span(SegReg::Es, regs.rdi, regs, sregs, walk, true)?),
        };
        let source = match self.kind {
            StringKind::Stos => Source::Value(regs.rax),
            StringKind::Ins => Source::Device(VcpuExitReason::IoIn, regs.rdx & 0xFFFF),
            StringKind::Movs | StringKind::Outs => self.load(self.span(self.src_seg, regs.rsi, regs, sregs, walk, false)?, mem)?,
        };
        match source {
            Source::Value(data) => self.finish(regs, dst, mem, data),
            Source::Device(reason, gpa_or_port) => {
                // An unusable destination must show before the device gives up its data.
                if let Some(dst) = dst {
                    dst.target(mem, true)?;
                }
                Ok(StringNext::Read { reason, gpa_or_port, read: StringRead { insn: *self, dst } })
            }
        }
    }

    fn load(&self, span: Span, mem: &mut impl StringMem) -> Result<Source, HalError> {
        let (page, next) = match span.target(mem, false)? {
            Target::Mmio(gpa) => return Ok(Source::Device(VcpuExitReason::MmioRead, gpa)),
            Target::Pages(page, next) => (page, next),
        };
        let mut buf = [0u8; 8];
        let (head, tail) = buf[..usize::from(self.width)].split_at_mut(span.first);
        for (page, offset, part) in [(Some(page), span.offset(), head), (next, 0, tail)] {
            match page {
                Some(StringPage::Ram(ram)) => mem.read_ram(ram, offset, part),
                Some(_) => return Err(HalError::Unsupported),
                None => {}
            }
        }
        Ok(Source::Value(u64::from_le_bytes(buf)))
    }

    /// Delivers the source element and ends the iteration.
    fn finish(&self, regs: &mut VcpuRegs, dst: Option<Span>, mem: &mut impl StringMem, data: u64) -> Result<StringNext, HalError> {
        let data = data & width_mask(self.width);
        let Some(span) = dst else {
            let gpa_or_port = regs.rdx & 0xFFFF;
            self.step(regs);
            return Ok(StringNext::Write { reason: VcpuExitReason::IoOut, gpa_or_port, data });
        };
        // Both pages are ready before the first byte goes out.
        let (page, next) = match span.target(mem, true)? {
            Target::Mmio(gpa) => {
                self.step(regs);
                return Ok(StringNext::Write { reason: VcpuExitReason::MmioWrite, gpa_or_port: gpa, data });
            }
            Target::Pages(page, next) => (page, next),
        };
        let bytes = data.to_le_bytes();
        let (head, tail) = bytes[..usize::from(self.width)].split_at(span.first);
        for (page, offset, part) in [(Some(page), span.offset(), head), (next, 0, tail)] {
            if let Some(StringPage::Ram(ram)) = page {
                mem.write_ram(ram, offset, part);
            }
        }
        self.step(regs);
        Ok(StringNext::Resume)
    }

    /// Checks the element at `index` in `seg` and translates it.
    fn span(
        &self,
        seg: SegReg,
        index: u64,
        regs: &VcpuRegs,
        sregs: &VcpuSregs,
        walk: &mut impl FnMut(u64, bool) -> Result<u64, HalError>,
        write: bool,
    ) -> Result<Span, HalError> {
        let offset = index & self.addr_mask();
        let segment = seg.of(sregs);
        let base = match (self.code, seg) {
            (CodeSize::Bits64, SegReg::Es | SegReg::Cs | SegReg::Ss | SegReg::Ds) => 0,
            _ => segment.base,
        };
        let protected = sregs.cr0 & CR0_PE != 0 && regs.rflags & RFLAGS_VM == 0;
        if self.code != CodeSize::Bits64 && !segment_allows(segment, protected, offset, self.width, write) {
            return Err(HalError::InvalidArg);
        }
        let linear = self.code.linear(base, offset);
        let width = usize::from(self.width);
        let first = width.min((GUEST_PAGE - linear % GUEST_PAGE) as usize);
        let next = if first == width {
            None
        } else if self.code == CodeSize::Bits64 {
            // The top of the address space does not go on at 0.
            Some(linear.checked_add(first as u64).ok_or(HalError::InvalidArg)?)
        } else {
            Some(self.code.wrap(linear.wrapping_add(first as u64)))
        };
        let gpa = walk(linear, write)?;
        let next = match next {
            Some(next) => Some(walk(next, write)?),
            None => None,
        };
        Ok(Span { gpa, first, next })
    }

    const fn addr_mask(&self) -> u64 {
        width_mask(self.addr_width)
    }

    /// Ends one iteration: moves the index registers, counts, and leaves after the last one.
    fn step(&self, regs: &mut VcpuRegs) {
        let delta = if regs.rflags & RFLAGS_DF != 0 {
            u64::from(self.width).wrapping_neg()
        } else {
            u64::from(self.width)
        };
        if matches!(self.kind, StringKind::Movs | StringKind::Outs) {
            regs.rsi = self.advance(regs.rsi, delta);
        }
        if self.kind != StringKind::Outs {
            regs.rdi = self.advance(regs.rdi, delta);
        }
        if self.rep {
            regs.rcx = self.advance(regs.rcx, u64::MAX);
            if regs.rcx & self.addr_mask() != 0 {
                return;
            }
        }
        self.leave(regs);
    }

    /// Adds at the address size: 16-bit results keep the upper bits, 32-bit results clear them.
    const fn advance(&self, reg: u64, delta: u64) -> u64 {
        let sum = reg.wrapping_add(delta) & self.addr_mask();
        if self.addr_width == 2 { reg & !0xFFFF | sum } else { sum }
    }

    fn leave(&self, regs: &mut VcpuRegs) {
        regs.rip = self.code.wrap(regs.rip.wrapping_add(u64::from(self.insn_len)));
    }
}

/// Limit and access rights of a segment outside 64-bit mode. Real and virtual-8086 mode only have
/// the limit.
const fn segment_allows(seg: &VcpuSegment, protected: bool, offset: u64, width: u8, write: bool) -> bool {
    let last = offset + width as u64 - 1;
    let limit = seg.limit as u64;
    let code = seg.attrib & SEG_ATTRIB_CODE != 0;
    if protected {
        let rw = seg.attrib & SEG_ATTRIB_RW != 0;
        let allowed = if code { !write && rw } else { !write || rw };
        if seg.attrib & (SEG_ATTRIB_P | SEG_ATTRIB_S) != SEG_ATTRIB_P | SEG_ATTRIB_S || !allowed {
            return false;
        }
        if !code && seg.attrib & SEG_ATTRIB_EXPAND_DOWN != 0 {
            let top = if seg.attrib & SEG_ATTRIB_B != 0 { 0xFFFF_FFFF } else { 0xFFFF };
            return offset > limit && last <= top;
        }
    }
    last <= limit
}

const fn width_mask(bytes: u8) -> u64 {
    match bytes {
        1 => 0xFF,
        2 => 0xFFFF,
        4 => 0xFFFF_FFFF,
        _ => u64::MAX,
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

    const RAM: u64 = 0x1_4000;
    const MMIO: u64 = 0xD000_0000;
    const ROM: u64 = 0xE000;

    /// `RAM` bytes from 0 with a read-only page at `ROM`, and MMIO above. Linear page `remap.0`
    /// maps to physical page `remap.1`.
    struct Mem {
        ram: std::vec::Vec<u8>,
        remap: Option<(u64, u64)>,
        /// Linear page the guest page tables do not let it write.
        write_protected: Option<u64>,
        /// Physical page that cannot be made ready.
        broken: Option<u64>,
    }

    impl Mem {
        fn new() -> Self {
            Self { ram: (0..RAM).map(Self::fill).collect(), remap: None, write_protected: None, broken: None }
        }

        fn fill(gpa: u64) -> u8 {
            (gpa ^ (gpa >> 8)) as u8
        }

        /// Puts the first contents of `range` back.
        fn refill(&mut self, range: core::ops::Range<u64>) {
            for gpa in range {
                self.ram[gpa as usize] = Self::fill(gpa);
            }
        }

        fn begin(&mut self, insn: StringInsn, regs: &mut VcpuRegs, s: &VcpuSregs) -> Result<StringNext, HalError> {
            let (remap, write_protected) = (self.remap, self.write_protected);
            let mut walk = |linear: u64, write| {
                let page = linear & !0xFFF;
                match remap {
                    _ if write && write_protected == Some(page) => Err(HalError::NotMapped),
                    Some((from, to)) if page == from => Ok(to | linear & 0xFFF),
                    _ => Ok(linear),
                }
            };
            insn.begin(regs, s, &mut walk, self)
        }

        fn get(&self, gpa: u64, len: usize) -> u64 {
            let mut buf = [0u8; 8];
            buf[..len].copy_from_slice(&self.ram[gpa as usize..][..len]);
            u64::from_le_bytes(buf)
        }
    }

    impl StringMem for Mem {
        type Ram = u64;
        fn page(&mut self, gpa: u64, write: bool) -> Result<StringPage<u64>, HalError> {
            let page = gpa & !0xFFF;
            if self.broken == Some(page) {
                return Err(HalError::OutOfMemory);
            }
            Ok(match page {
                _ if page >= RAM => StringPage::Mmio,
                ROM if write => StringPage::Rom,
                _ => StringPage::Ram(page),
            })
        }
        fn read_ram(&mut self, page: u64, offset: usize, dst: &mut [u8]) {
            assert!(offset + dst.len() <= 4096);
            dst.copy_from_slice(&self.ram[page as usize + offset..][..dst.len()]);
        }
        fn write_ram(&mut self, page: u64, offset: usize, src: &[u8]) {
            assert!(offset + src.len() <= 4096);
            self.ram[page as usize + offset..][..src.len()].copy_from_slice(src);
        }
    }

    fn sregs(code: CodeSize) -> VcpuSregs {
        let mut s = VcpuSregs::default();
        let limit = if code == CodeSize::Bits16 { 0xFFFF } else { 0xFFFF_FFFF };
        for seg in [&mut s.cs, &mut s.ds, &mut s.es, &mut s.fs, &mut s.gs, &mut s.ss] {
            seg.limit = limit;
        }
        match code {
            CodeSize::Bits16 => {}
            CodeSize::Bits32 => s.cs.attrib = CS_ATTRIB_D,
            CodeSize::Bits64 => (s.efer, s.cs.attrib) = (EFER_LMA, CS_ATTRIB_L),
        }
        assert_eq!(CodeSize::of(&s), code);
        s
    }

    fn exit(reason: VcpuExitReason, gpa_or_port: u64, data: u64) -> StringNext {
        StringNext::Write { reason, gpa_or_port, data }
    }

    fn waits(next: Result<StringNext, HalError>, want: VcpuExitReason, from: u64) -> StringRead {
        match next {
            Ok(StringNext::Read { reason, gpa_or_port, read }) if (reason, gpa_or_port) == (want, from) => read,
            other => panic!("expected {want:?} at {from:#x}, got {other:x?}"),
        }
    }

    #[test]
    fn hv_decode_string_forms() {
        use CodeSize::*;
        use StringKind::*;
        // (bytes, code, kind, width, addr_width, rep, src_seg)
        let cases: &[(&[u8], CodeSize, StringKind, u8, u8, bool, SegReg)] = &[
            (&[0xA4], Bits16, Movs, 1, 2, false, SegReg::Ds),
            (&[0xA5], Bits16, Movs, 2, 2, false, SegReg::Ds),
            (&[0xF3, 0x66, 0xA5], Bits16, Movs, 4, 2, true, SegReg::Ds),
            (&[0x67, 0xF3, 0xAB], Bits16, Stos, 2, 4, true, SegReg::Ds),
            (&[0xA5], Bits32, Movs, 4, 4, false, SegReg::Ds),
            (&[0x66, 0xF3, 0xAB], Bits32, Stos, 2, 4, true, SegReg::Ds),
            (&[0xF3, 0x67, 0xAA], Bits32, Stos, 1, 2, true, SegReg::Ds),
            (&[0xF3, 0xA4], Bits64, Movs, 1, 8, true, SegReg::Ds),
            (&[0xF3, 0x48, 0xA5], Bits64, Movs, 8, 8, true, SegReg::Ds),
            (&[0x66, 0xF3, 0x48, 0xAB], Bits64, Stos, 8, 8, true, SegReg::Ds), // REX.W beats 66
            (&[0x67, 0xF3, 0xAB], Bits64, Stos, 4, 4, true, SegReg::Ds),
            (&[0x47, 0xA5], Bits64, Movs, 4, 8, false, SegReg::Ds), // REX.RXB select nothing
            (&[0x48, 0x66, 0xA5], Bits64, Movs, 2, 8, false, SegReg::Ds), // REX not last: ignored
            (&[0xF3, 0x6C], Bits64, Ins, 1, 8, true, SegReg::Ds),
            (&[0x6D], Bits16, Ins, 2, 2, false, SegReg::Ds),
            (&[0x66, 0x48, 0x6F], Bits64, Outs, 4, 8, false, SegReg::Ds), // no 64-bit ports
            (&[0x66, 0x6F], Bits32, Outs, 2, 4, false, SegReg::Ds),
            (&[0x26, 0xA4], Bits32, Movs, 1, 4, false, SegReg::Es),
            (&[0x2E, 0xA4], Bits16, Movs, 1, 2, false, SegReg::Cs),
            (&[0x36, 0xA4], Bits32, Movs, 1, 4, false, SegReg::Ss),
            (&[0x26, 0x3E, 0xA4], Bits32, Movs, 1, 4, false, SegReg::Ds), // the last one wins
            (&[0x64, 0xA4], Bits64, Movs, 1, 8, false, SegReg::Fs),
            (&[0x65, 0x2E, 0xA4], Bits64, Movs, 1, 8, false, SegReg::Gs), // CS ignored in 64-bit
        ];
        for &(bytes, code, kind, width, addr_width, rep, src_seg) in cases {
            let want = StringInsn { kind, width, addr_width, rep, src_seg, insn_len: bytes.len() as u8, code };
            let mut padded = bytes.to_vec();
            padded.resize(X86_MAX_INSN_LEN, 0x90);
            assert_eq!(decode_string(&padded, code), Ok(want), "{bytes:02x?} {code:?}");
            for cut in 0..bytes.len() {
                assert_eq!(decode_string(&bytes[..cut], code), Err(HalError::InvalidArg));
            }
        }
        assert_eq!(decode_string(&[0xF0, 0xA4], Bits64), Err(HalError::Unsupported)); // LOCK
        assert_eq!(decode_string(&[0xF2, 0xA4], Bits64), Err(HalError::Unsupported)); // REPNE
        assert_eq!(decode_string(&[0x48, 0xA5], Bits32), Err(HalError::Unsupported)); // DEC EAX
        assert_eq!(decode_string(&[0x89, 0x08], Bits64), Err(HalError::Unsupported));
        let mut long = [0x66u8; 16];
        long[15] = 0xA4;
        assert_eq!(decode_string(&long, Bits64), Err(HalError::InvalidArg)); // over 15 bytes
        assert_eq!(decode_string(&long[1..], Bits64).unwrap().insn_len, 15);
    }

    /// `MOVS` RAM to MMIO, MMIO to RAM, `STOS` to both, `INS` to RAM and `OUTS` from both: every
    /// width, address size, direction and count, in each mode. RIP moves only with the last
    /// iteration.
    #[test]
    fn hv_string_iterations_in_every_mode() {
        let mut mem = Mem::new();
        for code in [CodeSize::Bits16, CodeSize::Bits32, CodeSize::Bits64] {
            for (prefix, wide) in [(&[][..], false), (&[0x66][..], false), (&[0x48][..], true)] {
                if wide && code != CodeSize::Bits64 {
                    continue;
                }
                for (op, addr67) in [0xA4u8, 0xA5, 0xAA, 0xAB, 0x6C, 0x6D, 0x6E, 0x6F].into_iter().flat_map(|op| [(op, false), (op, true)]) {
                    for (count, down) in [None, Some(0u64), Some(1), Some(3)].into_iter().flat_map(|c| [(c, false), (c, true)]) {
                        for from_mmio in [false, true] {
                            string_case(&mut mem, code, prefix, op, addr67, count, down, from_mmio);
                        }
                    }
                }
            }
        }
    }

    fn string_case(mem: &mut Mem, code: CodeSize, prefix: &[u8], op: u8, addr67: bool, count: Option<u64>, down: bool, from_mmio: bool) {
        let mut bytes = std::vec::Vec::new();
        if addr67 { bytes.push(0x67); }
        if count.is_some() { bytes.push(0xF3); }
        bytes.extend_from_slice(prefix);
        bytes.push(op);
        let insn = decode_string(&bytes, code).unwrap();
        let reads = matches!(insn.kind, StringKind::Movs | StringKind::Outs);
        let writes = insn.kind != StringKind::Outs;
        mem.refill(0x1_1FC0..0x1_2040);
        // Segment bases put 16-bit offsets on either side. 64-bit code has none.
        let mut s = sregs(code);
        let (ram_base, mmio_base) = if code == CodeSize::Bits64 { (0, 0) } else { (0x1_0000, MMIO) };
        (s.ds.base, s.es.base) = if from_mmio { (mmio_base, ram_base) } else { (ram_base, mmio_base) };
        let ram = 0x1_2000 - ram_base;
        let mmio = MMIO + 0x3000 - mmio_base;
        let (rsi, rdi) = if from_mmio { (mmio, ram) } else { (ram, mmio) };
        // Bits above the address size are not part of a register's value.
        let mask = width_mask(insn.addr_width);
        let junk = 0xAAAA_0000_0000_0000 & !mask;
        let start = VcpuRegs {
            rax: 0x8877_6655_4433_2211,
            rcx: count.unwrap_or(7) | junk,
            rsi: rsi | junk,
            rdi: rdi | junk,
            rdx: 0xABCD_0511,
            rip: 0x7000,
            rflags: if down { RFLAGS_DF } else { 0 },
            ..VcpuRegs::default()
        };
        let mut regs = start;
        let width = u64::from(insn.width);
        let total = count.unwrap_or(1);
        for i in 0..total {
            assert_eq!(regs.rip, 0x7000);
            let offset = if down { (i * width).wrapping_neg() } else { i * width };
            let (src, dst) = ((s.ds.base + rsi).wrapping_add(offset), (s.es.base + rdi).wrapping_add(offset));
            let mut data = start.rax & width_mask(insn.width);
            if reads && !from_mmio {
                data = mem.get(src, width as usize);
            }
            let mut next = mem.begin(insn, &mut regs, &s);
            let device = match insn.kind {
                StringKind::Ins => Some((VcpuExitReason::IoIn, 0x511)),
                StringKind::Movs | StringKind::Outs if from_mmio => Some((VcpuExitReason::MmioRead, src)),
                _ => None,
            };
            if let Some((reason, from)) = device {
                data = (0x1122_3344_5566_7788 + i) & width_mask(insn.width);
                let before = regs;
                let read = waits(next, reason, from);
                assert_eq!(regs, before);
                // Bits above the element are not its value.
                next = read.complete(&mut regs, mem, data | !width_mask(insn.width));
            }
            if !writes {
                assert_eq!(next, Ok(exit(VcpuExitReason::IoOut, 0x511, data)));
            } else if from_mmio {
                assert_eq!((next, mem.get(dst, width as usize)), (Ok(StringNext::Resume), data));
            } else {
                assert_eq!(next, Ok(exit(VcpuExitReason::MmioWrite, dst, data)));
            }
        }
        if total == 0 {
            assert_eq!(mem.begin(insn, &mut regs, &s), Ok(StringNext::Resume));
            assert_eq!(regs, VcpuRegs { rip: start.rip + bytes.len() as u64, ..start });
            return;
        }
        let keep = if insn.addr_width == 2 { junk } else { 0 };
        let moved = |reg: u64| {
            let by = total * width;
            keep | (if down { reg.wrapping_sub(by) } else { reg + by }) & mask
        };
        let want = VcpuRegs {
            rcx: if count.is_some() { keep } else { start.rcx },
            rsi: if reads { moved(rsi) } else { start.rsi },
            rdi: if writes { moved(rdi) } else { start.rdi },
            rip: start.rip + bytes.len() as u64,
            ..start
        };
        assert_eq!(regs, want, "{bytes:02x?} {code:?} count {count:?} down {down}");
    }

    #[test]
    fn hv_string_segments_wraps_and_page_crossings() {
        let mut mem = Mem::new();

        // A segment override moves only the source, and in 64-bit code only FS and GS do.
        let run = |bytes: &[u8], code, mem: &mut Mem| {
            let mut s = sregs(code);
            (s.ds.base, s.es.base, s.fs.base) = (0x1000, MMIO, 0x2000);
            (s.gs.base, s.ss.base, s.cs.base) = (0x3000, 0x4000, 0x5000);
            let rdi = if code == CodeSize::Bits64 { MMIO + 8 } else { 8 };
            let mut regs = VcpuRegs { rsi: 0x10, rdi, ..VcpuRegs::default() };
            mem.begin(decode_string(bytes, code).unwrap(), &mut regs, &s).unwrap()
        };
        for (prefix, base32, base64) in [(0x3E, 0x1000, 0), (0x64, 0x2000, 0x2000), (0x65, 0x3000, 0x3000), (0x36, 0x4000, 0), (0x2E, 0x5000, 0)] {
            for (code, base) in [(CodeSize::Bits16, base32), (CodeSize::Bits32, base32), (CodeSize::Bits64, base64)] {
                let want = exit(VcpuExitReason::MmioWrite, MMIO + 8, mem.get(base + 0x10, 1));
                assert_eq!(run(&[prefix, 0xA4], code, &mut mem), want, "{prefix:02x} {code:?}");
            }
        }

        // SI and DI wrap in 64 KiB both ways, ESI and EDI in 4 GiB, and CX counts 16 bits.
        let mut s = sregs(CodeSize::Bits16);
        s.es.base = MMIO;
        let stosw = decode_string(&[0xF3, 0xAB], CodeSize::Bits16).unwrap();
        let mut regs = VcpuRegs { rdi: 0x5_FFFE, rcx: 0x7_0002, ..VcpuRegs::default() };
        assert_eq!(mem.begin(stosw, &mut regs, &s), Ok(exit(VcpuExitReason::MmioWrite, MMIO + 0xFFFE, 0)));
        assert_eq!((regs.rdi, regs.rcx, regs.rip), (0x5_0000, 0x7_0001, 0));
        assert_eq!(mem.begin(stosw, &mut regs, &s), Ok(exit(VcpuExitReason::MmioWrite, MMIO, 0)));
        assert_eq!((regs.rdi, regs.rcx, regs.rip), (0x5_0002, 0x7_0000, 2));
        let mut regs = VcpuRegs { rdi: 0, rcx: 2, rflags: RFLAGS_DF, ..VcpuRegs::default() };
        mem.begin(stosw, &mut regs, &s).unwrap();
        assert_eq!(regs.rdi, 0xFFFE);
        let stosd = decode_string(&[0x67, 0xAB], CodeSize::Bits64).unwrap();
        let mut regs = VcpuRegs { rdi: 0xF_FFFF_FFFC, ..VcpuRegs::default() };
        assert_eq!(mem.begin(stosd, &mut regs, &sregs(CodeSize::Bits64)), Ok(exit(VcpuExitReason::MmioWrite, 0xFFFF_FFFC, 0)));
        assert_eq!(regs.rdi, 0);
        // A 32-bit linear address wraps at 4 GiB.
        let mut s = sregs(CodeSize::Bits32);
        (s.ds.base, s.es.base) = (0xFFFF_F000, MMIO);
        let mut regs = VcpuRegs { rsi: 0x1010, ..VcpuRegs::default() };
        let movsb = decode_string(&[0xA4], CodeSize::Bits32).unwrap();
        assert_eq!(mem.begin(movsb, &mut regs, &s), Ok(exit(VcpuExitReason::MmioWrite, MMIO, mem.get(0x10, 1))));

        // An element across two RAM pages that are not neighbours, as source and destination.
        let s = sregs(CodeSize::Bits64);
        let movsq = decode_string(&[0x48, 0xA5], CodeSize::Bits64).unwrap();
        mem.remap = Some((0x3000, 0x9000));
        let mut regs = VcpuRegs { rsi: 0x2FFD, rdi: MMIO + 0xFF8, ..VcpuRegs::default() };
        let split = mem.get(0x2FFD, 3) | mem.get(0x9000, 5) << 24;
        assert_eq!(mem.begin(movsq, &mut regs, &s), Ok(exit(VcpuExitReason::MmioWrite, MMIO + 0xFF8, split)));
        let mut regs = VcpuRegs { rsi: MMIO, rdi: 0x2FFD, ..VcpuRegs::default() };
        let read = waits(mem.begin(movsq, &mut regs, &s), VcpuExitReason::MmioRead, MMIO);
        assert_eq!(read.complete(&mut regs, &mut mem, 0x0807_0605_0403_0201), Ok(StringNext::Resume));
        assert_eq!((mem.get(0x2FFD, 3), mem.get(0x9000, 5)), (0x03_0201, 0x08_0706_0504));

        // Partly in MMIO: refused with nothing changed, also when it is the destination of a
        // device read. The next page can be another device even at the next address.
        for (from, to) in [(0x3000, MMIO), (MMIO + 0x1000, MMIO + 0x1000), (MMIO + 0x1000, 0x3000)] {
            mem.remap = Some((from, to));
            for (rsi, rdi) in [(MMIO + 0x4000, from - 4), (0x5000, from - 4), (from - 4, 0x5000)] {
                let start = VcpuRegs { rsi, rdi, ..VcpuRegs::default() };
                let mut regs = start;
                let ram = mem.ram.clone();
                assert_eq!(mem.begin(movsq, &mut regs, &s), Err(HalError::Unsupported));
                assert!(regs == start && mem.ram == ram);
            }
        }

        // The last byte of the 64-bit address space is not followed by address 0.
        mem.remap = None;
        let stosq = decode_string(&[0x48, 0xAB], CodeSize::Bits64).unwrap();
        for (rdi, want) in [(0xFFFF_FFFF_FFFF_FFFC, Err(HalError::InvalidArg)), (0xFFFF_FFFF_FFFF_FFF8, Ok(exit(VcpuExitReason::MmioWrite, 0xFFFF_FFFF_FFFF_FFF8, 0)))] {
            let mut regs = VcpuRegs { rdi, ..VcpuRegs::default() };
            assert_eq!(mem.begin(stosq, &mut regs, &s), want);
            assert_eq!(regs.rdi, if want.is_ok() { 0 } else { rdi });
        }
    }

    #[test]
    fn hv_string_segment_limits_and_rights() {
        use CodeSize::*;
        let mut mem = Mem::new();
        let mut check = |bytes: &[u8], code, cr0, vm86: bool, seg: VcpuSegment, offset: u64, ok: bool| {
            let mut s = sregs(code);
            (s.cr0, s.ds, s.es) = (cr0, seg, seg);
            let rflags = if vm86 { RFLAGS_VM } else { 0 };
            let start = VcpuRegs { rsi: offset, rdi: offset, rflags, ..VcpuRegs::default() };
            let mut regs = start;
            let next = mem.begin(decode_string(bytes, code).unwrap(), &mut regs, &s);
            if ok {
                assert!(next.is_ok(), "{bytes:02x?} {seg:x?} {offset:#x}: {next:?}");
            } else {
                assert_eq!((next, regs), (Err(HalError::InvalidArg), start), "{bytes:02x?} {seg:x?} {offset:#x}");
            }
        };
        let seg = |limit, attrib| VcpuSegment { limit, attrib, ..VcpuSegment::default() };
        let (insw, outsw, stosb, movsb) = (&[0x6D][..], &[0x6F][..], &[0xAA][..], &[0xA4][..]);

        // Real mode: the element must end at the limit, and access rights do not count.
        for (offset, ok) in [(0xFFFE, true), (0xFFFF, false)] {
            check(insw, Bits16, 0, false, seg(0xFFFF, 0), offset, ok);
            check(outsw, Bits16, 0, false, seg(0xFFFF, 0), offset, ok);
            check(insw, Bits16, CR0_PE, true, seg(0xFFFF, 0), offset, ok);
        }
        check(stosb, Bits32, 0, false, seg(0x2FFF, 0), 0x3000, false);
        check(&[0xAB], Bits32, 0, false, seg(0xFFFF_FFFF, 0), 0xFFFF_FFFD, false);

        // Protected mode: (attributes, load, store).
        for (attrib, load, store) in [(0xC93, true, true), (0xC91, true, false), (0xC9B, true, false), (0xC99, false, false), (0xC13, false, false), (0xC83, false, false), (0, false, false)] {
            check(&[0x6E], Bits32, CR0_PE, false, seg(0xFFFF, attrib), 0x100, load);
            check(stosb, Bits32, CR0_PE, false, seg(0xFFFF, attrib), 0x100, store);
            check(movsb, Bits32, CR0_PE, false, seg(0xFFFF, attrib), 0x100, load && store);
            // 64-bit code uses neither the limit nor the rights.
            check(movsb, Bits64, CR0_PE, false, seg(0, attrib), 0x100, true);
        }
        // An expand-down segment starts above its limit and ends at 64 KiB or 4 GiB.
        for (attrib, offset, ok) in [(0x097, 0xFFF, false), (0x097, 0x1000, true), (0x097, 0xFFFE, true), (0x097, 0xFFFF, false), (0xC97, 0xFFFF, true), (0xC97, 0xFFFF_FFFF, false)] {
            check(&[0x66, 0x6D], Bits32, CR0_PE, false, seg(0xFFF, attrib), offset, ok);
        }
    }

    /// A fault anywhere in the destination shows before a device or the first page is touched.
    #[test]
    fn hv_string_faults_change_nothing() {
        let s = sregs(CodeSize::Bits64);
        for (write_protected, broken, error) in [
            (Some(0x3000), None, HalError::NotMapped),
            (Some(0x2000), None, HalError::NotMapped),
            (None, Some(0x3000), HalError::OutOfMemory),
            (None, Some(0x2000), HalError::OutOfMemory),
        ] {
            let mut mem = Mem { write_protected, broken, ..Mem::new() };
            let ram = mem.ram.clone();
            for (bytes, rsi) in [(&[0x48, 0xAB][..], 0), (&[0x48, 0xA5][..], 0x5000), (&[0x48, 0xA5][..], MMIO), (&[0x6D][..], 0)] {
                let start = VcpuRegs { rax: 0x5A5A_5A5A_5A5A_5A5A, rsi, rdi: 0x2FFE, rdx: 0x511, ..VcpuRegs::default() };
                let mut regs = start;
                let insn = decode_string(bytes, CodeSize::Bits64).unwrap();
                assert_eq!(mem.begin(insn, &mut regs, &s), Err(error), "{bytes:02x?}");
                assert!(regs == start && mem.ram == ram, "{bytes:02x?}");
            }
            // The same pages can still be read unless they are broken.
            let mut regs = VcpuRegs { rsi: 0x2FFE, rdx: 0x511, ..VcpuRegs::default() };
            let outsd = mem.begin(decode_string(&[0x6F], CodeSize::Bits64).unwrap(), &mut regs, &s);
            assert_eq!(outsd, if broken.is_some() { Err(error) } else { Ok(exit(VcpuExitReason::IoOut, 0x511, mem.get(0x2FFE, 4))) });
        }

        // The second page breaks while the device answers: the first one stays as it was.
        let mut mem = Mem::new();
        let ram = mem.ram.clone();
        let insd = decode_string(&[0xF3, 0x6D], CodeSize::Bits64).unwrap();
        let start = VcpuRegs { rdi: 0x2FFE, rdx: 0x511, rcx: 2, ..VcpuRegs::default() };
        let mut regs = start;
        let read = waits(mem.begin(insd, &mut regs, &s), VcpuExitReason::IoIn, 0x511);
        mem.broken = Some(0x3000);
        assert_eq!(read.complete(&mut regs, &mut mem, 0x5A5A_5A5A), Err(HalError::OutOfMemory));
        assert!(regs == start && mem.ram == ram);
        // The caller still has the value, and can finish the element later.
        mem.broken = None;
        assert_eq!(read.complete(&mut regs, &mut mem, 0x5A5A_5A5A), Ok(StringNext::Resume));
        assert_eq!((mem.get(0x2FFE, 4), regs.rdi, regs.rcx, regs.rip), (0x5A5A_5A5A, 0x3002, 1, 0));

        // Half in ROM and half in RAM: only the RAM half is written.
        let stosd = decode_string(&[0xAB], CodeSize::Bits64).unwrap();
        let mut regs = VcpuRegs { rax: 0x4433_2211, rdi: ROM + 0xFFE, ..VcpuRegs::default() };
        let old = mem.get(ROM + 0xFFE, 2);
        assert_eq!(mem.begin(stosd, &mut regs, &s), Ok(StringNext::Resume));
        assert_eq!((mem.get(ROM + 0xFFE, 2), mem.get(ROM + 0x1000, 2), regs.rdi), (old, 0x4433, ROM + 0x1002));
    }

    #[test]
    fn hv_string_device_to_device_rom_and_ports() {
        let s = sregs(CodeSize::Bits64);
        let mut mem = Mem::new();

        // MMIO to MMIO takes two exits per iteration.
        let movsd = decode_string(&[0xF3, 0xA5], CodeSize::Bits64).unwrap();
        let mut regs = VcpuRegs { rsi: MMIO, rdi: MMIO + 0x1000, rcx: 2, ..VcpuRegs::default() };
        for i in 0..2 {
            assert_eq!((regs.rip, regs.rcx), (0, 2 - i));
            let read = waits(mem.begin(movsd, &mut regs, &s), VcpuExitReason::MmioRead, MMIO + 4 * i);
            assert_eq!((regs.rip, regs.rcx), (0, 2 - i));
            assert_eq!(read.complete(&mut regs, &mut mem, 0x55 + i), Ok(exit(VcpuExitReason::MmioWrite, MMIO + 0x1000 + 4 * i, 0x55 + i)));
        }
        assert_eq!((regs.rip, regs.rcx), (2, 0));

        // A ROM drops the store, and the instruction still goes on.
        let old = mem.get(ROM, 8);
        let stosb = decode_string(&[0xF3, 0xAA], CodeSize::Bits64).unwrap();
        let mut regs = VcpuRegs { rax: !old, rdi: ROM, rcx: 1, ..VcpuRegs::default() };
        assert_eq!(mem.begin(stosb, &mut regs, &s), Ok(StringNext::Resume));
        assert_eq!((mem.get(ROM, 8), regs.rdi, regs.rip), (old, ROM + 1, 2));

        // REP INSB as firmware reads the fw_cfg data port, then REP OUTSB from RAM and MMIO.
        let insb = decode_string(&[0xF3, 0x6C], CodeSize::Bits64).unwrap();
        let mut regs = VcpuRegs { rdx: 0xFFFF_0511, rdi: 0x4FFF, rcx: 2, ..VcpuRegs::default() };
        for (i, byte) in [0x51u64, 0x45].into_iter().enumerate() {
            assert_eq!((regs.rip, regs.rcx), (0, 2 - i as u64));
            let read = waits(mem.begin(insb, &mut regs, &s), VcpuExitReason::IoIn, 0x511);
            assert_eq!(read.complete(&mut regs, &mut mem, byte), Ok(StringNext::Resume));
        }
        assert_eq!((mem.get(0x4FFF, 2), regs.rdi, regs.rcx, regs.rip), (0x4551, 0x5001, 0, 2));
        let mut regs = VcpuRegs { rdx: 0x511, ..VcpuRegs::default() };
        assert_eq!(mem.begin(insb, &mut regs, &s), Ok(StringNext::Resume), "a zero count leaves the port alone");
        assert_eq!(regs.rip, 2);

        let outsb = decode_string(&[0xF3, 0x6E], CodeSize::Bits64).unwrap();
        let mut regs = VcpuRegs { rdx: 0x402, rsi: 0x4FFF, rdi: 9, rcx: 2, ..VcpuRegs::default() };
        assert_eq!(mem.begin(outsb, &mut regs, &s), Ok(exit(VcpuExitReason::IoOut, 0x402, 0x51)));
        assert_eq!((regs.rsi, regs.rdi, regs.rcx, regs.rip), (0x5000, 9, 1, 0));
        regs.rsi = MMIO;
        let read = waits(mem.begin(outsb, &mut regs, &s), VcpuExitReason::MmioRead, MMIO);
        assert_eq!(read.complete(&mut regs, &mut mem, 0x99), Ok(exit(VcpuExitReason::IoOut, 0x402, 0x99)));
        assert_eq!((regs.rsi, regs.rcx, regs.rip), (MMIO + 1, 0, 2));
    }
}
