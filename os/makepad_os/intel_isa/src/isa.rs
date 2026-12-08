//! Clean-room Intel Gen12 / Xe-LP, Xe-HPG / Xe-LPG, and Xe2 128-bit EU/XVE instruction
//! encoder, decoder, and disassembler (`#![forbid(unsafe_code)]`).
//!
//! Reference: `os/makepad_os/docs/hw/intel/eu-xve-isa.md` (`intel.eu-xve-isa r1`).

use std::fmt::Write as _;

/// Target Intel EU/XVE ISA generation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IntelArch {
    /// Gen12 / Xe-LP (Tiger/Rocket/Alder/Raptor Lake, DG1): SIMD8/16, 128 GRFs, 8-bit SWSB, legacy HDC.
    Gen12XeLp,
    /// Xe-HPG / Xe-LPG (Arc Alchemist, Meteor/Arrow Lake): SIMD8/16, 128 GRFs, 8-bit SWSB, LSC.
    XeHpg,
    /// Xe2-LPG / Xe2-HPG (Lunar Lake, Battlemage, Panther Lake): SIMD16/32, 256 wide GRFs, 10-bit SWSB, LSC.
    Xe2,
}

impl IntelArch {
    pub const fn arch_code(self) -> u16 {
        match self {
            Self::Gen12XeLp => 0x1200,
            Self::XeHpg => 0x1255,
            Self::Xe2 => 0x2001,
        }
    }

    pub const fn from_arch_code(code: u16) -> Option<Self> {
        match code {
            0x1200 => Some(Self::Gen12XeLp),
            0x1255 | 0x1270 => Some(Self::XeHpg),
            0x2001 | 0x2004 | 0x3000 => Some(Self::Xe2),
            _ => None,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Gen12XeLp => "Gen12-XeLP",
            Self::XeHpg => "Xe-HPG",
            Self::Xe2 => "Xe2",
        }
    }

    /// Maximum GRFs addressable per hardware thread (`128` on Gen12/Xe-HPG, `256` on Xe2).
    pub const fn max_grfs(self) -> u16 {
        match self {
            Self::Gen12XeLp | Self::XeHpg => 128,
            Self::Xe2 => 256,
        }
    }

    /// Maximum SWSB SBID tokens (`16` on Gen12/Xe-HPG, `32` on Xe2).
    pub const fn max_sbids(self) -> u8 {
        match self {
            Self::Gen12XeLp | Self::XeHpg => 16,
            Self::Xe2 => 32,
        }
    }

    /// Default SIMD execution width for compiled draw & compute stages.
    pub const fn default_exec_size(self) -> ExecSize {
        match self {
            Self::Gen12XeLp | Self::XeHpg => ExecSize::S8,
            Self::Xe2 => ExecSize::S16,
        }
    }

    /// True if this architecture uses the LSC (`UGM`/`SLM`/`TGM`) dataport.
    pub const fn has_lsc(self) -> bool {
        !matches!(self, Self::Gen12XeLp)
    }
}

/// 7-bit Gen12/Xe-HPG/Xe2 EU/XVE instruction opcodes.
pub mod opcode {
    pub const SYNC: u8 = 0x01;
    pub const JMPI: u8 = 0x20;
    pub const IF: u8 = 0x22;
    pub const ELSE: u8 = 0x24;
    pub const ENDIF: u8 = 0x25;
    pub const WHILE: u8 = 0x27;
    pub const BREAK: u8 = 0x28;
    pub const CONT: u8 = 0x29;
    pub const HALT: u8 = 0x2A;
    pub const SEND: u8 = 0x31;
    pub const MATH: u8 = 0x38;
    pub const ADD: u8 = 0x40;
    pub const MUL: u8 = 0x41;
    pub const MAD: u8 = 0x5B;
    pub const NOP: u8 = 0x60;
    pub const MOV: u8 = 0x61;
    pub const SEL: u8 = 0x62;
    pub const NOT: u8 = 0x64;
    pub const AND: u8 = 0x65;
    pub const OR: u8 = 0x66;
    pub const XOR: u8 = 0x67;
    pub const SHR: u8 = 0x68;
    pub const SHL: u8 = 0x69;
    pub const ASR: u8 = 0x6C;
    pub const CMP: u8 = 0x70;
}

/// SIMD execution size (`1, 2, 4, 8, 16, 32`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ExecSize {
    S1 = 0,
    S2 = 1,
    S4 = 2,
    S8 = 3,
    S16 = 4,
    S32 = 5,
}

impl ExecSize {
    pub const fn lanes(self) -> u8 {
        1u8 << (self as u8)
    }

    pub const fn from_code(c: u8) -> Option<Self> {
        match c {
            0 => Some(Self::S1),
            1 => Some(Self::S2),
            2 => Some(Self::S4),
            3 => Some(Self::S8),
            4 => Some(Self::S16),
            5 => Some(Self::S32),
            _ => None,
        }
    }
}

/// EU operand scalar element type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum RegType {
    Ud = 0,
    D = 1,
    Uw = 2,
    W = 3,
    Ub = 4,
    B = 5,
    F = 8,
    Hf = 9,
    Df = 10,
}

impl RegType {
    pub const fn from_code(c: u8) -> Option<Self> {
        match c {
            0 => Some(Self::Ud),
            1 => Some(Self::D),
            2 => Some(Self::Uw),
            3 => Some(Self::W),
            4 => Some(Self::Ub),
            5 => Some(Self::B),
            8 => Some(Self::F),
            9 => Some(Self::Hf),
            10 => Some(Self::Df),
            _ => None,
        }
    }

    pub const fn suffix(self) -> &'static str {
        match self {
            Self::Ud => "ud",
            Self::D => "d",
            Self::Uw => "uw",
            Self::W => "w",
            Self::Ub => "ub",
            Self::B => "b",
            Self::F => "f",
            Self::Hf => "hf",
            Self::Df => "df",
        }
    }
}

/// Architecture Register File (`ARF`) registers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ArfReg {
    Null = 0x00,
    Addr0 = 0x10,
    Acc0 = 0x20,
    Flag0 = 0x30,
    Flag1 = 0x31,
    Ce0 = 0x40,
    Ip = 0x80,
    Sr0 = 0x90,
}

impl ArfReg {
    pub const fn from_code(c: u8) -> Option<Self> {
        match c {
            0x00 => Some(Self::Null),
            0x10 => Some(Self::Addr0),
            0x20 => Some(Self::Acc0),
            0x30 => Some(Self::Flag0),
            0x31 => Some(Self::Flag1),
            0x40 => Some(Self::Ce0),
            0x80 => Some(Self::Ip),
            0x90 => Some(Self::Sr0),
            _ => None,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Null => "null",
            Self::Addr0 => "a0",
            Self::Acc0 => "acc0",
            Self::Flag0 => "f0",
            Self::Flag1 => "f1",
            Self::Ce0 => "ce0",
            Self::Ip => "ip",
            Self::Sr0 => "sr0",
        }
    }
}

/// Physical EU/XVE register (GRF `r0..r255` or ARF).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reg {
    Grf { reg: u8, subreg: u8 },
    Arf { reg: ArfReg, subreg: u8 },
}

