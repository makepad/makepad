//! Clean-room AMD GCN5 (`GFX9`), RDNA2 (`GFX10.3`), and RDNA3 (`GFX11`) binary instruction
//! encoder and disassembler.
//!
//! Reference: `os/makepad_os/docs/hw/amd/rdna-gcn-isa.md` (`amd.rdna-gcn-isa r1`).

use makepad_os_amd::pci::AmdGpuFamily;

/// Target AMD shader ISA generation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AmdArch {
    /// GCN5 / Vega APUs (Raven/Picasso/Renoir/Cezanne), Wave64, 32-bit VINTRP.
    Gfx9Vega,
    /// RDNA2 (Van Gogh/Rembrandt/Mendocino/Raphael/Navi 2x), Wave32, 32-bit VINTRP.
    Gfx10_3Rdna2,
    /// RDNA3 & RDNA3.5 (Phoenix/Hawk Point/Strix Point/Navi 3x), Wave32, 64-bit VINTERP.
    Gfx11Rdna3,
}

impl AmdArch {
    /// Map hardware driver [`AmdGpuFamily`] to compiler [`AmdArch`].
    pub const fn from_family(f: AmdGpuFamily) -> Self {
        match f {
            AmdGpuFamily::Gfx9Vega => Self::Gfx9Vega,
            AmdGpuFamily::Gfx10_3Rdna2 => Self::Gfx10_3Rdna2,
            AmdGpuFamily::Gfx11Rdna3 | AmdGpuFamily::Gfx11_5Rdna3_5 | AmdGpuFamily::Gfx12Rdna4 => {
                Self::Gfx11Rdna3
            }
        }
    }

    pub const fn arch_code(self) -> u16 {
        match self {
            Self::Gfx9Vega => 0x0900,
            Self::Gfx10_3Rdna2 => 0x1030,
            Self::Gfx11Rdna3 => 0x1100,
        }
    }

    pub const fn from_arch_code(code: u16) -> Option<Self> {
        match code {
            0x0900 => Some(Self::Gfx9Vega),
            0x1030 => Some(Self::Gfx10_3Rdna2),
            0x1100 | 0x1150 => Some(Self::Gfx11Rdna3),
            _ => None,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Gfx9Vega => "gfx9",
            Self::Gfx10_3Rdna2 => "gfx10.3",
            Self::Gfx11Rdna3 => "gfx11",
        }
    }

    pub const fn wave_size(self) -> u8 {
        match self {
            Self::Gfx9Vega => 64,
            Self::Gfx10_3Rdna2 | Self::Gfx11Rdna3 => 32,
        }
    }

    /// VGPR allocation granule in `SPI_SHADER_PGM_RSRC1` (`4` for Wave64, `8` for Wave32).
    pub const fn vgpr_granule(self) -> u16 {
        match self {
            Self::Gfx9Vega => 4,
            Self::Gfx10_3Rdna2 | Self::Gfx11Rdna3 => 8,
        }
    }

    /// SGPR allocation granule in `SPI_SHADER_PGM_RSRC1` (`8`).
    pub const fn sgpr_granule(self) -> u16 {
        8
    }

    /// Compute `SPI_SHADER_PGM_RSRC1` / `COMPUTE_PGM_RSRC1` from allocated register counts.
    pub const fn compute_rsrc1(self, vgpr_count: u16, sgpr_count: u16) -> u32 {
        let vg = self.vgpr_granule();
        let sg = self.sgpr_granule();
        let vc = if vgpr_count == 0 { 1 } else { vgpr_count };
        let sc = if sgpr_count == 0 { 1 } else { sgpr_count };
        let v_blocks = vc.div_ceil(vg).saturating_sub(1) as u32;
        let s_blocks = sc.div_ceil(sg).saturating_sub(1) as u32;
        let float_mode = 0xC0u32 << 12; // IEEE round-to-nearest-even
        let dx10_clamp = 1u32 << 21;
        let sgpr_field = match self {
            // GFX10/11 ignore SGPRS field in RSRC1 (always allocate fixed pool), keep 0 or encoded safely.
            Self::Gfx9Vega => (s_blocks & 0xF) << 6,
            Self::Gfx10_3Rdna2 | Self::Gfx11Rdna3 => (s_blocks & 0xF) << 6,
        };
        (v_blocks & 0x3F) | sgpr_field | float_mode | dx10_clamp
    }

    /// Compute `SPI_SHADER_PGM_RSRC2` / `COMPUTE_PGM_RSRC2`.
    pub const fn compute_rsrc2(self, user_sgprs: u8, lds_blocks: u16, is_compute: bool) -> u32 {
        if is_compute {
            // COMPUTE_PGM_RSRC2: USER_SGPR[5:1], TGID_X_EN(7), TGID_Y_EN(8), TGID_Z_EN(9), LDS_SIZE[23:15]
            let u = (user_sgprs as u32 & 0x1F) << 1;
            let tgid = (1 << 7) | (1 << 8) | (1 << 9);
            let tidig_comp_cnt = 2u32 << 11; // X, Y, Z local IDs in v0, v1, v2
            let lds = (lds_blocks as u32 & 0x1FF) << 15;
            u | tgid | tidig_comp_cnt | lds
        } else {
            // SPI_SHADER_PGM_RSRC2: USER_SGPR[5:1], EXTRA_LDS_SIZE[20:13]
            let u = (user_sgprs as u32 & 0x1F) << 1;
            let lds = (lds_blocks as u32 & 0xFF) << 13;
            u | lds
        }
    }

    /// Hardware register code for `M0` (`124` on GFX9/10.3, `125` on GFX11).
    pub const fn m0_code(self) -> u8 {
        match self {
            Self::Gfx9Vega | Self::Gfx10_3Rdna2 => 124,
            Self::Gfx11Rdna3 => 125,
        }
    }
}

/// Hardware special scalar operand codes (`0..=127`).
pub mod sreg {
    pub const VCC_LO: u8 = 106;
    pub const VCC_HI: u8 = 107;
    pub const EXEC_LO: u8 = 126;
    pub const EXEC_HI: u8 = 127;
}

/// DPP16 quad-permute control constants for `dFdx` and `dFdy` screen-space derivatives.
pub mod dpp {
    /// Quad-permute `[1, 0, 3, 2]` (swap horizontal X neighbors inside each 2x2 pixel quad).
    pub const QUAD_PERM_DFDX: u16 = 0x00B1;
    /// Quad-permute `[2, 3, 0, 1]` (swap vertical Y neighbors inside each 2x2 pixel quad).
    pub const QUAD_PERM_DFDY: u16 = 0x004E;
}

/// Inline floating-point constant codes (`240..=248`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InlineF32 {
    Half = 240,
    NegHalf = 241,
    One = 242,
    NegOne = 243,
    Two = 244,
    NegTwo = 245,
    Four = 246,
    NegFour = 247,
    Inv2Pi = 248,
}

impl InlineF32 {
    pub fn from_bits(bits: u32) -> Option<Self> {
        match bits {
            0x3F00_0000 => Some(Self::Half),
            0xBF00_0000 => Some(Self::NegHalf),
            0x3F80_0000 => Some(Self::One),
            0xBF80_0000 => Some(Self::NegOne),
            0x4000_0000 => Some(Self::Two),
            0xC000_0000 => Some(Self::NegTwo),
            0x4080_0000 => Some(Self::Four),
            0xC080_0000 => Some(Self::NegFour),
            0x3E22_F983 => Some(Self::Inv2Pi),
            _ => None,
        }
    }

    pub fn from_code(c: u16) -> Option<Self> {
        match c {
            240 => Some(Self::Half),
            241 => Some(Self::NegHalf),
            242 => Some(Self::One),
            243 => Some(Self::NegOne),
            244 => Some(Self::Two),
            245 => Some(Self::NegTwo),
            246 => Some(Self::Four),
            247 => Some(Self::NegFour),
            248 => Some(Self::Inv2Pi),
            _ => None,
        }
    }
}

/// General source operand for scalar or vector AMD ISA instructions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Src {
    Sgpr(u8),
    Vgpr(u8),
    /// Inline integer constant (`-16..=64`).
    InlineInt(i8),
    InlineFloat(InlineF32),
    Literal(u32),
    VccLo,
    ExecLo,
    M0,
    /// DPP16 cross-lane vector source `(vreg, dpp_ctrl)` (encodes as `src0 = 250` + 32-bit DPP word).
    Dpp16(u8, u16),
}

impl Src {
    /// Choose the most compact encoding for a 32-bit constant (inline int/float or 32-bit literal).
    pub fn const_bits(bits: u32) -> Self {
        let i = bits as i32;
        if (0..=64).contains(&i) {
            return Self::InlineInt(i as i8);
        }
        if (-16..=-1).contains(&i) {
            return Self::InlineInt(i as i8);
        }
        if let Some(f) = InlineF32::from_bits(bits) {
            return Self::InlineFloat(f);
        }
        Self::Literal(bits)
    }

    /// Encode into a 9-bit `src` field (`0..=511`) plus optional extra 32-bit extension word.
    pub fn encode9(self, arch: AmdArch) -> (u16, Option<u32>) {
        match self {
            Self::Sgpr(s) => (u16::from(s.min(105)), None),
            Self::Vgpr(v) => (256 + u16::from(v), None),
            Self::InlineInt(n) if (0..=64).contains(&n) => (128 + n as u16, None),
            Self::InlineInt(n) if (-16..=-1).contains(&n) => (192 + (-n) as u16, None),
            Self::InlineInt(n) => (255, Some(i32::from(n) as u32)),
            Self::InlineFloat(f) => (f as u16, None),
            Self::Literal(bits) => (255, Some(bits)),
            Self::VccLo => (u16::from(sreg::VCC_LO), None),
            Self::ExecLo => (u16::from(sreg::EXEC_LO), None),
            Self::M0 => (u16::from(arch.m0_code()), None),
            Self::Dpp16(vreg, ctrl) => {
                // DPP16 word: src0[7:0]=vreg, dpp_ctrl[16:8]=ctrl, bound_ctrl[19]=1, bank_mask=0xF[27:24], row_mask=0xF[31:28]
                let dpp_word = u32::from(vreg)
                    | (u32::from(ctrl & 0x1FF) << 8)
                    | (1u32 << 19)
                    | (0xFu32 << 24)
                    | (0xFu32 << 28);
                (250, Some(dpp_word))
            }
        }
    }

    /// Decode a 9-bit `src` field (consuming an extra word from `words[*pc]` when `code == 255` or `250`).
    pub fn decode9(arch: AmdArch, code: u16, words: &[u32], pc: &mut usize) -> Result<Self, String> {
        let m0 = u16::from(arch.m0_code());
        match code {
            0..=105 => Ok(Self::Sgpr(code as u8)),
            106 => Ok(Self::VccLo),
            126 => Ok(Self::ExecLo),
            c if c == m0 => Ok(Self::M0),
            128..=192 => Ok(Self::InlineInt((code - 128) as i8)),
            193..=208 => Ok(Self::InlineInt(-((code - 192) as i8))),
            240..=248 => Ok(Self::InlineFloat(InlineF32::from_code(code).unwrap())),
            250 => {
                let dpp = *words.get(*pc).ok_or("truncated DPP16 word")?;
                *pc += 1;
                let vreg = (dpp & 0xFF) as u8;
                let ctrl = ((dpp >> 8) & 0x1FF) as u16;
                Ok(Self::Dpp16(vreg, ctrl))
            }
            255 => {
                let lit = *words.get(*pc).ok_or("truncated 32-bit literal")?;
                *pc += 1;
                Ok(Self::Literal(lit))
            }
            256..=511 => Ok(Self::Vgpr((code - 256) as u8)),
            other => Err(format!("unsupported AMD src operand code {other}")),
        }
    }
}

/// Pack `(vmcnt, expcnt, lgkmcnt)` into the architecture-specific `S_WAITCNT` 16-bit immediate.
pub const fn pack_waitcnt(arch: AmdArch, vmcnt: u8, expcnt: u8, lgkmcnt: u8) -> i16 {
    let raw: u16 = match arch {
        AmdArch::Gfx9Vega => {
            let vm_lo = (vmcnt & 0xF) as u16;
            let vm_hi = ((vmcnt >> 4) & 0x3) as u16;
            let exp = (expcnt & 0x7) as u16;
            let lgkm = (lgkmcnt & 0xF) as u16;
            vm_lo | (exp << 4) | (lgkm << 8) | (vm_hi << 14)
        }
        AmdArch::Gfx10_3Rdna2 => {
            let vm_lo = (vmcnt & 0xF) as u16;
            let vm_hi = ((vmcnt >> 4) & 0x3) as u16;
            let exp = (expcnt & 0x7) as u16;
            let lgkm = (lgkmcnt & 0x3F) as u16;
            vm_lo | (exp << 4) | (lgkm << 8) | (vm_hi << 14)
        }
        AmdArch::Gfx11Rdna3 => {
            // GFX11 S_WAITCNT: expcnt[2:0] | lgkmcnt[9:4] | vmcnt[15:10]
            let exp = (expcnt & 0x7) as u16;
            let lgkm = (lgkmcnt & 0x3F) as u16;
            let vm = (vmcnt & 0x3F) as u16;
            exp | (lgkm << 4) | (vm << 10)
        }
    };
    raw as i16
}