impl Reg {
    #[inline]
    pub const fn grf(reg: u8) -> Self {
        Self::Grf { reg, subreg: 0 }
    }

    #[inline]
    pub const fn grf_sub(reg: u8, subreg: u8) -> Self {
        Self::Grf { reg, subreg }
    }

    #[inline]
    pub const fn null() -> Self {
        Self::Arf { reg: ArfReg::Null, subreg: 0 }
    }

    #[inline]
    pub const fn arf(reg: ArfReg, subreg: u8) -> Self {
        Self::Arf { reg, subreg }
    }

    pub const fn raw_parts(self) -> (u8, u8, bool) {
        match self {
            Self::Grf { reg, subreg } => (reg, subreg & 0x1F, false),
            Self::Arf { reg, subreg } => (reg as u8, subreg & 0x1F, true),
        }
    }

    pub const fn from_raw(reg: u8, subreg: u8, is_arf: bool) -> Option<Self> {
        if is_arf {
            match ArfReg::from_code(reg) {
                Some(a) => Some(Self::Arf { reg: a, subreg: subreg & 0x1F }),
                None => None,
            }
        } else {
            Some(Self::Grf { reg, subreg: subreg & 0x1F })
        }
    }
}

/// Source modifiers (`-x`, `(abs)x`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SrcMod {
    pub neg: bool,
    pub abs: bool,
}

/// Instruction source operand: register or 32-bit immediate literal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operand {
    Reg {
        reg: Reg,
        ty: RegType,
        mods: SrcMod,
        /// `false` = normal `<1;1,0>` vector stride; `true` = scalar broadcast `<0;1,0>`.
        broadcast: bool,
    },
    Imm32 {
        bits: u32,
        ty: RegType,
    },
}

impl Operand {
    pub const fn grf(reg: u8, ty: RegType) -> Self {
        Self::Reg { reg: Reg::grf(reg), ty, mods: SrcMod { neg: false, abs: false }, broadcast: false }
    }

    pub const fn grf_mod(reg: u8, ty: RegType, neg: bool, abs: bool) -> Self {
        Self::Reg { reg: Reg::grf(reg), ty, mods: SrcMod { neg, abs }, broadcast: false }
    }

    pub const fn grf_broadcast(reg: u8, subreg: u8, ty: RegType) -> Self {
        Self::Reg {
            reg: Reg::grf_sub(reg, subreg),
            ty,
            mods: SrcMod { neg: false, abs: false },
            broadcast: true,
        }
    }

    pub const fn imm_f32(v: f32) -> Self {
        Self::Imm32 { bits: v.to_bits(), ty: RegType::F }
    }

    pub const fn imm_u32(v: u32) -> Self {
        Self::Imm32 { bits: v, ty: RegType::Ud }
    }

    pub const fn imm_i32(v: i32) -> Self {
        Self::Imm32 { bits: v as u32, ty: RegType::D }
    }
}

/// Conditional modifier for `cmp` / `sel` / ALU instructions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum CondMod {
    None = 0,
    Eq = 1,
    Ne = 2,
    Gt = 3,
    Ge = 4,
    Lt = 5,
    Le = 6,
}

impl CondMod {
    pub const fn from_code(c: u8) -> Option<Self> {
        match c {
            0 => Some(Self::None),
            1 => Some(Self::Eq),
            2 => Some(Self::Ne),
            3 => Some(Self::Gt),
            4 => Some(Self::Ge),
            5 => Some(Self::Lt),
            6 => Some(Self::Le),
            _ => None,
        }
    }

    pub const fn suffix(self) -> &'static str {
        match self {
            Self::None => "",
            Self::Eq => ".eq",
            Self::Ne => ".ne",
            Self::Gt => ".gt",
            Self::Ge => ".ge",
            Self::Lt => ".lt",
            Self::Le => ".le",
        }
    }
}

/// Predication control.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum PredCtrl {
    None = 0,
    Normal = 1,
    Any4h = 2,
    Any8h = 3,
    Any16h = 4,
}

impl PredCtrl {
    pub const fn from_code(c: u8) -> Option<Self> {
        match c {
            0 => Some(Self::None),
            1 => Some(Self::Normal),
            2 => Some(Self::Any4h),
            3 => Some(Self::Any8h),
            4 => Some(Self::Any16h),
            _ => None,
        }
    }
}

/// Extended Math unit function codes (`math` opcode `0x38`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum MathFc {
    Inv = 1,
    Log = 2,
    Exp = 3,
    Sqrt = 4,
    Rsq = 5,
    Sin = 6,
    Cos = 7,
    Fdiv = 9,
    Pow = 10,
}

impl MathFc {
    pub const fn from_code(c: u8) -> Option<Self> {
        match c {
            1 => Some(Self::Inv),
            2 => Some(Self::Log),
            3 => Some(Self::Exp),
            4 => Some(Self::Sqrt),
            5 => Some(Self::Rsq),
            6 => Some(Self::Sin),
            7 => Some(Self::Cos),
            9 => Some(Self::Fdiv),
            10 => Some(Self::Pow),
            _ => None,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Inv => "inv",
            Self::Log => "log",
            Self::Exp => "exp",
            Self::Sqrt => "sqrt",
            Self::Rsq => "rsq",
            Self::Sin => "sin",
            Self::Cos => "cos",
            Self::Fdiv => "fdiv",
            Self::Pow => "pow",
        }
    }
}

/// `sync` instruction function codes (`0x01`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum SyncFc {
    Nop = 0,
    AllRd = 1,
    AllWr = 2,
    Bar = 15,
}

impl SyncFc {
    pub const fn from_code(c: u8) -> Option<Self> {
        match c {
            0 => Some(Self::Nop),
            1 => Some(Self::AllRd),
            2 => Some(Self::AllWr),
            15 => Some(Self::Bar),
            _ => None,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Nop => "nop",
            Self::AllRd => "allrd",
            Self::AllWr => "allwr",
            Self::Bar => "bar",
        }
    }
}

/// Shared Function IDs (`SFID`) for `send` (`0x31`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Sfid {
    Null = 0,
    Sampler = 2,
    Gateway = 3,
    Urb = 6,
    DpDc0 = 8,
    DpDc1 = 10,
    Rtw = 12,
    Slm = 13,
    Ugm = 14,
    Tgm = 15,
}

impl Sfid {
    pub const fn from_code(c: u8) -> Option<Self> {
        match c {
            0 => Some(Self::Null),
            2 => Some(Self::Sampler),
            3 => Some(Self::Gateway),
            6 => Some(Self::Urb),
            8 => Some(Self::DpDc0),
            10 => Some(Self::DpDc1),
            12 => Some(Self::Rtw),
            13 => Some(Self::Slm),
            14 => Some(Self::Ugm),
            15 => Some(Self::Tgm),
            _ => None,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Null => "null",
            Self::Sampler => "sampler",
            Self::Gateway => "gateway",
            Self::Urb => "urb",
            Self::DpDc0 => "dc0",
            Self::DpDc1 => "dc1",
            Self::Rtw => "rtw",
            Self::Slm => "slm",
            Self::Ugm => "ugm",
            Self::Tgm => "tgm",
        }
    }
}

/// Software Scoreboard (`SWSB`) annotation carried on every Gen12 / Xe-HPG / Xe2 instruction.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Swsb {
    #[default]
    None,
    /// Wait on the `n`-th preceding in-order ALU instruction (`1..=7`, syntax `@n`).
    RegDist(u8),
    /// Allocate SBID token `id` (`0..=15` Gen12/Xe-HPG, `0..=31` Xe2) for this out-of-order op (`$id`).
    SetSbid(u8),
    /// Wait for out-of-order SBID `id` destination writeback (`$id.dst`).
    WaitDst(u8),
    /// Wait for out-of-order SBID `id` source read (`$id.src`).
    WaitSrc(u8),
    /// Combined in-order reg-dist `@dist` + out-of-order `$id.dst` wait.
    RegDistAndWaitDst { dist: u8, sbid: u8 },
}

impl Swsb {
    pub fn encode(self, arch: IntelArch) -> Result<u16, String> {
        let max_sbid = arch.max_sbids();
        match arch {
            IntelArch::Gen12XeLp | IntelArch::XeHpg => match self {
                Self::None => Ok(0x00),
                Self::RegDist(d) if (1..=7).contains(&d) => Ok(u16::from(d)),
                Self::SetSbid(id) if id < max_sbid => Ok(0x10 | u16::from(id)),
                Self::WaitDst(id) if id < max_sbid => Ok(0x20 | u16::from(id)),
                Self::WaitSrc(id) if id < max_sbid => Ok(0x30 | u16::from(id)),
                Self::RegDistAndWaitDst { dist, sbid }
                    if (1..=7).contains(&dist) && sbid < max_sbid =>
                {
                    Ok((u16::from(dist + 3) << 4) | u16::from(sbid))
                }
                _ => Err(format!("invalid SWSB {self:?} for {}", arch.name())),
            },
            IntelArch::Xe2 => match self {
                Self::None => Ok(0x000),
                Self::RegDist(d) if (1..=7).contains(&d) => Ok(u16::from(d)),
                Self::SetSbid(id) if id < max_sbid => Ok(0x020 | u16::from(id)),
                Self::WaitDst(id) if id < max_sbid => Ok(0x040 | u16::from(id)),
                Self::WaitSrc(id) if id < max_sbid => Ok(0x060 | u16::from(id)),
                Self::RegDistAndWaitDst { dist, sbid }
                    if (1..=7).contains(&dist) && sbid < max_sbid =>
                {
                    Ok(0x100 | (u16::from(dist) << 5) | u16::from(sbid))
                }
                _ => Err(format!("invalid SWSB {self:?} for Xe2")),
            },
        }
    }

    pub fn decode(arch: IntelArch, raw: u16) -> Result<Self, String> {
        match arch {
            IntelArch::Gen12XeLp | IntelArch::XeHpg => {
                if raw > 0xFF {
                    return Err(format!("Gen12/Xe-HPG SWSB bits[9:8] non-zero: {raw:#x}"));
                }
                let b = raw as u8;
                match b {
                    0x00 => Ok(Self::None),
                    0x01..=0x07 => Ok(Self::RegDist(b)),
                    0x10..=0x1F => Ok(Self::SetSbid(b & 0x0F)),
                    0x20..=0x2F => Ok(Self::WaitDst(b & 0x0F)),
                    0x30..=0x3F => Ok(Self::WaitSrc(b & 0x0F)),
                    0x40..=0xAF => {
                        let dist = (b >> 4) - 3;
                        let sbid = b & 0x0F;
                        Ok(Self::RegDistAndWaitDst { dist, sbid })
                    }
                    _ => Err(format!("unknown Gen12/Xe-HPG SWSB {b:#04x}")),
                }
            }
            IntelArch::Xe2 => match raw {
                0x000 => Ok(Self::None),
                0x001..=0x007 => Ok(Self::RegDist(raw as u8)),
                0x020..=0x03F => Ok(Self::SetSbid((raw & 0x1F) as u8)),
                0x040..=0x05F => Ok(Self::WaitDst((raw & 0x1F) as u8)),
                0x060..=0x07F => Ok(Self::WaitSrc((raw & 0x1F) as u8)),
                0x120..=0x1FF => {
                    let dist = ((raw >> 5) & 7) as u8;
                    let sbid = (raw & 0x1F) as u8;
                    Ok(Self::RegDistAndWaitDst { dist, sbid })
                }
                _ => Err(format!("unknown Xe2 SWSB {raw:#05x}")),
            },
        }
    }
}

/// Binary ALU operations sharing the canonical 2-source encoding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Alu2Op {
    Add,
    Mul,
    Sel,
    And,
    Or,
    Xor,
    Shl,
    Shr,
    Asr,
}

impl Alu2Op {
    pub const fn opcode(self) -> u8 {
        match self {
            Self::Add => opcode::ADD,
            Self::Mul => opcode::MUL,
            Self::Sel => opcode::SEL,
            Self::And => opcode::AND,
            Self::Or => opcode::OR,
            Self::Xor => opcode::XOR,
            Self::Shl => opcode::SHL,
            Self::Shr => opcode::SHR,
            Self::Asr => opcode::ASR,
        }
    }

    pub const fn from_opcode(op: u8) -> Option<Self> {
        match op {
            opcode::ADD => Some(Self::Add),
            opcode::MUL => Some(Self::Mul),
            opcode::SEL => Some(Self::Sel),
            opcode::AND => Some(Self::And),
            opcode::OR => Some(Self::Or),
            opcode::XOR => Some(Self::Xor),
            opcode::SHL => Some(Self::Shl),
            opcode::SHR => Some(Self::Shr),
            opcode::ASR => Some(Self::Asr),
            _ => None,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Add => "add",
            Self::Mul => "mul",
            Self::Sel => "sel",
            Self::And => "and",
            Self::Or => "or",
            Self::Xor => "xor",
            Self::Shl => "shl",
            Self::Shr => "shr",
            Self::Asr => "asr",
        }
    }
}

/// Structured & jump branch instructions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BranchOp {
    Jmpi,
    If,
    Else,
    Endif,
    While,
    Break,
    Cont,
    Halt,
}

impl BranchOp {
    pub const fn opcode(self) -> u8 {
        match self {
            Self::Jmpi => opcode::JMPI,
            Self::If => opcode::IF,
            Self::Else => opcode::ELSE,
            Self::Endif => opcode::ENDIF,
            Self::While => opcode::WHILE,
            Self::Break => opcode::BREAK,
            Self::Cont => opcode::CONT,
            Self::Halt => opcode::HALT,
        }
    }

    pub const fn from_opcode(op: u8) -> Option<Self> {
        match op {
            opcode::JMPI => Some(Self::Jmpi),
            opcode::IF => Some(Self::If),
            opcode::ELSE => Some(Self::Else),
            opcode::ENDIF => Some(Self::Endif),
            opcode::WHILE => Some(Self::While),
            opcode::BREAK => Some(Self::Break),
            opcode::CONT => Some(Self::Cont),
            opcode::HALT => Some(Self::Halt),
            _ => None,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Jmpi => "jmpi",
            Self::If => "if",
            Self::Else => "else",
            Self::Endif => "endif",
            Self::While => "while",
            Self::Break => "break",
            Self::Cont => "cont",
            Self::Halt => "halt",
        }
    }
}