/// Unpack a `S_WAITCNT` 16-bit immediate into `(vmcnt, expcnt, lgkmcnt)`.
pub const fn unpack_waitcnt(arch: AmdArch, imm: i16) -> (u8, u8, u8) {
    let raw = imm as u16;
    match arch {
        AmdArch::Gfx9Vega => {
            let vm = ((raw & 0xF) | (((raw >> 14) & 0x3) << 4)) as u8;
            let exp = ((raw >> 4) & 0x7) as u8;
            let lgkm = ((raw >> 8) & 0xF) as u8;
            (vm, exp, lgkm)
        }
        AmdArch::Gfx10_3Rdna2 => {
            let vm = ((raw & 0xF) | (((raw >> 14) & 0x3) << 4)) as u8;
            let exp = ((raw >> 4) & 0x7) as u8;
            let lgkm = ((raw >> 8) & 0x3F) as u8;
            (vm, exp, lgkm)
        }
        AmdArch::Gfx11Rdna3 => {
            let exp = (raw & 0x7) as u8;
            let lgkm = ((raw >> 4) & 0x3F) as u8;
            let vm = ((raw >> 10) & 0x3F) as u8;
            (vm, exp, lgkm)
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sop1Op {
    MovB32,
    MovB64,
    NotB32,
    WqmB32,
    WqmB64,
    AndSaveExecB32,
    AndSaveExecB64,
    OrSaveExecB32,
    OrSaveExecB64,
    AndN2SaveExecB32,
    AndN2SaveExecB64,
}

impl Sop1Op {
    pub fn opcode(self, arch: AmdArch) -> u8 {
        match (arch, self) {
            (AmdArch::Gfx9Vega, Self::MovB32) => 0x00,
            (AmdArch::Gfx9Vega, Self::MovB64) => 0x01,
            (AmdArch::Gfx9Vega, Self::NotB32) => 0x04,
            (AmdArch::Gfx9Vega, Self::WqmB32 | Self::WqmB64) => 0x0C,
            (AmdArch::Gfx9Vega, Self::AndSaveExecB32 | Self::AndSaveExecB64) => 0x20,
            (AmdArch::Gfx9Vega, Self::OrSaveExecB32 | Self::OrSaveExecB64) => 0x21,
            (AmdArch::Gfx9Vega, Self::AndN2SaveExecB32 | Self::AndN2SaveExecB64) => 0x23,

            (AmdArch::Gfx10_3Rdna2, Self::MovB32) => 0x03,
            (AmdArch::Gfx10_3Rdna2, Self::MovB64) => 0x04,
            (AmdArch::Gfx10_3Rdna2, Self::NotB32) => 0x07,
            (AmdArch::Gfx10_3Rdna2, Self::WqmB32) => 0x1D,
            (AmdArch::Gfx10_3Rdna2, Self::WqmB64) => 0x0F,
            (AmdArch::Gfx10_3Rdna2, Self::AndSaveExecB32) => 0x3C,
            (AmdArch::Gfx10_3Rdna2, Self::AndSaveExecB64) => 0x24,
            (AmdArch::Gfx10_3Rdna2, Self::OrSaveExecB32) => 0x3D,
            (AmdArch::Gfx10_3Rdna2, Self::OrSaveExecB64) => 0x25,
            (AmdArch::Gfx10_3Rdna2, Self::AndN2SaveExecB32) => 0x3F,
            (AmdArch::Gfx10_3Rdna2, Self::AndN2SaveExecB64) => 0x27,

            (AmdArch::Gfx11Rdna3, Self::MovB32) => 0x00,
            (AmdArch::Gfx11Rdna3, Self::MovB64) => 0x01,
            (AmdArch::Gfx11Rdna3, Self::NotB32) => 0x1E,
            (AmdArch::Gfx11Rdna3, Self::WqmB32) => 0x1C,
            (AmdArch::Gfx11Rdna3, Self::WqmB64) => 0x1D,
            (AmdArch::Gfx11Rdna3, Self::AndSaveExecB32) => 0x20,
            (AmdArch::Gfx11Rdna3, Self::AndSaveExecB64) => 0x21,
            (AmdArch::Gfx11Rdna3, Self::OrSaveExecB32) => 0x22,
            (AmdArch::Gfx11Rdna3, Self::OrSaveExecB64) => 0x23,
            (AmdArch::Gfx11Rdna3, Self::AndN2SaveExecB32) => 0x26,
            (AmdArch::Gfx11Rdna3, Self::AndN2SaveExecB64) => 0x27,
        }
    }

    pub fn from_opcode(arch: AmdArch, op: u8) -> Option<Self> {
        let all = if arch == AmdArch::Gfx9Vega {
            [
                Self::MovB32, Self::MovB64, Self::NotB32, Self::WqmB64, Self::WqmB32,
                Self::AndSaveExecB64, Self::AndSaveExecB32, Self::OrSaveExecB64, Self::OrSaveExecB32,
                Self::AndN2SaveExecB64, Self::AndN2SaveExecB32,
            ]
        } else {
            [
                Self::MovB32, Self::MovB64, Self::NotB32, Self::WqmB32, Self::WqmB64,
                Self::AndSaveExecB32, Self::AndSaveExecB64, Self::OrSaveExecB32, Self::OrSaveExecB64,
                Self::AndN2SaveExecB32, Self::AndN2SaveExecB64,
            ]
        };
        all.into_iter().find(|k| k.opcode(arch) == op)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sop2Op {
    AddU32,
    SubU32,
    AddI32,
    SubI32,
    AndB32,
    AndB64,
    OrB32,
    OrB64,
    XorB32,
    AndN2B32,
    AndN2B64,
    LshlB32,
    LshrB32,
    AshrI32,
    MulI32,
    CselectB32,
}

impl Sop2Op {
    pub fn opcode(self, arch: AmdArch) -> u8 {
        match (arch, self) {
            (_, Self::AddU32) => 0x00,
            (_, Self::SubU32) => 0x01,
            (_, Self::AddI32) => 0x02,
            (_, Self::SubI32) => 0x03,
            (AmdArch::Gfx11Rdna3, Self::CselectB32) => 0x0A,
            (_, Self::CselectB32) => 0x0A,
            (AmdArch::Gfx11Rdna3, Self::AndB32) => 0x16,
            (AmdArch::Gfx11Rdna3, Self::AndB64) => 0x17,
            (AmdArch::Gfx11Rdna3, Self::OrB32) => 0x18,
            (AmdArch::Gfx11Rdna3, Self::OrB64) => 0x19,
            (AmdArch::Gfx11Rdna3, Self::XorB32) => 0x1A,
            (AmdArch::Gfx11Rdna3, Self::AndN2B32) => 0x1C,
            (AmdArch::Gfx11Rdna3, Self::AndN2B64) => 0x1D,
            (AmdArch::Gfx11Rdna3, Self::LshlB32) => 0x24,
            (AmdArch::Gfx11Rdna3, Self::LshrB32) => 0x26,
            (AmdArch::Gfx11Rdna3, Self::AshrI32) => 0x28,
            (AmdArch::Gfx11Rdna3, Self::MulI32) => 0x2C,
            (_, Self::AndB32) => 0x0E,
            (_, Self::AndB64) => 0x0F,
            (_, Self::OrB32) => 0x10,
            (_, Self::OrB64) => 0x11,
            (_, Self::XorB32) => 0x12,
            (_, Self::AndN2B32) => 0x14,
            (_, Self::AndN2B64) => 0x15,
            (_, Self::LshlB32) => 0x1E,
            (_, Self::LshrB32) => 0x20,
            (_, Self::AshrI32) => 0x22,
            (_, Self::MulI32) => 0x26,
        }
    }

    pub fn from_opcode(arch: AmdArch, op: u8) -> Option<Self> {
        let all = [
            Self::AddU32, Self::SubU32, Self::AddI32, Self::SubI32, Self::AndB32, Self::AndB64,
            Self::OrB32, Self::OrB64, Self::XorB32, Self::AndN2B32, Self::AndN2B64, Self::LshlB32,
            Self::LshrB32, Self::AshrI32, Self::MulI32, Self::CselectB32,
        ];
        all.into_iter().find(|k| k.opcode(arch) == op)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SopcOp {
    CmpEqI32 = 0,
    CmpLgI32 = 1,
    CmpGtI32 = 2,
    CmpGeI32 = 3,
    CmpLtI32 = 4,
    CmpLeI32 = 5,
    CmpEqU32 = 6,
    CmpLgU32 = 7,
}

impl SopcOp {
    pub fn from_opcode(op: u8) -> Option<Self> {
        match op {
            0 => Some(Self::CmpEqI32),
            1 => Some(Self::CmpLgI32),
            2 => Some(Self::CmpGtI32),
            3 => Some(Self::CmpGeI32),
            4 => Some(Self::CmpLtI32),
            5 => Some(Self::CmpLeI32),
            6 => Some(Self::CmpEqU32),
            7 => Some(Self::CmpLgU32),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SopkOp {
    MovkI32,
    AddkI32,
}

impl SopkOp {
    pub fn opcode(self, arch: AmdArch) -> u8 {
        match (arch, self) {
            (_, Self::MovkI32) => 0x00,
            (AmdArch::Gfx11Rdna3, Self::AddkI32) => 0x0E,
            (_, Self::AddkI32) => 0x0F,
        }
    }

    pub fn from_opcode(arch: AmdArch, op: u8) -> Option<Self> {
        [Self::MovkI32, Self::AddkI32].into_iter().find(|k| k.opcode(arch) == op)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SoppOp {
    Nop,
    Endpgm,
    Branch,
    CbranchScc0,
    CbranchScc1,
    CbranchVccz,
    CbranchVccnz,
    CbranchExecz,
    CbranchExecnz,
    Barrier,
    Waitcnt,
    Sendmsg,
}

impl SoppOp {
    pub fn opcode(self, arch: AmdArch) -> u8 {
        match (arch, self) {
            (_, Self::Nop) => 0x00,
            (AmdArch::Gfx11Rdna3, Self::Endpgm) => 0x30,
            (AmdArch::Gfx11Rdna3, Self::Branch) => 0x20,
            (AmdArch::Gfx11Rdna3, Self::CbranchScc0) => 0x21,
            (AmdArch::Gfx11Rdna3, Self::CbranchScc1) => 0x22,
            (AmdArch::Gfx11Rdna3, Self::CbranchVccz) => 0x23,
            (AmdArch::Gfx11Rdna3, Self::CbranchVccnz) => 0x24,
            (AmdArch::Gfx11Rdna3, Self::CbranchExecz) => 0x25,
            (AmdArch::Gfx11Rdna3, Self::CbranchExecnz) => 0x26,
            (AmdArch::Gfx11Rdna3, Self::Barrier) => 0x3D,
            (AmdArch::Gfx11Rdna3, Self::Waitcnt) => 0x09,
            (AmdArch::Gfx11Rdna3, Self::Sendmsg) => 0x36,
            (_, Self::Endpgm) => 0x01,
            (_, Self::Branch) => 0x02,
            (_, Self::CbranchScc0) => 0x04,
            (_, Self::CbranchScc1) => 0x05,
            (_, Self::CbranchVccz) => 0x06,
            (_, Self::CbranchVccnz) => 0x07,
            (_, Self::CbranchExecz) => 0x08,
            (_, Self::CbranchExecnz) => 0x09,
            (_, Self::Barrier) => 0x0A,
            (_, Self::Waitcnt) => 0x0C,
            (_, Self::Sendmsg) => 0x10,
        }
    }

    pub fn from_opcode(arch: AmdArch, op: u8) -> Option<Self> {
        let all = [
            Self::Nop, Self::Endpgm, Self::Branch, Self::CbranchScc0, Self::CbranchScc1,
            Self::CbranchVccz, Self::CbranchVccnz, Self::CbranchExecz, Self::CbranchExecnz,
            Self::Barrier, Self::Waitcnt, Self::Sendmsg,
        ];
        all.into_iter().find(|k| k.opcode(arch) == op)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Vop1Op {
    Nop,
    MovB32,
    CvtF32I32,
    CvtF32U32,
    CvtU32F32,
    CvtI32F32,
    CvtF16F32,
    CvtF32F16,
    FractF32,
    TruncF32,
    CeilF32,
    RndneF32,
    FloorF32,
    ExpF32,
    LogF32,
    RcpF32,
    RsqF32,
    SqrtF32,
    SinF32,
    CosF32,
    NotB32,
}

impl Vop1Op {
    pub fn opcode(self, arch: AmdArch) -> u8 {
        match (arch, self) {
            (_, Self::Nop) => 0x00,
            (_, Self::MovB32) => 0x01,
            (_, Self::CvtF32I32) => 0x05,
            (_, Self::CvtF32U32) => 0x06,
            (_, Self::CvtU32F32) => 0x07,
            (_, Self::CvtI32F32) => 0x08,
            (_, Self::CvtF16F32) => 0x0A,
            (_, Self::CvtF32F16) => 0x0B,
            (AmdArch::Gfx9Vega, Self::FractF32) => 0x1B,
            (AmdArch::Gfx9Vega, Self::TruncF32) => 0x1C,
            (AmdArch::Gfx9Vega, Self::CeilF32) => 0x1D,
            (AmdArch::Gfx9Vega, Self::RndneF32) => 0x1E,
            (AmdArch::Gfx9Vega, Self::FloorF32) => 0x1F,
            (AmdArch::Gfx9Vega, Self::ExpF32) => 0x20,
            (AmdArch::Gfx9Vega, Self::LogF32) => 0x21,
            (AmdArch::Gfx9Vega, Self::RcpF32) => 0x22,
            (AmdArch::Gfx9Vega, Self::RsqF32) => 0x24,
            (AmdArch::Gfx9Vega, Self::SqrtF32) => 0x27,
            (AmdArch::Gfx9Vega, Self::SinF32) => 0x29,
            (AmdArch::Gfx9Vega, Self::CosF32) => 0x2A,
            (AmdArch::Gfx9Vega, Self::NotB32) => 0x2B,
            (_, Self::FractF32) => 0x20,
            (_, Self::TruncF32) => 0x21,
            (_, Self::CeilF32) => 0x22,
            (_, Self::RndneF32) => 0x23,
            (_, Self::FloorF32) => 0x24,
            (_, Self::ExpF32) => 0x25,
            (_, Self::LogF32) => 0x27,
            (_, Self::RcpF32) => 0x2A,
            (_, Self::RsqF32) => 0x2E,
            (_, Self::SqrtF32) => 0x33,
            (_, Self::SinF32) => 0x35,
            (_, Self::CosF32) => 0x36,
            (_, Self::NotB32) => 0x37,
        }
    }

    pub fn from_opcode(arch: AmdArch, op: u8) -> Option<Self> {
        let all = [
            Self::Nop, Self::MovB32, Self::CvtF32I32, Self::CvtF32U32, Self::CvtU32F32,
            Self::CvtI32F32, Self::CvtF16F32, Self::CvtF32F16, Self::FractF32, Self::TruncF32,
            Self::CeilF32, Self::RndneF32, Self::FloorF32, Self::ExpF32, Self::LogF32,
            Self::RcpF32, Self::RsqF32, Self::SqrtF32, Self::SinF32, Self::CosF32, Self::NotB32,
        ];
        all.into_iter().find(|k| k.opcode(arch) == op)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Vop2Op {
    CndmaskB32,
    AddF32,
    SubF32,
    SubrevF32,
    MulF32,
    MinF32,
    MaxF32,
    MinI32,
    MaxI32,
    MinU32,
    MaxU32,
    LshrrevB32,
    AshrrevI32,
    LshlrevB32,
    AndB32,
    OrB32,
    XorB32,
    FmacF32,
    AddU32,
    SubU32,
}

impl Vop2Op {
    pub fn opcode(self, arch: AmdArch) -> u8 {
        match (arch, self) {
            (AmdArch::Gfx9Vega, Self::CndmaskB32) => 0x00,
            (AmdArch::Gfx9Vega, Self::AddF32) => 0x01,
            (AmdArch::Gfx9Vega, Self::SubF32) => 0x02,
            (AmdArch::Gfx9Vega, Self::SubrevF32) => 0x03,
            (AmdArch::Gfx9Vega, Self::MulF32) => 0x05,
            (AmdArch::Gfx9Vega, Self::MinF32) => 0x0A,
            (AmdArch::Gfx9Vega, Self::MaxF32) => 0x0B,
            (AmdArch::Gfx9Vega, Self::MinI32) => 0x0C,
            (AmdArch::Gfx9Vega, Self::MaxI32) => 0x0D,
            (AmdArch::Gfx9Vega, Self::MinU32) => 0x0E,
            (AmdArch::Gfx9Vega, Self::MaxU32) => 0x0F,
            (AmdArch::Gfx9Vega, Self::LshrrevB32) => 0x10,
            (AmdArch::Gfx9Vega, Self::AshrrevI32) => 0x11,
            (AmdArch::Gfx9Vega, Self::LshlrevB32) => 0x12,
            (AmdArch::Gfx9Vega, Self::AndB32) => 0x13,
            (AmdArch::Gfx9Vega, Self::OrB32) => 0x14,
            (AmdArch::Gfx9Vega, Self::XorB32) => 0x15,
            (AmdArch::Gfx9Vega, Self::FmacF32) => 0x16,
            (AmdArch::Gfx9Vega, Self::AddU32) => 0x34,
            (AmdArch::Gfx9Vega, Self::SubU32) => 0x35,

            (AmdArch::Gfx10_3Rdna2, Self::CndmaskB32) => 0x01,
            (AmdArch::Gfx10_3Rdna2, Self::AddF32) => 0x03,
            (AmdArch::Gfx10_3Rdna2, Self::SubF32) => 0x04,
            (AmdArch::Gfx10_3Rdna2, Self::SubrevF32) => 0x05,
            (AmdArch::Gfx10_3Rdna2, Self::MulF32) => 0x08,
            (AmdArch::Gfx10_3Rdna2, Self::MinF32) => 0x0F,
            (AmdArch::Gfx10_3Rdna2, Self::MaxF32) => 0x10,
            (AmdArch::Gfx10_3Rdna2, Self::MinI32) => 0x11,
            (AmdArch::Gfx10_3Rdna2, Self::MaxI32) => 0x12,
            (AmdArch::Gfx10_3Rdna2, Self::MinU32) => 0x13,
            (AmdArch::Gfx10_3Rdna2, Self::MaxU32) => 0x14,
            (AmdArch::Gfx10_3Rdna2, Self::LshrrevB32) => 0x16,
            (AmdArch::Gfx10_3Rdna2, Self::AshrrevI32) => 0x17,
            (AmdArch::Gfx10_3Rdna2, Self::LshlrevB32) => 0x18,
            (AmdArch::Gfx10_3Rdna2, Self::AndB32) => 0x19,
            (AmdArch::Gfx10_3Rdna2, Self::OrB32) => 0x1A,
            (AmdArch::Gfx10_3Rdna2, Self::XorB32) => 0x1B,
            (AmdArch::Gfx10_3Rdna2, Self::AddU32) => 0x25,
            (AmdArch::Gfx10_3Rdna2, Self::SubU32) => 0x26,
            (AmdArch::Gfx10_3Rdna2, Self::FmacF32) => 0x2B,

            (AmdArch::Gfx11Rdna3, Self::CndmaskB32) => 0x01,
            (AmdArch::Gfx11Rdna3, Self::AddF32) => 0x03,
            (AmdArch::Gfx11Rdna3, Self::SubF32) => 0x04,
            (AmdArch::Gfx11Rdna3, Self::SubrevF32) => 0x05,
            (AmdArch::Gfx11Rdna3, Self::MulF32) => 0x08,
            (AmdArch::Gfx11Rdna3, Self::MinF32) => 0x0F,
            (AmdArch::Gfx11Rdna3, Self::MaxF32) => 0x10,
            (AmdArch::Gfx11Rdna3, Self::MinI32) => 0x11,
            (AmdArch::Gfx11Rdna3, Self::MaxI32) => 0x12,
            (AmdArch::Gfx11Rdna3, Self::MinU32) => 0x13,
            (AmdArch::Gfx11Rdna3, Self::MaxU32) => 0x14,
            (AmdArch::Gfx11Rdna3, Self::LshlrevB32) => 0x18,
            (AmdArch::Gfx11Rdna3, Self::LshrrevB32) => 0x19,
            (AmdArch::Gfx11Rdna3, Self::AshrrevI32) => 0x1A,
            (AmdArch::Gfx11Rdna3, Self::AndB32) => 0x1B,
            (AmdArch::Gfx11Rdna3, Self::OrB32) => 0x1C,
            (AmdArch::Gfx11Rdna3, Self::XorB32) => 0x1D,
            (AmdArch::Gfx11Rdna3, Self::AddU32) => 0x25,
            (AmdArch::Gfx11Rdna3, Self::SubU32) => 0x26,
            (AmdArch::Gfx11Rdna3, Self::FmacF32) => 0x2B,
        }
    }

    pub fn from_opcode(arch: AmdArch, op: u8) -> Option<Self> {
        let all = [
            Self::CndmaskB32, Self::AddF32, Self::SubF32, Self::SubrevF32, Self::MulF32,
            Self::MinF32, Self::MaxF32, Self::MinI32, Self::MaxI32, Self::MinU32, Self::MaxU32,
            Self::LshrrevB32, Self::AshrrevI32, Self::LshlrevB32, Self::AndB32, Self::OrB32,
            Self::XorB32, Self::FmacF32, Self::AddU32, Self::SubU32,
        ];
        all.into_iter().find(|k| k.opcode(arch) == op)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VopcOp {
    CmpEqF32,
    CmpLtF32,
    CmpLeF32,
    CmpGtF32,
    CmpGeF32,
    CmpNeqF32,
    CmpEqI32,
    CmpLtI32,
    CmpLeI32,
    CmpNeI32,
    CmpEqU32,
    CmpLtU32,
    CmpLeU32,
    CmpNeU32,
}

impl VopcOp {
    pub fn opcode(self, arch: AmdArch) -> u8 {
        match (arch, self) {
            (AmdArch::Gfx11Rdna3, Self::CmpLtF32) => 0x11,
            (AmdArch::Gfx11Rdna3, Self::CmpEqF32) => 0x12,
            (AmdArch::Gfx11Rdna3, Self::CmpLeF32) => 0x13,
            (AmdArch::Gfx11Rdna3, Self::CmpGtF32) => 0x14,
            (AmdArch::Gfx11Rdna3, Self::CmpNeqF32) => 0x15,
            (AmdArch::Gfx11Rdna3, Self::CmpGeF32) => 0x16,
            (AmdArch::Gfx11Rdna3, Self::CmpLtI32) => 0x41,
            (AmdArch::Gfx11Rdna3, Self::CmpEqI32) => 0x42,
            (AmdArch::Gfx11Rdna3, Self::CmpLeI32) => 0x43,
            (AmdArch::Gfx11Rdna3, Self::CmpNeI32) => 0x45,
            (AmdArch::Gfx11Rdna3, Self::CmpLtU32) => 0x49,
            (AmdArch::Gfx11Rdna3, Self::CmpEqU32) => 0x4A,
            (AmdArch::Gfx11Rdna3, Self::CmpLeU32) => 0x4B,
            (AmdArch::Gfx11Rdna3, Self::CmpNeU32) => 0x4D,
            (_, Self::CmpLtF32) => 0x41,
            (_, Self::CmpEqF32) => 0x42,
            (_, Self::CmpLeF32) => 0x43,
            (_, Self::CmpGtF32) => 0x44,
            (_, Self::CmpNeqF32) => 0x45,
            (_, Self::CmpGeF32) => 0x46,
            (_, Self::CmpLtI32) => 0xC1,
            (_, Self::CmpEqI32) => 0xC2,
            (_, Self::CmpLeI32) => 0xC3,
            (_, Self::CmpNeI32) => 0xC5,
            (_, Self::CmpLtU32) => 0xC9,
            (_, Self::CmpEqU32) => 0xCA,
            (_, Self::CmpLeU32) => 0xCB,
            (_, Self::CmpNeU32) => 0xCD,
        }
    }

    pub fn from_opcode(arch: AmdArch, op: u8) -> Option<Self> {
        let all = [
            Self::CmpEqF32, Self::CmpLtF32, Self::CmpLeF32, Self::CmpGtF32, Self::CmpGeF32,
            Self::CmpNeqF32, Self::CmpEqI32, Self::CmpLtI32, Self::CmpLeI32, Self::CmpNeI32,
            Self::CmpEqU32, Self::CmpLtU32, Self::CmpLeU32, Self::CmpNeU32,
        ];
        all.into_iter().find(|k| k.opcode(arch) == op)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Vop3Op {
    FmaF32,
    MulLoU32,
    BfeU32,
    AddF32,
    MulF32,
    MovB32,
    Min3F32,
    Max3F32,
    Med3F32,
}

impl Vop3Op {
    pub fn opcode(self, arch: AmdArch) -> u16 {
        match (arch, self) {
            (AmdArch::Gfx9Vega, Self::FmaF32) => 0x1CB,
            (AmdArch::Gfx9Vega, Self::MulLoU32) => 0x285,
            (AmdArch::Gfx9Vega, Self::BfeU32) => 0x1C8,
            (AmdArch::Gfx9Vega, Self::AddF32) => 0x101,
            (AmdArch::Gfx9Vega, Self::MulF32) => 0x105,
            (AmdArch::Gfx9Vega, Self::MovB32) => 0x141,
            (AmdArch::Gfx9Vega, Self::Min3F32) => 0x1D0,
            (AmdArch::Gfx9Vega, Self::Max3F32) => 0x1D3,
            (AmdArch::Gfx9Vega, Self::Med3F32) => 0x1D6,

            (_, Self::FmaF32) => 0x213,
            (_, Self::MulLoU32) => 0x169,
            (_, Self::BfeU32) => 0x210,
            (_, Self::AddF32) => 0x103,
            (_, Self::MulF32) => 0x108,
            (_, Self::MovB32) => 0x181,
            (_, Self::Min3F32) => 0x218,
            (_, Self::Max3F32) => 0x21B,
            (_, Self::Med3F32) => 0x21E,
        }
    }

    pub fn from_opcode(arch: AmdArch, op: u16) -> Option<Self> {
        let all = [
            Self::FmaF32, Self::MulLoU32, Self::BfeU32, Self::AddF32, Self::MulF32, Self::MovB32,
            Self::Min3F32, Self::Max3F32, Self::Med3F32,
        ];
        all.into_iter().find(|k| k.opcode(arch) == op)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SmemOp {
    LoadDword = 0,
    LoadDwordX2 = 1,
    LoadDwordX4 = 2,
    LoadDwordX8 = 3,
    BufferLoadDword = 8,
    BufferLoadDwordX4 = 10,
}

impl SmemOp {
    pub fn from_opcode(op: u8) -> Option<Self> {
        match op {
            0 => Some(Self::LoadDword),
            1 => Some(Self::LoadDwordX2),
            2 => Some(Self::LoadDwordX4),
            3 => Some(Self::LoadDwordX8),
            8 => Some(Self::BufferLoadDword),
            10 => Some(Self::BufferLoadDwordX4),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MubufOp {
    BufferLoadDword = 0x14,
    BufferLoadDwordX2 = 0x15,
    BufferLoadDwordX4 = 0x17,
    BufferStoreDword = 0x1C,
    BufferStoreDwordX4 = 0x1F,
}

impl MubufOp {
    pub fn from_opcode(op: u8) -> Option<Self> {
        match op {
            0x14 => Some(Self::BufferLoadDword),
            0x15 => Some(Self::BufferLoadDwordX2),
            0x17 => Some(Self::BufferLoadDwordX4),
            0x1C => Some(Self::BufferStoreDword),
            0x1F => Some(Self::BufferStoreDwordX4),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MimgOp {
    ImageSample = 0x20,
    ImageSampleD = 0x22,
    ImageSampleL = 0x24,
    ImageSampleCLz = 0x2F,
}

impl MimgOp {
    pub fn from_opcode(op: u8) -> Option<Self> {
        match op {
            0x20 => Some(Self::ImageSample),
            0x22 => Some(Self::ImageSampleD),
            0x24 => Some(Self::ImageSampleL),
            0x2F => Some(Self::ImageSampleCLz),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VinterpOp {
    P1F32 = 0,
    P2F32 = 1,
    MovF32 = 2,
}

impl VinterpOp {
    pub fn from_opcode(op: u8) -> Option<Self> {
        match op {
            0 => Some(Self::P1F32),
            1 => Some(Self::P2F32),
            2 => Some(Self::MovF32),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExpTarget {
    Mrt(u8),
    Mrtz,
    Null,
    Pos(u8),
    Param(u8),
}

impl ExpTarget {
    pub const fn code(self) -> u8 {
        match self {
            Self::Mrt(n) => n & 7,
            Self::Mrtz => 8,
            Self::Null => 9,
            Self::Pos(n) => 12 + (n & 3),
            Self::Param(n) => 32 + (n & 31),
        }
    }

    pub const fn from_code(c: u8) -> Option<Self> {
        match c {
            0..=7 => Some(Self::Mrt(c)),
            8 => Some(Self::Mrtz),
            9 => Some(Self::Null),
            12..=15 => Some(Self::Pos(c - 12)),
            32..=63 => Some(Self::Param(c - 32)),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DsOp {
    WriteB32 = 0x0D,
    ReadB32 = 0x36,
}

impl DsOp {
    pub fn from_opcode(op: u8) -> Option<Self> {
        match op {
            0x0D => Some(Self::WriteB32),
            0x36 => Some(Self::ReadB32),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GlobalOp {
    LoadDword = 0x14,
    StoreDword = 0x1C,
}

impl GlobalOp {
    pub fn from_opcode(op: u8) -> Option<Self> {
        match op {
            0x14 => Some(Self::LoadDword),
            0x1C => Some(Self::StoreDword),
            _ => None,
        }
    }
}

/// Complete clean-room AMD GCN5 / RDNA2 / RDNA3 machine instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Inst {
    Sop1 { op: Sop1Op, sdst: u8, ssrc0: Src },
    Sop2 { op: Sop2Op, sdst: u8, ssrc0: Src, ssrc1: Src },
    Sopc { op: SopcOp, ssrc0: Src, ssrc1: Src },
    Sopk { op: SopkOp, sdst: u8, imm16: i16 },
    Sopp { op: SoppOp, simm16: i16 },
    Vop1 { op: Vop1Op, vdst: u8, src0: Src },
    Vop2 { op: Vop2Op, vdst: u8, src0: Src, vsrc1: u8 },
    Vopc { op: VopcOp, src0: Src, vsrc1: u8 },
    Vop3 { op: Vop3Op, vdst: u8, src0: Src, src1: Src, src2: Src, abs: u8, neg: u8, clamp: bool },
    Smem { op: SmemOp, sdata: u8, sbase: u8, offset: u32 },
    Mubuf { op: MubufOp, vdata: u8, vaddr: u8, srsrc: u8, soffset: u8, offset: u16, idxen: bool, offen: bool, glc: bool },
    Mimg { op: MimgOp, vdata: u8, vaddr: u8, srsrc: u8, ssamp: u8, dmask: u8 },
    Vinterp { op: VinterpOp, vdst: u8, vsrc: u8, attr: u8, attr_chan: u8, vsrc2: u8 },
    Exp { target: ExpTarget, en: u8, vsrc: [u8; 4], done: bool, vm: bool, compr: bool },
    Ds { op: DsOp, vdst: u8, vaddr: u8, vdata0: u8, offset: u16 },
    Global { op: GlobalOp, vdst_or_data: u8, vaddr: u8, saddr: u8, offset: i16 },
}

/// Encode one [`Inst`] into 1, 2, or 3 32-bit little-endian instruction dwords for `arch`.
pub fn encode_inst(arch: AmdArch, inst: &Inst, out: &mut Vec<u32>) {
    match *inst {
        Inst::Sop1 { op, sdst, ssrc0 } => {
            let (s0, ext) = ssrc0.encode9(arch);
            let w = (0b1011_1110_1u32 << 23)
                | (u32::from(sdst & 0x7F) << 16)
                | (u32::from(op.opcode(arch)) << 8)
                | u32::from(s0 & 0xFF);
            out.push(w);
            if let Some(lit) = ext {
                out.push(lit);
            }
        }
        Inst::Sop2 { op, sdst, ssrc0, ssrc1 } => {
            let (s0, ext0) = ssrc0.encode9(arch);
            let (s1, ext1) = ssrc1.encode9(arch);
            let w = (0b10u32 << 30)
                | (u32::from(op.opcode(arch) & 0x7F) << 23)
                | (u32::from(sdst & 0x7F) << 16)
                | (u32::from(s1 & 0xFF) << 8)
                | u32::from(s0 & 0xFF);
            out.push(w);
            if let Some(lit) = ext0.or(ext1) {
                out.push(lit);
            }
        }
        Inst::Sopc { op, ssrc0, ssrc1 } => {
            let (s0, ext0) = ssrc0.encode9(arch);
            let (s1, ext1) = ssrc1.encode9(arch);
            let w = (0b1011_1111_0u32 << 23)
                | (u32::from((op as u8) & 0x7F) << 16)
                | (u32::from(s1 & 0xFF) << 8)
                | u32::from(s0 & 0xFF);
            out.push(w);
            if let Some(lit) = ext0.or(ext1) {
                out.push(lit);
            }
        }
        Inst::Sopk { op, sdst, imm16 } => {
            let w = (0b1011u32 << 28)
                | (u32::from(op.opcode(arch) & 0x1F) << 23)
                | (u32::from(sdst & 0x7F) << 16)
                | u32::from(imm16 as u16);
            out.push(w);
        }
        Inst::Sopp { op, simm16 } => {
            let w = (0b1011_1111_1u32 << 23)
                | (u32::from(op.opcode(arch) & 0x7F) << 16)
                | u32::from(simm16 as u16);
            out.push(w);
        }
        Inst::Vop1 { op, vdst, src0 } => {
            let (s0, ext) = src0.encode9(arch);
            let w = (0b0111_111u32 << 25)
                | (u32::from(vdst) << 17)
                | (u32::from(op.opcode(arch)) << 9)
                | u32::from(s0 & 0x1FF);
            out.push(w);
            if let Some(lit) = ext {
                out.push(lit);
            }
        }
        Inst::Vop2 { op, vdst, src0, vsrc1 } => {
            let (s0, ext) = src0.encode9(arch);
            let w = (u32::from(op.opcode(arch) & 0x3F) << 25)
                | (u32::from(vdst) << 17)
                | (u32::from(vsrc1) << 9)
                | u32::from(s0 & 0x1FF);
            out.push(w);
            if let Some(lit) = ext {
                out.push(lit);
            }
        }
        Inst::Vopc { op, src0, vsrc1 } => {
            let (s0, ext) = src0.encode9(arch);
            let w = (0b0111_110u32 << 25)
                | (u32::from(op.opcode(arch)) << 17)
                | (u32::from(vsrc1) << 9)
                | u32::from(s0 & 0x1FF);
            out.push(w);
            if let Some(lit) = ext {
                out.push(lit);
            }
        }
        Inst::Vop3 { op, vdst, src0, src1, src2, abs, neg, clamp } => {
            let (s0, ext0) = src0.encode9(arch);
            let (s1, ext1) = src1.encode9(arch);
            let (s2, ext2) = src2.encode9(arch);
            let dw0 = (0b1101_00u32 << 26)
                | (u32::from(op.opcode(arch) & 0x3FF) << 16)
                | (u32::from(clamp) << 15)
                | (u32::from(abs & 0x7) << 8)
                | u32::from(vdst);
            let dw1 = (u32::from(neg & 0x7) << 29)
                | (u32::from(s2 & 0x1FF) << 18)
                | (u32::from(s1 & 0x1FF) << 9)
                | u32::from(s0 & 0x1FF);
            out.push(dw0);
            out.push(dw1);
            if let Some(lit) = ext0.or(ext1).or(ext2) {
                out.push(lit);
            }
        }
        Inst::Smem { op, sdata, sbase, offset } => {
            let enc = match arch {
                AmdArch::Gfx9Vega => 0b1100_00u32,
                AmdArch::Gfx10_3Rdna2 | AmdArch::Gfx11Rdna3 => 0b1111_01u32,
            };
            let dw0 = (enc << 26)
                | (u32::from(op as u8) << 18)
                | (u32::from(sdata & 0x7F) << 6)
                | u32::from((sbase >> 1) & 0x3F);
            let dw1 = offset & 0x001F_FFFF;
            out.push(dw0);
            out.push(dw1);
        }
        Inst::Mubuf { op, vdata, vaddr, srsrc, soffset, offset, idxen, offen, glc } => {
            let dw0 = (0b1110_00u32 << 26)
                | (u32::from(op as u8) << 18)
                | (u32::from(glc) << 14)
                | (u32::from(idxen) << 13)
                | (u32::from(offen) << 12)
                | u32::from(offset & 0xFFF);
            let dw1 = (u32::from(soffset) << 24)
                | (u32::from((srsrc >> 2) & 0x1F) << 16)
                | (u32::from(vdata) << 8)
                | u32::from(vaddr);
            out.push(dw0);
            out.push(dw1);
        }
        Inst::Mimg { op, vdata, vaddr, srsrc, ssamp, dmask } => {
            let dw0 = (0b1111_00u32 << 26)
                | (u32::from(op as u8) << 18)
                | (u32::from(dmask & 0xF) << 8);
            let dw1 = (u32::from((ssamp >> 2) & 0x1F) << 21)
                | (u32::from((srsrc >> 2) & 0x1F) << 16)
                | (u32::from(vdata) << 8)
                | u32::from(vaddr);
            out.push(dw0);
            out.push(dw1);
        }
        Inst::Vinterp { op, vdst, vsrc, attr, attr_chan, vsrc2 } => match arch {
            AmdArch::Gfx9Vega | AmdArch::Gfx10_3Rdna2 => {
                // 32-bit VINTRP: [31:26]=110010, vdst[25:18], op[17:16], attr[15:10], chan[9:8], vsrc[7:0]
                let w = (0b1100_10u32 << 26)
                    | (u32::from(vdst) << 18)
                    | (u32::from(op as u8 & 3) << 16)
                    | (u32::from(attr & 0x3F) << 10)
                    | (u32::from(attr_chan & 3) << 8)
                    | u32::from(vsrc);
                out.push(w);
            }
            AmdArch::Gfx11Rdna3 => {
                // 64-bit VINTERP: dw0[31:26]=110011, op[22:16], attr[15:10], chan[9:8], vdst[7:0];
                // dw1: vsrc2[26:18], vsrc[7:0]
                let dw0 = (0b1100_11u32 << 26)
                    | (u32::from(op as u8 & 0x7F) << 16)
                    | (u32::from(attr & 0x3F) << 10)
                    | (u32::from(attr_chan & 3) << 8)
                    | u32::from(vdst);
                let dw1 = (u32::from(vsrc2) << 18) | u32::from(vsrc);
                out.push(dw0);
                out.push(dw1);
            }
        },
        Inst::Exp { target, en, vsrc, done, vm, compr } => {
            let enc = match arch {
                AmdArch::Gfx9Vega => 0b1100_01u32,
                AmdArch::Gfx10_3Rdna2 | AmdArch::Gfx11Rdna3 => 0b1111_10u32,
            };
            let dw0 = (enc << 26)
                | (u32::from(vm) << 12)
                | (u32::from(done) << 11)
                | (u32::from(compr) << 10)
                | (u32::from(target.code() & 0x3F) << 4)
                | u32::from(en & 0xF);
            let dw1 = u32::from(vsrc[0])
                | (u32::from(vsrc[1]) << 8)
                | (u32::from(vsrc[2]) << 16)
                | (u32::from(vsrc[3]) << 24);
            out.push(dw0);
            out.push(dw1);
        }
        Inst::Ds { op, vdst, vaddr, vdata0, offset } => {
            let dw0 = (0b1101_10u32 << 26) | (u32::from(op as u8) << 17) | u32::from(offset);
            let dw1 = (u32::from(vdst) << 24) | (u32::from(vdata0) << 8) | u32::from(vaddr);
            out.push(dw0);
            out.push(dw1);
        }
        Inst::Global { op, vdst_or_data, vaddr, saddr, offset } => {
            let dw0 = (0b1101_11u32 << 26)
                | (u32::from(op as u8) << 18)
                | (2u32 << 14) // SEG = GLOBAL (2)
                | u32::from((offset as u16) & 0x1FFF);
            let dw1 = (u32::from(vdst_or_data) << 24)
                | (u32::from(saddr & 0x7F) << 16)
                | u32::from(vaddr);
            out.push(dw0);
            out.push(dw1);
        }
    }
}

/// Encode a slice of instructions into a flat 32-bit machine word stream.
pub fn encode_stream(arch: AmdArch, insts: &[Inst]) -> Vec<u32> {
    let mut out = Vec::with_capacity(insts.len() * 2);
    for inst in insts {
        encode_inst(arch, inst, &mut out);
    }
    out
}

/// Decode a machine-word stream for `arch` into `(dword_offset, Inst)` pairs.
pub fn decode_stream(arch: AmdArch, words: &[u32]) -> Result<Vec<(usize, Inst)>, String> {
    let mut out = Vec::new();
    let mut pc = 0usize;
    while pc < words.len() {
        let start = pc;
        let w = words[pc];
        pc += 1;

        let inst = if (w >> 23) == 0b1011_1111_1 {
            // SOPP
            let op_code = ((w >> 16) & 0x7F) as u8;
            let op = SoppOp::from_opcode(arch, op_code)
                .ok_or_else(|| format!("unknown SOPP op {op_code:#x} at dw {start}"))?;
            Inst::Sopp { op, simm16: (w & 0xFFFF) as i16 }
        } else if (w >> 23) == 0b1011_1110_1 {
            // SOP1
            let sdst = ((w >> 16) & 0x7F) as u8;
            let op_code = ((w >> 8) & 0xFF) as u8;
            let op = Sop1Op::from_opcode(arch, op_code)
                .ok_or_else(|| format!("unknown SOP1 op {op_code:#x} at dw {start}"))?;
            let ssrc0 = Src::decode9(arch, (w & 0xFF) as u16, words, &mut pc)?;
            Inst::Sop1 { op, sdst, ssrc0 }
        } else if (w >> 23) == 0b1011_1111_0 {
            // SOPC
            let op_code = ((w >> 16) & 0x7F) as u8;
            let op = SopcOp::from_opcode(op_code)
                .ok_or_else(|| format!("unknown SOPC op {op_code:#x} at dw {start}"))?;
            let ssrc0 = Src::decode9(arch, (w & 0xFF) as u16, words, &mut pc)?;
            let ssrc1 = Src::decode9(arch, ((w >> 8) & 0xFF) as u16, words, &mut pc)?;
            Inst::Sopc { op, ssrc0, ssrc1 }
        } else if (w >> 28) == 0b1011 {
            // SOPK
            let op_code = ((w >> 23) & 0x1F) as u8;
            let op = SopkOp::from_opcode(arch, op_code)
                .ok_or_else(|| format!("unknown SOPK op {op_code:#x} at dw {start}"))?;
            let sdst = ((w >> 16) & 0x7F) as u8;
            Inst::Sopk { op, sdst, imm16: (w & 0xFFFF) as i16 }
        } else if (w >> 30) == 0b10 {
            // SOP2
            let op_code = ((w >> 23) & 0x7F) as u8;
            let op = Sop2Op::from_opcode(arch, op_code)
                .ok_or_else(|| format!("unknown SOP2 op {op_code:#x} at dw {start}"))?;
            let sdst = ((w >> 16) & 0x7F) as u8;
            let ssrc0 = Src::decode9(arch, (w & 0xFF) as u16, words, &mut pc)?;
            let ssrc1 = Src::decode9(arch, ((w >> 8) & 0xFF) as u16, words, &mut pc)?;
            Inst::Sop2 { op, sdst, ssrc0, ssrc1 }
        } else if (w >> 25) == 0b0111_111 {
            // VOP1
            let vdst = ((w >> 17) & 0xFF) as u8;
            let op_code = ((w >> 9) & 0xFF) as u8;
            let op = Vop1Op::from_opcode(arch, op_code)
                .ok_or_else(|| format!("unknown VOP1 op {op_code:#x} at dw {start}"))?;
            let src0 = Src::decode9(arch, (w & 0x1FF) as u16, words, &mut pc)?;
            Inst::Vop1 { op, vdst, src0 }
        } else if (w >> 25) == 0b0111_110 {
            // VOPC
            let op_code = ((w >> 17) & 0xFF) as u8;
            let vsrc1 = ((w >> 9) & 0xFF) as u8;
            let op = VopcOp::from_opcode(arch, op_code)
                .ok_or_else(|| format!("unknown VOPC op {op_code:#x} at dw {start}"))?;
            let src0 = Src::decode9(arch, (w & 0x1FF) as u16, words, &mut pc)?;
            Inst::Vopc { op, src0, vsrc1 }
        } else if (w >> 31) == 0 {
            // VOP2
            let op_code = ((w >> 25) & 0x3F) as u8;
            let vdst = ((w >> 17) & 0xFF) as u8;
            let vsrc1 = ((w >> 9) & 0xFF) as u8;
            let op = Vop2Op::from_opcode(arch, op_code)
                .ok_or_else(|| format!("unknown VOP2 op {op_code:#x} at dw {start}"))?;
            let src0 = Src::decode9(arch, (w & 0x1FF) as u16, words, &mut pc)?;
            Inst::Vop2 { op, vdst, src0, vsrc1 }
        } else {
            let enc = w >> 26;
            match enc {
                0b1100_10 if arch != AmdArch::Gfx11Rdna3 => {
                    let vdst = ((w >> 18) & 0xFF) as u8;
                    let op = VinterpOp::from_opcode(((w >> 16) & 3) as u8)
                        .ok_or_else(|| format!("unknown VINTRP op at dw {start}"))?;
                    let attr = ((w >> 10) & 0x3F) as u8;
                    let attr_chan = ((w >> 8) & 3) as u8;
                    let vsrc = (w & 0xFF) as u8;
                    Inst::Vinterp { op, vdst, vsrc, attr, attr_chan, vsrc2: 0 }
                }
                0b1100_11 if arch == AmdArch::Gfx11Rdna3 => {
                    let dw1 = *words.get(pc).ok_or("truncated VINTERP dw1")?;
                    pc += 1;
                    let op = VinterpOp::from_opcode(((w >> 16) & 0x7F) as u8)
                        .ok_or_else(|| format!("unknown VINTERP op at dw {start}"))?;
                    let attr = ((w >> 10) & 0x3F) as u8;
                    let attr_chan = ((w >> 8) & 3) as u8;
                    let vdst = (w & 0xFF) as u8;
                    let vsrc = (dw1 & 0xFF) as u8;
                    let vsrc2 = ((dw1 >> 18) & 0xFF) as u8;
                    Inst::Vinterp { op, vdst, vsrc, attr, attr_chan, vsrc2 }
                }
                0b1101_00 => {
                    // VOP3
                    let dw1 = *words.get(pc).ok_or("truncated VOP3 dw1")?;
                    pc += 1;
                    let op_code = ((w >> 16) & 0x3FF) as u16;
                    let op = Vop3Op::from_opcode(arch, op_code)
                        .ok_or_else(|| format!("unknown VOP3 op {op_code:#x} at dw {start}"))?;
                    let clamp = ((w >> 15) & 1) != 0;
                    let abs = ((w >> 8) & 0x7) as u8;
                    let vdst = (w & 0xFF) as u8;
                    let neg = ((dw1 >> 29) & 0x7) as u8;
                    let src0 = Src::decode9(arch, (dw1 & 0x1FF) as u16, words, &mut pc)?;
                    let src1 = Src::decode9(arch, ((dw1 >> 9) & 0x1FF) as u16, words, &mut pc)?;
                    let src2 = Src::decode9(arch, ((dw1 >> 18) & 0x1FF) as u16, words, &mut pc)?;
                    Inst::Vop3 { op, vdst, src0, src1, src2, abs, neg, clamp }
                }
                0b1100_00 | 0b1111_01 => {
                    // SMEM
                    let dw1 = *words.get(pc).ok_or("truncated SMEM dw1")?;
                    pc += 1;
                    let op = SmemOp::from_opcode(((w >> 18) & 0xFF) as u8)
                        .ok_or_else(|| format!("unknown SMEM op at dw {start}"))?;
                    let sdata = ((w >> 6) & 0x7F) as u8;
                    let sbase = ((w & 0x3F) << 1) as u8;
                    Inst::Smem { op, sdata, sbase, offset: dw1 & 0x001F_FFFF }
                }
                0b1110_00 => {
                    // MUBUF
                    let dw1 = *words.get(pc).ok_or("truncated MUBUF dw1")?;
                    pc += 1;
                    let op = MubufOp::from_opcode(((w >> 18) & 0x7F) as u8)
                        .ok_or_else(|| format!("unknown MUBUF op at dw {start}"))?;
                    let glc = ((w >> 14) & 1) != 0;
                    let idxen = ((w >> 13) & 1) != 0;
                    let offen = ((w >> 12) & 1) != 0;
                    let offset = (w & 0xFFF) as u16;
                    let soffset = ((dw1 >> 24) & 0xFF) as u8;
                    let srsrc = (((dw1 >> 16) & 0x1F) << 2) as u8;
                    let vdata = ((dw1 >> 8) & 0xFF) as u8;
                    let vaddr = (dw1 & 0xFF) as u8;
                    Inst::Mubuf { op, vdata, vaddr, srsrc, soffset, offset, idxen, offen, glc }
                }
                0b1111_00 => {
                    // MIMG
                    let dw1 = *words.get(pc).ok_or("truncated MIMG dw1")?;
                    pc += 1;
                    let op = MimgOp::from_opcode(((w >> 18) & 0xFF) as u8)
                        .ok_or_else(|| format!("unknown MIMG op at dw {start}"))?;
                    let dmask = ((w >> 8) & 0xF) as u8;
                    let ssamp = (((dw1 >> 21) & 0x1F) << 2) as u8;
                    let srsrc = (((dw1 >> 16) & 0x1F) << 2) as u8;
                    let vdata = ((dw1 >> 8) & 0xFF) as u8;
                    let vaddr = (dw1 & 0xFF) as u8;
                    Inst::Mimg { op, vdata, vaddr, srsrc, ssamp, dmask }
                }
                0b1100_01 | 0b1111_10 => {
                    // EXP
                    let dw1 = *words.get(pc).ok_or("truncated EXP dw1")?;
                    pc += 1;
                    let target = ExpTarget::from_code(((w >> 4) & 0x3F) as u8)
                        .ok_or_else(|| format!("unknown EXP target at dw {start}"))?;
                    let en = (w & 0xF) as u8;
                    let compr = ((w >> 10) & 1) != 0;
                    let done = ((w >> 11) & 1) != 0;
                    let vm = ((w >> 12) & 1) != 0;
                    let vsrc = [
                        (dw1 & 0xFF) as u8,
                        ((dw1 >> 8) & 0xFF) as u8,
                        ((dw1 >> 16) & 0xFF) as u8,
                        ((dw1 >> 24) & 0xFF) as u8,
                    ];
                    Inst::Exp { target, en, vsrc, done, vm, compr }
                }
                0b1101_10 => {
                    // DS
                    let dw1 = *words.get(pc).ok_or("truncated DS dw1")?;
                    pc += 1;
                    let op = DsOp::from_opcode(((w >> 17) & 0xFF) as u8)
                        .ok_or_else(|| format!("unknown DS op at dw {start}"))?;
                    let offset = (w & 0xFFFF) as u16;
                    let vdst = ((dw1 >> 24) & 0xFF) as u8;
                    let vdata0 = ((dw1 >> 8) & 0xFF) as u8;
                    let vaddr = (dw1 & 0xFF) as u8;
                    Inst::Ds { op, vdst, vaddr, vdata0, offset }
                }
                0b1101_11 => {
                    // GLOBAL
                    let dw1 = *words.get(pc).ok_or("truncated GLOBAL dw1")?;
                    pc += 1;
                    let op = GlobalOp::from_opcode(((w >> 18) & 0x7F) as u8)
                        .ok_or_else(|| format!("unknown GLOBAL op at dw {start}"))?;
                    let raw_off = (w & 0x1FFF) as u16;
                    let offset = if (raw_off & 0x1000) != 0 {
                        (raw_off | 0xE000) as i16
                    } else {
                        raw_off as i16
                    };
                    let vdst_or_data = ((dw1 >> 24) & 0xFF) as u8;
                    let saddr = ((dw1 >> 16) & 0x7F) as u8;
                    let vaddr = (dw1 & 0xFF) as u8;
                    Inst::Global { op, vdst_or_data, vaddr, saddr, offset }
                }
                _ => return Err(format!("unrecognized AMD encoding {w:#010x} at dw {start}")),
            }
        };
        out.push((start, inst));
    }
    Ok(out)
}

fn fmt_src(src: Src) -> String {
    match src {
        Src::Sgpr(s) => format!("s{s}"),
        Src::Vgpr(v) => format!("v{v}"),
        Src::InlineInt(n) => format!("{n}"),
        Src::InlineFloat(f) => match f {
            InlineF32::Half => "0.5".into(),
            InlineF32::NegHalf => "-0.5".into(),
            InlineF32::One => "1.0".into(),
            InlineF32::NegOne => "-1.0".into(),
            InlineF32::Two => "2.0".into(),
            InlineF32::NegTwo => "-2.0".into(),
            InlineF32::Four => "4.0".into(),
            InlineF32::NegFour => "-4.0".into(),
            InlineF32::Inv2Pi => "0.15915494".into(),
        },
        Src::Literal(bits) => format!("{bits:#010x}"),
        Src::VccLo => "vcc_lo".into(),
        Src::ExecLo => "exec_lo".into(),
        Src::M0 => "m0".into(),
        Src::Dpp16(v, ctrl) => format!("v{v} dpp16:{ctrl:#x}"),
    }
}

/// Format one decoded AMD instruction as human-readable GCN5 / RDNA2 / RDNA3 assembly.
pub fn format_inst(arch: AmdArch, inst: &Inst) -> String {
    match *inst {
        Inst::Sop1 { op, sdst, ssrc0 } => {
            let mn = match op {
                Sop1Op::MovB32 => "s_mov_b32",
                Sop1Op::MovB64 => "s_mov_b64",
                Sop1Op::NotB32 => "s_not_b32",
                Sop1Op::WqmB32 => "s_wqm_b32",
                Sop1Op::WqmB64 => "s_wqm_b64",
                Sop1Op::AndSaveExecB32 => "s_and_saveexec_b32",
                Sop1Op::AndSaveExecB64 => "s_and_saveexec_b64",
                Sop1Op::OrSaveExecB32 => "s_or_saveexec_b32",
                Sop1Op::OrSaveExecB64 => "s_or_saveexec_b64",
                Sop1Op::AndN2SaveExecB32 => "s_andn2_saveexec_b32",
                Sop1Op::AndN2SaveExecB64 => "s_andn2_saveexec_b64",
            };
            format!("{mn} s{sdst}, {}", fmt_src(ssrc0))
        }
        Inst::Sop2 { op, sdst, ssrc0, ssrc1 } => {
            let mn = match op {
                Sop2Op::AddU32 => "s_add_u32",
                Sop2Op::SubU32 => "s_sub_u32",
                Sop2Op::AddI32 => "s_add_i32",
                Sop2Op::SubI32 => "s_sub_i32",
                Sop2Op::AndB32 => "s_and_b32",
                Sop2Op::AndB64 => "s_and_b64",
                Sop2Op::OrB32 => "s_or_b32",
                Sop2Op::OrB64 => "s_or_b64",
                Sop2Op::XorB32 => "s_xor_b32",
                Sop2Op::AndN2B32 => "s_andn2_b32",
                Sop2Op::AndN2B64 => "s_andn2_b64",
                Sop2Op::LshlB32 => "s_lshl_b32",
                Sop2Op::LshrB32 => "s_lshr_b32",
                Sop2Op::AshrI32 => "s_ashr_i32",
                Sop2Op::MulI32 => "s_mul_i32",
                Sop2Op::CselectB32 => "s_cselect_b32",
            };
            format!("{mn} s{sdst}, {}, {}", fmt_src(ssrc0), fmt_src(ssrc1))
        }
        Inst::Sopc { op, ssrc0, ssrc1 } => {
            format!("s_cmp_{op:?} {}, {}", fmt_src(ssrc0), fmt_src(ssrc1))
        }
        Inst::Sopk { op, sdst, imm16 } => match op {
            SopkOp::MovkI32 => format!("s_movk_i32 s{sdst}, {imm16}"),
            SopkOp::AddkI32 => format!("s_addk_i32 s{sdst}, {imm16}"),
        },
        Inst::Sopp { op, simm16 } => match op {
            SoppOp::Nop => format!("s_nop {simm16}"),
            SoppOp::Endpgm => "s_endpgm".into(),
            SoppOp::Branch => format!("s_branch {simm16:+}"),
            SoppOp::CbranchScc0 => format!("s_cbranch_scc0 {simm16:+}"),
            SoppOp::CbranchScc1 => format!("s_cbranch_scc1 {simm16:+}"),
            SoppOp::CbranchVccz => format!("s_cbranch_vccz {simm16:+}"),
            SoppOp::CbranchVccnz => format!("s_cbranch_vccnz {simm16:+}"),
            SoppOp::CbranchExecz => format!("s_cbranch_execz {simm16:+}"),
            SoppOp::CbranchExecnz => format!("s_cbranch_execnz {simm16:+}"),
            SoppOp::Barrier => "s_barrier".into(),
            SoppOp::Waitcnt => {
                let (vm, exp, lgkm) = unpack_waitcnt(arch, simm16);
                format!("s_waitcnt vmcnt({vm}) expcnt({exp}) lgkmcnt({lgkm})")
            }
            SoppOp::Sendmsg => format!("s_sendmsg {simm16:#x}"),
        },
        Inst::Vop1 { op, vdst, src0 } => {
            format!("v_{op:?} v{vdst}, {}", fmt_src(src0))
        }
        Inst::Vop2 { op, vdst, src0, vsrc1 } => {
            format!("v_{op:?} v{vdst}, {}, v{vsrc1}", fmt_src(src0))
        }
        Inst::Vopc { op, src0, vsrc1 } => {
            format!("v_{op:?} vcc, {}, v{vsrc1}", fmt_src(src0))
        }
        Inst::Vop3 { op, vdst, src0, src1, src2, abs, neg, clamp } => {
            let mod_s = |s: Src, bit: u8| {
                let mut t = fmt_src(s);
                if (abs & (1 << bit)) != 0 {
                    t = format!("|{t}|");
                }
                if (neg & (1 << bit)) != 0 {
                    t = format!("-{t}");
                }
                t
            };
            let cl = if clamp { " clamp" } else { "" };
            format!(
                "v_{op:?} v{vdst}, {}, {}, {}{cl}",
                mod_s(src0, 0),
                mod_s(src1, 1),
                mod_s(src2, 2)
            )
        }
        Inst::Smem { op, sdata, sbase, offset } => {
            let mn = match op {
                SmemOp::LoadDword => "s_load_dword",
                SmemOp::LoadDwordX2 => "s_load_dwordx2",
                SmemOp::LoadDwordX4 => "s_load_dwordx4",
                SmemOp::LoadDwordX8 => "s_load_dwordx8",
                SmemOp::BufferLoadDword => "s_buffer_load_dword",
                SmemOp::BufferLoadDwordX4 => "s_buffer_load_dwordx4",
            };
            format!("{mn} s{sdata}, s[{sbase}:{}], {offset:#x}", sbase + 1)
        }
        Inst::Mubuf { op, vdata, vaddr, srsrc, soffset, offset, idxen, offen, glc } => {
            format!(
                "buffer_{op:?} v{vdata}, v{vaddr}, s[{srsrc}:{}], {soffset} off:{offset:#x}{}{}{}",
                srsrc + 3,
                if idxen { " idxen" } else { "" },
                if offen { " offen" } else { "" },
                if glc { " glc" } else { "" }
            )
        }
        Inst::Mimg { op, vdata, vaddr, srsrc, ssamp, dmask } => {
            format!(
                "image_{op:?} v{vdata}, v{vaddr}, s[{srsrc}:{}], s[{ssamp}:{}] dmask:{dmask:#x}",
                srsrc + 7,
                ssamp + 3
            )
        }
        Inst::Vinterp { op, vdst, vsrc, attr, attr_chan, .. } => {
            let ch = ["x", "y", "z", "w"][(attr_chan & 3) as usize];
            format!("v_interp_{op:?} v{vdst}, v{vsrc}, attr{attr}.{ch}")
        }
        Inst::Exp { target, en, vsrc, done, vm, compr } => {
            let tgt = match target {
                ExpTarget::Mrt(n) => format!("mrt{n}"),
                ExpTarget::Mrtz => "mrtz".into(),
                ExpTarget::Null => "null".into(),
                ExpTarget::Pos(n) => format!("pos{n}"),
                ExpTarget::Param(n) => format!("param{n}"),
            };
            format!(
                "exp {tgt} v{}, v{}, v{}, v{} en:{en:#x}{}{}{}",
                vsrc[0],
                vsrc[1],
                vsrc[2],
                vsrc[3],
                if done { " done" } else { "" },
                if vm { " vm" } else { "" },
                if compr { " compr" } else { "" }
            )
        }
        Inst::Ds { op, vdst, vaddr, vdata0, offset } => match op {
            DsOp::ReadB32 => format!("ds_read_b32 v{vdst}, v{vaddr} offset:{offset}"),
            DsOp::WriteB32 => format!("ds_write_b32 v{vaddr}, v{vdata0} offset:{offset}"),
        },
        Inst::Global { op, vdst_or_data, vaddr, saddr, offset } => match op {
            GlobalOp::LoadDword => {
                format!("global_load_dword v{vdst_or_data}, v{vaddr}, s[{saddr}:{}] offset:{offset}", saddr + 1)
            }
            GlobalOp::StoreDword => {
                format!("global_store_dword v{vaddr}, v{vdst_or_data}, s[{saddr}:{}] offset:{offset}", saddr + 1)
            }
        },
    }
}

/// Format a human-readable disassembly listing for a machine-word stream.
pub fn disassemble(arch: AmdArch, words: &[u32]) -> Result<String, String> {
    let decoded = decode_stream(arch, words)?;
    let mut text = String::new();
    for (pc, inst) in decoded {
        use core::fmt::Write;
        let _ = writeln!(text, "{pc:04x}: {}", format_inst(arch, &inst));
    }
    Ok(text)
}