/// One uncompressed 128-bit Intel Gen12 / Xe-HPG / Xe2 EU/XVE instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Inst {
    Nop {
        swsb: Swsb,
    },
    Mov {
        exec: ExecSize,
        pred: PredCtrl,
        pred_inv: bool,
        no_mask: bool,
        saturate: bool,
        dst: Reg,
        dst_ty: RegType,
        src0: Operand,
        swsb: Swsb,
    },
    Not {
        exec: ExecSize,
        pred: PredCtrl,
        pred_inv: bool,
        no_mask: bool,
        dst: Reg,
        dst_ty: RegType,
        src0: Operand,
        swsb: Swsb,
    },
    Alu2 {
        op: Alu2Op,
        exec: ExecSize,
        pred: PredCtrl,
        pred_inv: bool,
        no_mask: bool,
        saturate: bool,
        cond: CondMod,
        dst: Reg,
        dst_ty: RegType,
        src0: Operand,
        src1: Operand,
        swsb: Swsb,
    },
    Mad {
        exec: ExecSize,
        pred: PredCtrl,
        pred_inv: bool,
        no_mask: bool,
        saturate: bool,
        dst: Reg,
        dst_ty: RegType,
        src0: Operand,
        src1: Operand,
        src2: Operand,
        swsb: Swsb,
    },
    Cmp {
        exec: ExecSize,
        pred: PredCtrl,
        pred_inv: bool,
        no_mask: bool,
        cond: CondMod,
        flag_subreg: u8,
        dst: Reg,
        dst_ty: RegType,
        src0: Operand,
        src1: Operand,
        swsb: Swsb,
    },
    Math {
        fc: MathFc,
        exec: ExecSize,
        pred: PredCtrl,
        pred_inv: bool,
        no_mask: bool,
        saturate: bool,
        dst: Reg,
        dst_ty: RegType,
        src0: Operand,
        src1: Option<Operand>,
        swsb: Swsb,
    },
    Send {
        sfid: Sfid,
        exec: ExecSize,
        pred: PredCtrl,
        pred_inv: bool,
        no_mask: bool,
        eot: bool,
        dst: Reg,
        src0: Reg,
        src1: Reg,
        /// 15-bit extended message descriptor (e.g. ex_msg_len / ex_bso).
        ex_desc: u32,
        /// 32-bit message descriptor (`bti`, `msg_len`, `rsp_len`, LSC opcode).
        desc: u32,
        swsb: Swsb,
    },
    Sync {
        fc: SyncFc,
        exec: ExecSize,
        swsb: Swsb,
    },
    Branch {
        op: BranchOp,
        exec: ExecSize,
        pred: PredCtrl,
        pred_inv: bool,
        no_mask: bool,
        jip: i32,
        uip: i32,
        swsb: Swsb,
    },
}

fn check_grf(arch: IntelArch, reg: Reg) -> Result<(), String> {
    if let Reg::Grf { reg: r, .. } = reg {
        if u16::from(r) >= arch.max_grfs() {
            return Err(format!("GRF r{r} exceeds {} limit ({})", arch.name(), arch.max_grfs()));
        }
    }
    Ok(())
}

fn check_operand(arch: IntelArch, op: Operand) -> Result<(), String> {
    if let Operand::Reg { reg, .. } = op {
        check_grf(arch, reg)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn pack_w0(
    op: u8,
    swsb_raw: u16,
    exec: ExecSize,
    pred: PredCtrl,
    pred_inv: bool,
    no_mask: bool,
    saturate: bool,
    flag_subreg: u8,
    eot: bool,
    sub_flags: u8,
) -> u32 {
    u32::from(op & 0x7F)
        | (u32::from(swsb_raw & 0x3FF) << 8)
        | (u32::from(exec as u8 & 7) << 18)
        | (u32::from(pred as u8 & 7) << 21)
        | (u32::from(pred_inv) << 24)
        | (u32::from(no_mask) << 25)
        | (u32::from(saturate) << 26)
        | (u32::from(flag_subreg & 1) << 27)
        | (u32::from(eot) << 28)
        | (u32::from(sub_flags & 3) << 30)
}

fn pack_w1_dst_src0(
    aux4: u8,
    dst: Reg,
    dst_ty: RegType,
    src0: Operand,
) -> (u32, u8, u8, Option<u32>) {
    let (dreg, dsub, darf) = dst.raw_parts();
    let (s0_ty, s0_arf, s0_neg, s0_abs, s0_bc, s0_reg, s0_sub, imm) = match src0 {
        Operand::Reg { reg, ty, mods, broadcast } => {
            let (r, sub, arf) = reg.raw_parts();
            (ty, arf, mods.neg, mods.abs, broadcast, r, sub, None)
        }
        Operand::Imm32 { bits, ty } => (ty, false, false, false, false, 0, 0, Some(bits)),
    };
    let w1 = u32::from(aux4 & 0x0F)
        | (u32::from(dst_ty as u8 & 0x0F) << 4)
        | (u32::from(dreg) << 8)
        | (u32::from(darf) << 16)
        | (u32::from(dsub & 0x1F) << 17)
        | (1u32 << 22) // dst stride = 1
        | (u32::from(s0_ty as u8 & 0x0F) << 24)
        | (u32::from(s0_arf) << 28)
        | (u32::from(s0_neg) << 29)
        | (u32::from(s0_abs) << 30)
        | (u32::from(s0_bc) << 31);
    (w1, s0_reg, s0_sub, imm)
}

fn pack_w2_src0_src1(s0_reg: u8, s0_sub: u8, src1: Option<Operand>) -> (u32, u8, Option<u32>) {
    let (s1_reg, s1_sub, s1_ty, s1_arf, s1_neg, s1_abs, s1_bc, imm) = match src1 {
        Some(Operand::Reg { reg, ty, mods, broadcast }) => {
            let (r, sub, arf) = reg.raw_parts();
            (r, sub, ty as u8, arf, mods.neg, mods.abs, broadcast, None)
        }
        Some(Operand::Imm32 { bits, ty }) => (0, 0, ty as u8, false, false, false, false, Some(bits)),
        None => (0, 0, 0, false, false, false, false, None),
    };
    let w2 = u32::from(s0_reg)
        | (u32::from(s0_sub & 0x1F) << 8)
        | (u32::from(s1_reg) << 13)
        | (u32::from(s1_ty & 0x0F) << 21)
        | (u32::from(s1_arf) << 25)
        | (u32::from(s1_neg) << 26)
        | (u32::from(s1_abs) << 27)
        | (u32::from(s1_bc) << 28)
        | (u32::from(s1_sub & 0x07) << 29);
    (w2, s1_sub, imm)
}

/// Encode one Intel EU/XVE instruction into 4 little-endian DWORDs (128 bits).
pub fn encode_inst(arch: IntelArch, inst: &Inst) -> Result<[u32; 4], String> {
    match *inst {
        Inst::Nop { swsb } => {
            let sw = swsb.encode(arch)?;
            Ok([pack_w0(opcode::NOP, sw, ExecSize::S1, PredCtrl::None, false, false, false, 0, false, 0), 0, 0, 0])
        }
        Inst::Sync { fc, exec, swsb } => {
            let sw = swsb.encode(arch)?;
            let w0 = pack_w0(opcode::SYNC, sw, exec, PredCtrl::None, false, true, false, 0, false, 0);
            let w1 = u32::from(fc as u8 & 0x0F);
            Ok([w0, w1, 0, 0])
        }
        Inst::Mov { exec, pred, pred_inv, no_mask, saturate, dst, dst_ty, src0, swsb } => {
            check_grf(arch, dst)?;
            check_operand(arch, src0)?;
            let sw = swsb.encode(arch)?;
            let (w1, s0_reg, s0_sub, imm) = pack_w1_dst_src0(0, dst, dst_ty, src0);
            let w0 = pack_w0(
                opcode::MOV,
                sw,
                exec,
                pred,
                pred_inv,
                no_mask,
                saturate,
                0,
                false,
                u8::from(imm.is_some()),
            );
            let (w2, _, _) = pack_w2_src0_src1(s0_reg, s0_sub, None);
            Ok([w0, w1, w2, imm.unwrap_or(0)])
        }
        Inst::Not { exec, pred, pred_inv, no_mask, dst, dst_ty, src0, swsb } => {
            check_grf(arch, dst)?;
            check_operand(arch, src0)?;
            let sw = swsb.encode(arch)?;
            let (w1, s0_reg, s0_sub, imm) = pack_w1_dst_src0(0, dst, dst_ty, src0);
            let w0 = pack_w0(
                opcode::NOT,
                sw,
                exec,
                pred,
                pred_inv,
                no_mask,
                false,
                0,
                false,
                u8::from(imm.is_some()),
            );
            let (w2, _, _) = pack_w2_src0_src1(s0_reg, s0_sub, None);
            Ok([w0, w1, w2, imm.unwrap_or(0)])
        }
        Inst::Alu2 {
            op,
            exec,
            pred,
            pred_inv,
            no_mask,
            saturate,
            cond,
            dst,
            dst_ty,
            src0,
            src1,
            swsb,
        } => {
            check_grf(arch, dst)?;
            check_operand(arch, src0)?;
            check_operand(arch, src1)?;
            let sw = swsb.encode(arch)?;
            let (w1, s0_reg, s0_sub, imm0) = pack_w1_dst_src0(cond as u8, dst, dst_ty, src0);
            let (w2, s1_sub, imm1) = pack_w2_src0_src1(s0_reg, s0_sub, Some(src1));
            if imm0.is_some() && imm1.is_some() {
                return Err("ALU2 cannot encode two 32-bit immediates".into());
            }
            let sub_flags = u8::from(imm0.is_some()) | (u8::from(imm1.is_some()) << 1);
            let w0 = pack_w0(op.opcode(), sw, exec, pred, pred_inv, no_mask, saturate, 0, false, sub_flags);
            let w3 = imm0.or(imm1).unwrap_or(u32::from(s1_sub & 0x1F));
            Ok([w0, w1, w2, w3])
        }
        Inst::Cmp {
            exec,
            pred,
            pred_inv,
            no_mask,
            cond,
            flag_subreg,
            dst,
            dst_ty,
            src0,
            src1,
            swsb,
        } => {
            check_grf(arch, dst)?;
            check_operand(arch, src0)?;
            check_operand(arch, src1)?;
            let sw = swsb.encode(arch)?;
            let (w1, s0_reg, s0_sub, imm0) = pack_w1_dst_src0(cond as u8, dst, dst_ty, src0);
            let (w2, s1_sub, imm1) = pack_w2_src0_src1(s0_reg, s0_sub, Some(src1));
            if imm0.is_some() && imm1.is_some() {
                return Err("CMP cannot encode two 32-bit immediates".into());
            }
            let sub_flags = u8::from(imm0.is_some()) | (u8::from(imm1.is_some()) << 1);
            let w0 = pack_w0(
                opcode::CMP,
                sw,
                exec,
                pred,
                pred_inv,
                no_mask,
                false,
                flag_subreg,
                false,
                sub_flags,
            );
            let w3 = imm0.or(imm1).unwrap_or(u32::from(s1_sub & 0x1F));
            Ok([w0, w1, w2, w3])
        }
        Inst::Math { fc, exec, pred, pred_inv, no_mask, saturate, dst, dst_ty, src0, src1, swsb } => {
            check_grf(arch, dst)?;
            check_operand(arch, src0)?;
            if let Some(s1) = src1 {
                check_operand(arch, s1)?;
            }
            let sw = swsb.encode(arch)?;
            let (w1, s0_reg, s0_sub, imm0) = pack_w1_dst_src0(fc as u8, dst, dst_ty, src0);
            let (w2, s1_sub, imm1) = pack_w2_src0_src1(s0_reg, s0_sub, src1);
            if imm0.is_some() && imm1.is_some() {
                return Err("MATH cannot encode two 32-bit immediates".into());
            }
            let sub_flags = if src1.is_some() { 2 } else { 0 } | u8::from(imm0.is_some() || imm1.is_some());
            let w0 = pack_w0(
                opcode::MATH,
                sw,
                exec,
                pred,
                pred_inv,
                no_mask,
                saturate,
                u8::from(imm1.is_some()),
                false,
                sub_flags,
            );
            let w3 = imm0.or(imm1).unwrap_or(u32::from(s1_sub & 0x1F));
            Ok([w0, w1, w2, w3])
        }
        Inst::Mad { exec, pred, pred_inv, no_mask, saturate, dst, dst_ty, src0, src1, src2, swsb } => {
            check_grf(arch, dst)?;
            check_operand(arch, src0)?;
            check_operand(arch, src1)?;
            check_operand(arch, src2)?;
            let Operand::Reg { reg: r2, ty: ty2, mods: m2, broadcast: bc2 } = src2 else {
                return Err("MAD src2 must be a register".into());
            };
            if matches!(src0, Operand::Imm32 { .. }) || matches!(src1, Operand::Imm32 { .. }) {
                return Err("MAD operands must be registers".into());
            }
            let sw = swsb.encode(arch)?;
            let (w1, s0_reg, s0_sub, _) = pack_w1_dst_src0(0, dst, dst_ty, src0);
            let (w2, s1_sub, _) = pack_w2_src0_src1(s0_reg, s0_sub, Some(src1));
            let (s2_reg, s2_sub, s2_arf) = r2.raw_parts();
            let w3 = u32::from(s2_reg)
                | (u32::from(s2_sub & 0x1F) << 8)
                | (u32::from(ty2 as u8 & 0x0F) << 13)
                | (u32::from(s2_arf) << 17)
                | (u32::from(m2.neg) << 18)
                | (u32::from(m2.abs) << 19)
                | (u32::from(bc2) << 20)
                | (u32::from(s1_sub & 0x1F) << 21);
            let w0 = pack_w0(opcode::MAD, sw, exec, pred, pred_inv, no_mask, saturate, 0, false, 0);
            Ok([w0, w1, w2, w3])
        }
        Inst::Send { sfid, exec, pred, pred_inv, no_mask, eot, dst, src0, src1, ex_desc, desc, swsb } => {
            check_grf(arch, dst)?;
            check_grf(arch, src0)?;
            check_grf(arch, src1)?;
            let sw = swsb.encode(arch)?;
            let w0 = pack_w0(opcode::SEND, sw, exec, pred, pred_inv, no_mask, false, 0, eot, 0);
            let (dreg, dsub, darf) = dst.raw_parts();
            let (s0reg, _, s0arf) = src0.raw_parts();
            let (s1reg, _, s1arf) = src1.raw_parts();
            let w1 = u32::from(sfid as u8 & 0x0F)
                | (u32::from(dreg) << 8)
                | (u32::from(darf) << 16)
                | (u32::from(dsub & 0x1F) << 17)
                | (u32::from(s0arf) << 28);
            let w2 = u32::from(s0reg)
                | (u32::from(s1reg) << 8)
                | (u32::from(s1arf) << 16)
                | ((ex_desc & 0x7FFF) << 17);
            Ok([w0, w1, w2, desc])
        }
        Inst::Branch { op, exec, pred, pred_inv, no_mask, jip, uip, swsb } => {
            let sw = swsb.encode(arch)?;
            let w0 = pack_w0(op.opcode(), sw, exec, pred, pred_inv, no_mask, false, 0, false, 0);
            Ok([w0, 0, uip as u32, jip as u32])
        }
    }
}

fn decode_dst_src0(w1: u32, w2: u32, w3: u32, src0_is_imm: bool) -> Result<(Reg, RegType, Operand), String> {
    let dst_ty = RegType::from_code(((w1 >> 4) & 0x0F) as u8).ok_or("bad dst RegType")?;
    let dst = Reg::from_raw(((w1 >> 8) & 0xFF) as u8, ((w1 >> 17) & 0x1F) as u8, (w1 & (1 << 16)) != 0)
        .ok_or("bad dst Reg")?;
    let s0_ty = RegType::from_code(((w1 >> 24) & 0x0F) as u8).ok_or("bad src0 RegType")?;
    let src0 = if src0_is_imm {
        Operand::Imm32 { bits: w3, ty: s0_ty }
    } else {
        let reg = Reg::from_raw((w2 & 0xFF) as u8, ((w2 >> 8) & 0x1F) as u8, (w1 & (1 << 28)) != 0)
            .ok_or("bad src0 Reg")?;
        Operand::Reg {
            reg,
            ty: s0_ty,
            mods: SrcMod { neg: (w1 & (1 << 29)) != 0, abs: (w1 & (1 << 30)) != 0 },
            broadcast: (w1 & (1 << 31)) != 0,
        }
    };
    Ok((dst, dst_ty, src0))
}

fn decode_src1(w2: u32, w3: u32, src1_is_imm: bool, subreg_in_w3: bool) -> Result<Operand, String> {
    let s1_ty = RegType::from_code(((w2 >> 21) & 0x0F) as u8).ok_or("bad src1 RegType")?;
    if src1_is_imm {
        return Ok(Operand::Imm32 { bits: w3, ty: s1_ty });
    }
    let s1_sub = if subreg_in_w3 {
        (w3 & 0x1F) as u8
    } else {
        ((w2 >> 29) & 0x07) as u8
    };
    let reg = Reg::from_raw(((w2 >> 13) & 0xFF) as u8, s1_sub, (w2 & (1 << 25)) != 0)
        .ok_or("bad src1 Reg")?;
    Ok(Operand::Reg {
        reg,
        ty: s1_ty,
        mods: SrcMod { neg: (w2 & (1 << 26)) != 0, abs: (w2 & (1 << 27)) != 0 },
        broadcast: (w2 & (1 << 28)) != 0,
    })
}

/// Decode one 128-bit Intel EU/XVE instruction (`[u32; 4]`).
pub fn decode_inst(arch: IntelArch, words: [u32; 4]) -> Result<Inst, String> {
    let [w0, w1, w2, w3] = words;
    if (w0 & (1 << 29)) != 0 {
        return Err("compacted 64-bit instructions (CmptCtrl=1) are not supported".into());
    }
    let op = (w0 & 0x7F) as u8;
    let swsb = Swsb::decode(arch, ((w0 >> 8) & 0x3FF) as u16)?;
    let exec = ExecSize::from_code(((w0 >> 18) & 7) as u8).ok_or("invalid ExecSize")?;
    let pred = PredCtrl::from_code(((w0 >> 21) & 7) as u8).ok_or("invalid PredCtrl")?;
    let pred_inv = (w0 & (1 << 24)) != 0;
    let no_mask = (w0 & (1 << 25)) != 0;
    let saturate = (w0 & (1 << 26)) != 0;
    let flag_subreg = ((w0 >> 27) & 1) as u8;
    let eot = (w0 & (1 << 28)) != 0;
    let sub_flags = ((w0 >> 30) & 3) as u8;

    if op == opcode::NOP {
        return Ok(Inst::Nop { swsb });
    }
    if op == opcode::SYNC {
        let fc = SyncFc::from_code((w1 & 0x0F) as u8).ok_or("invalid SyncFc")?;
        return Ok(Inst::Sync { fc, exec, swsb });
    }
    if let Some(bop) = BranchOp::from_opcode(op) {
        return Ok(Inst::Branch {
            op: bop,
            exec,
            pred,
            pred_inv,
            no_mask,
            uip: w2 as i32,
            jip: w3 as i32,
            swsb,
        });
    }
    if op == opcode::SEND {
        let sfid = Sfid::from_code((w1 & 0x0F) as u8).ok_or("invalid SFID")?;
        let dst = Reg::from_raw(((w1 >> 8) & 0xFF) as u8, ((w1 >> 17) & 0x1F) as u8, (w1 & (1 << 16)) != 0)
            .ok_or("bad send dst")?;
        let src0 = Reg::from_raw((w2 & 0xFF) as u8, 0, (w1 & (1 << 28)) != 0).ok_or("bad send src0")?;
        let src1 = Reg::from_raw(((w2 >> 8) & 0xFF) as u8, 0, (w2 & (1 << 16)) != 0).ok_or("bad send src1")?;
        check_grf(arch, dst)?;
        check_grf(arch, src0)?;
        check_grf(arch, src1)?;
        let ex_desc = (w2 >> 17) & 0x7FFF;
        return Ok(Inst::Send {
            sfid,
            exec,
            pred,
            pred_inv,
            no_mask,
            eot,
            dst,
            src0,
            src1,
            ex_desc,
            desc: w3,
            swsb,
        });
    }
    if op == opcode::MOV {
        let (dst, dst_ty, src0) = decode_dst_src0(w1, w2, w3, (sub_flags & 1) != 0)?;
        check_grf(arch, dst)?;
        check_operand(arch, src0)?;
        return Ok(Inst::Mov { exec, pred, pred_inv, no_mask, saturate, dst, dst_ty, src0, swsb });
    }
    if op == opcode::NOT {
        let (dst, dst_ty, src0) = decode_dst_src0(w1, w2, w3, (sub_flags & 1) != 0)?;
        check_grf(arch, dst)?;
        check_operand(arch, src0)?;
        return Ok(Inst::Not { exec, pred, pred_inv, no_mask, dst, dst_ty, src0, swsb });
    }
    if let Some(a2) = Alu2Op::from_opcode(op) {
        let cond = CondMod::from_code((w1 & 0x0F) as u8).ok_or("invalid CondMod")?;
        let s0_imm = (sub_flags & 1) != 0;
        let s1_imm = (sub_flags & 2) != 0;
        let (dst, dst_ty, src0) = decode_dst_src0(w1, w2, w3, s0_imm)?;
        let src1 = decode_src1(w2, w3, s1_imm, !s0_imm && !s1_imm)?;
        check_grf(arch, dst)?;
        check_operand(arch, src0)?;
        check_operand(arch, src1)?;
        return Ok(Inst::Alu2 {
            op: a2,
            exec,
            pred,
            pred_inv,
            no_mask,
            saturate,
            cond,
            dst,
            dst_ty,
            src0,
            src1,
            swsb,
        });
    }
    if op == opcode::CMP {
        let cond = CondMod::from_code((w1 & 0x0F) as u8).ok_or("invalid CMP CondMod")?;
        let s0_imm = (sub_flags & 1) != 0;
        let s1_imm = (sub_flags & 2) != 0;
        let (dst, dst_ty, src0) = decode_dst_src0(w1, w2, w3, s0_imm)?;
        let src1 = decode_src1(w2, w3, s1_imm, !s0_imm && !s1_imm)?;
        check_grf(arch, dst)?;
        check_operand(arch, src0)?;
        check_operand(arch, src1)?;
        return Ok(Inst::Cmp {
            exec,
            pred,
            pred_inv,
            no_mask,
            cond,
            flag_subreg,
            dst,
            dst_ty,
            src0,
            src1,
            swsb,
        });
    }
    if op == opcode::MATH {
        let fc = MathFc::from_code((w1 & 0x0F) as u8).ok_or("invalid MathFc")?;
        let has_s1 = (sub_flags & 2) != 0;
        let has_imm = (sub_flags & 1) != 0;
        let s1_imm = has_imm && flag_subreg != 0;
        let s0_imm = has_imm && flag_subreg == 0;
        let (dst, dst_ty, src0) = decode_dst_src0(w1, w2, w3, s0_imm)?;
        let src1 = if has_s1 {
            Some(decode_src1(w2, w3, s1_imm, !has_imm)?)
        } else {
            None
        };
        check_grf(arch, dst)?;
        check_operand(arch, src0)?;
        if let Some(s1) = src1 {
            check_operand(arch, s1)?;
        }
        return Ok(Inst::Math {
            fc,
            exec,
            pred,
            pred_inv,
            no_mask,
            saturate,
            dst,
            dst_ty,
            src0,
            src1,
            swsb,
        });
    }
    if op == opcode::MAD {
        let (dst, dst_ty, src0) = decode_dst_src0(w1, w2, 0, false)?;
        let s1_sub = ((w3 >> 21) & 0x1F) as u8;
        let s1_ty = RegType::from_code(((w2 >> 21) & 0x0F) as u8).ok_or("bad MAD src1 ty")?;
        let s1_reg = Reg::from_raw(((w2 >> 13) & 0xFF) as u8, s1_sub, (w2 & (1 << 25)) != 0)
            .ok_or("bad MAD src1 reg")?;
        let src1 = Operand::Reg {
            reg: s1_reg,
            ty: s1_ty,
            mods: SrcMod { neg: (w2 & (1 << 26)) != 0, abs: (w2 & (1 << 27)) != 0 },
            broadcast: (w2 & (1 << 28)) != 0,
        };
        let s2_ty = RegType::from_code(((w3 >> 13) & 0x0F) as u8).ok_or("bad MAD src2 ty")?;
        let s2_reg = Reg::from_raw((w3 & 0xFF) as u8, ((w3 >> 8) & 0x1F) as u8, (w3 & (1 << 17)) != 0)
            .ok_or("bad MAD src2 reg")?;
        let src2 = Operand::Reg {
            reg: s2_reg,
            ty: s2_ty,
            mods: SrcMod { neg: (w3 & (1 << 18)) != 0, abs: (w3 & (1 << 19)) != 0 },
            broadcast: (w3 & (1 << 20)) != 0,
        };
        check_grf(arch, dst)?;
        check_operand(arch, src0)?;
        check_operand(arch, src1)?;
        check_operand(arch, src2)?;
        return Ok(Inst::Mad {
            exec,
            pred,
            pred_inv,
            no_mask,
            saturate,
            dst,
            dst_ty,
            src0,
            src1,
            src2,
            swsb,
        });
    }

    Err(format!("unknown Intel EU opcode {op:#04x}"))
}

/// Encode a slice of instructions into a flat `Vec<u32>` (4 DWORDs per 128-bit instruction).
pub fn encode_stream(arch: IntelArch, insts: &[Inst]) -> Result<Vec<u32>, String> {
    let mut out = Vec::with_capacity(insts.len() * 4);
    for inst in insts {
        out.extend_from_slice(&encode_inst(arch, inst)?);
    }
    Ok(out)
}

/// Decode a flat DWORD stream into `(byte_offset, Inst)` pairs.
pub fn decode_stream(arch: IntelArch, words: &[u32]) -> Result<Vec<(usize, Inst)>, String> {
    if words.len() % 4 != 0 {
        return Err(format!("Intel EU stream length {} dwords is not 128-bit aligned", words.len()));
    }
    let mut out = Vec::with_capacity(words.len() / 4);
    for (idx, chunk) in words.chunks_exact(4).enumerate() {
        let inst = decode_inst(arch, [chunk[0], chunk[1], chunk[2], chunk[3]])?;
        out.push((idx * 16, inst));
    }
    Ok(out)
}

fn fmt_reg(r: Reg) -> String {
    match r {
        Reg::Grf { reg, subreg } => format!("r{reg}.{subreg}"),
        Reg::Arf { reg, subreg } => {
            if reg == ArfReg::Null {
                "null".into()
            } else {
                format!("{}.{subreg}", reg.name())
            }
        }
    }
}

fn fmt_op(op: Operand) -> String {
    match op {
        Operand::Reg { reg, ty, mods, broadcast } => {
            let mut s = String::new();
            if mods.neg {
                s.push('-');
            }
            if mods.abs {
                s.push_str("(abs)");
            }
            let stride = if broadcast { "<0;1,0>" } else { "<1;1,0>" };
            let _ = write!(s, "{}{stride}:{}", fmt_reg(reg), ty.suffix());
            s
        }
        Operand::Imm32 { bits, ty } => {
            if ty == RegType::F {
                format!("{:#010x} /* {} */:f", bits, f32::from_bits(bits))
            } else {
                format!("{bits:#x}:{}", ty.suffix())
            }
        }
    }
}

fn fmt_swsb(swsb: Swsb, eot: bool) -> String {
    let mut parts = Vec::new();
    match swsb {
        Swsb::None => {}
        Swsb::RegDist(d) => parts.push(format!("@{d}")),
        Swsb::SetSbid(id) => parts.push(format!("${id}")),
        Swsb::WaitDst(id) => parts.push(format!("${id}.dst")),
        Swsb::WaitSrc(id) => parts.push(format!("${id}.src")),
        Swsb::RegDistAndWaitDst { dist, sbid } => {
            parts.push(format!("@{dist}"));
            parts.push(format!("${sbid}.dst"));
        }
    }
    if eot {
        parts.push("EOT".into());
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(" {{{}}}", parts.join(", "))
    }
}

fn fmt_pred(pred: PredCtrl, inv: bool) -> String {
    match pred {
        PredCtrl::None => String::new(),
        PredCtrl::Normal => format!("({}f0.0) ", if inv { "-" } else { "+" }),
        PredCtrl::Any4h => format!("({}f0.0.any4h) ", if inv { "-" } else { "+" }),
        PredCtrl::Any8h => format!("({}f0.0.any8h) ", if inv { "-" } else { "+" }),
        PredCtrl::Any16h => format!("({}f0.0.any16h) ", if inv { "-" } else { "+" }),
    }
}

/// Disassemble a DWORD stream of Intel Gen12 / Xe-HPG / Xe2 instructions into readable assembly.
pub fn disassemble(arch: IntelArch, words: &[u32]) -> Result<String, String> {
    let decoded = decode_stream(arch, words)?;
    let mut out = String::new();
    for (off, inst) in decoded {
        let _ = write!(out, "{off:04x}: ");
        match inst {
            Inst::Nop { swsb } => {
                let _ = writeln!(out, "nop{}", fmt_swsb(swsb, false));
            }
            Inst::Sync { fc, exec, swsb } => {
                let _ = writeln!(out, "sync.{} ({}) null{}", fc.name(), exec.lanes(), fmt_swsb(swsb, false));
            }
            Inst::Mov { exec, pred, pred_inv, no_mask, saturate, dst, dst_ty, src0, swsb } => {
                let sat = if saturate { ".sat" } else { "" };
                let mask = if no_mask { "|W" } else { "" };
                let _ = writeln!(
                    out,
                    "{}mov{sat} ({}{mask}) {}<1>:{} {}{}",
                    fmt_pred(pred, pred_inv),
                    exec.lanes(),
                    fmt_reg(dst),
                    dst_ty.suffix(),
                    fmt_op(src0),
                    fmt_swsb(swsb, false)
                );
            }
            Inst::Not { exec, pred, pred_inv, no_mask, dst, dst_ty, src0, swsb } => {
                let mask = if no_mask { "|W" } else { "" };
                let _ = writeln!(
                    out,
                    "{}not ({}{mask}) {}<1>:{} {}{}",
                    fmt_pred(pred, pred_inv),
                    exec.lanes(),
                    fmt_reg(dst),
                    dst_ty.suffix(),
                    fmt_op(src0),
                    fmt_swsb(swsb, false)
                );
            }
            Inst::Alu2 {
                op,
                exec,
                pred,
                pred_inv,
                no_mask,
                saturate,
                cond,
                dst,
                dst_ty,
                src0,
                src1,
                swsb,
            } => {
                let sat = if saturate { ".sat" } else { "" };
                let mask = if no_mask { "|W" } else { "" };
                let _ = writeln!(
                    out,
                    "{}{}{sat}{} ({}{mask}) {}<1>:{} {} {}{}",
                    fmt_pred(pred, pred_inv),
                    op.name(),
                    cond.suffix(),
                    exec.lanes(),
                    fmt_reg(dst),
                    dst_ty.suffix(),
                    fmt_op(src0),
                    fmt_op(src1),
                    fmt_swsb(swsb, false)
                );
            }
            Inst::Mad { exec, pred, pred_inv, no_mask, saturate, dst, dst_ty, src0, src1, src2, swsb } => {
                let sat = if saturate { ".sat" } else { "" };
                let mask = if no_mask { "|W" } else { "" };
                let _ = writeln!(
                    out,
                    "{}mad{sat} ({}{mask}) {}<1>:{} {} {} {}{}",
                    fmt_pred(pred, pred_inv),
                    exec.lanes(),
                    fmt_reg(dst),
                    dst_ty.suffix(),
                    fmt_op(src0),
                    fmt_op(src1),
                    fmt_op(src2),
                    fmt_swsb(swsb, false)
                );
            }
            Inst::Cmp { exec, pred, pred_inv, no_mask, cond, flag_subreg, dst, dst_ty, src0, src1, swsb } => {
                let mask = if no_mask { "|W" } else { "" };
                let _ = writeln!(
                    out,
                    "{}cmp{} (f0.{flag_subreg}) ({}{mask}) {}<1>:{} {} {}{}",
                    fmt_pred(pred, pred_inv),
                    cond.suffix(),
                    exec.lanes(),
                    fmt_reg(dst),
                    dst_ty.suffix(),
                    fmt_op(src0),
                    fmt_op(src1),
                    fmt_swsb(swsb, false)
                );
            }
            Inst::Math { fc, exec, pred, pred_inv, no_mask, saturate, dst, dst_ty, src0, src1, swsb } => {
                let sat = if saturate { ".sat" } else { "" };
                let mask = if no_mask { "|W" } else { "" };
                let s1 = src1.map(|o| format!(" {}", fmt_op(o))).unwrap_or_default();
                let _ = writeln!(
                    out,
                    "{}math.{}{sat} ({}{mask}) {}<1>:{} {}{s1}{}",
                    fmt_pred(pred, pred_inv),
                    fc.name(),
                    exec.lanes(),
                    fmt_reg(dst),
                    dst_ty.suffix(),
                    fmt_op(src0),
                    fmt_swsb(swsb, false)
                );
            }
            Inst::Send { sfid, exec, pred, pred_inv, no_mask, eot, dst, src0, src1, ex_desc, desc, swsb } => {
                let mask = if no_mask { "|W" } else { "" };
                let _ = writeln!(
                    out,
                    "{}send.{} ({}{mask}) {} {} {} {ex_desc:#x} {desc:#010x}{}",
                    fmt_pred(pred, pred_inv),
                    sfid.name(),
                    exec.lanes(),
                    fmt_reg(dst),
                    fmt_reg(src0),
                    fmt_reg(src1),
                    fmt_swsb(swsb, eot)
                );
            }
            Inst::Branch { op, exec, pred, pred_inv, no_mask, jip, uip, swsb } => {
                let mask = if no_mask { "|W" } else { "" };
                let _ = writeln!(
                    out,
                    "{}{} ({}{mask}) jip={jip} uip={uip}{}",
                    fmt_pred(pred, pred_inv),
                    op.name(),
                    exec.lanes(),
                    fmt_swsb(swsb, false)
                );
            }
        }
    }
    Ok(out)
}
