//! SM5 token encodings from Microsoft's published tokenized program format.

#[derive(Clone, Copy)]
pub(super) struct Operand {
    words: [u32; 5],
    len: usize,
}

impl Operand {
    pub fn literal(word: u32) -> Self {
        Self { words: [1 | 4 << 12, word, 0, 0, 0], len: 2 }
    }
    pub fn special(kind: u32, components: u32) -> Self {
        Self { words: [kind << 12 | components, 0, 0, 0, 0], len: 1 }
    }
    pub fn reg(kind: u32, index: u32) -> Self {
        Self { words: [kind << 12 | 1 << 20, index, 0, 0, 0], len: 2 }
    }
    pub fn indexed(kind: u32, slot: u32, offset: u32, relative: Option<u32>) -> Self {
        let mut words = [kind << 12 | 2 << 20, slot, offset, 0, 0];
        let len = if let Some(reg) = relative {
            words[0] |= 3 << 25; // immediate32 plus relative in the second dimension
            words[3] = 2 | 2 << 2 | 1 << 20;
            words[4] = reg;
            5
        } else { 3 };
        Self { words, len }
    }
    pub fn mask(mut self, mask: u32) -> Self {
        self.words[0] = (self.words[0] & !0xfff) | 2 | mask << 4;
        self
    }
    pub fn swizzle(mut self, lanes: [u8; 4]) -> Self {
        self.words[0] = (self.words[0] & !0xfff) | 2 | 1 << 2;
        for (i, c) in lanes.into_iter().enumerate() { self.words[0] |= u32::from(c) << (4 + 2*i); }
        self
    }
    pub fn select(mut self, lane: u8) -> Self {
        self.words[0] = (self.words[0] & !0xfff) | 2 | 2 << 2 | u32::from(lane) << 4;
        self
    }
    pub fn src(self, width: u8) -> Self {
        if width == 1 { self.select(0) } else { self.swizzle(std::array::from_fn(|i| (i as u8).min(width - 1))) }
    }
}

pub(super) fn instruction(out: &mut Vec<u32>, op: u32, operands: &[Operand], words: &[u32]) {
    let size = 1 + operands.iter().map(|p| p.len).sum::<usize>() + words.len();
    out.push(op | (size as u32) << 24);
    for p in operands { out.extend_from_slice(&p.words[..p.len]); }
    out.extend_from_slice(words);
}

/// Opcode numbers in the SM5 token stream.
pub(super) mod op {
    pub const ADD: u32 = 0;
    pub const AND: u32 = 1;
    pub const BREAK: u32 = 2;
    pub const BREAKC: u32 = 3;
    pub const CASE: u32 = 6;
    pub const CONTINUE: u32 = 7;
    pub const CONTINUEC: u32 = 8;
    pub const DEFAULT: u32 = 10;
    pub const DERIV_RTX: u32 = 11;
    pub const DERIV_RTY: u32 = 12;
    pub const DISCARD: u32 = 13;
    pub const DIV: u32 = 14;
    pub const DP2: u32 = 15;
    pub const DP3: u32 = 16;
    pub const DP4: u32 = 17;
    pub const ELSE: u32 = 18;
    pub const ENDIF: u32 = 21;
    pub const ENDLOOP: u32 = 22;
    pub const ENDSWITCH: u32 = 23;
    pub const EQ: u32 = 24;
    pub const EXP: u32 = 25;
    pub const FRC: u32 = 26;
    pub const FTOI: u32 = 27;
    pub const FTOU: u32 = 28;
    pub const GE: u32 = 29;
    pub const IADD: u32 = 30;
    pub const IF: u32 = 31;
    pub const IEQ: u32 = 32;
    pub const IGE: u32 = 33;
    pub const ILT: u32 = 34;
    pub const IMAD: u32 = 35;
    pub const IMAX: u32 = 36;
    pub const IMIN: u32 = 37;
    pub const IMUL: u32 = 38;
    pub const INE: u32 = 39;
    pub const INEG: u32 = 40;
    pub const ISHL: u32 = 41;
    pub const ISHR: u32 = 42;
    pub const ITOF: u32 = 43;
    pub const LD: u32 = 45;
    pub const LOG: u32 = 47;
    pub const LOOP: u32 = 48;
    pub const LT: u32 = 49;
    pub const MAD: u32 = 50;
    pub const MIN: u32 = 51;
    pub const MAX: u32 = 52;
    pub const MOV: u32 = 54;
    pub const MOVC: u32 = 55;
    pub const MUL: u32 = 56;
    pub const NE: u32 = 57;
    pub const NOT: u32 = 59;
    pub const OR: u32 = 60;
    pub const RESINFO: u32 = 61;
    pub const RET: u32 = 62;
    pub const ROUND_NE: u32 = 64;
    pub const ROUND_NI: u32 = 65;
    pub const ROUND_PI: u32 = 66;
    pub const ROUND_Z: u32 = 67;
    pub const RSQ: u32 = 68;
    pub const SAMPLE: u32 = 69;
    pub const SAMPLE_C: u32 = 70;
    pub const SAMPLE_C_LZ: u32 = 71;
    pub const SAMPLE_L: u32 = 72;
    pub const SAMPLE_D: u32 = 73;
    pub const SAMPLE_B: u32 = 74;
    pub const SQRT: u32 = 75;
    pub const SWITCH: u32 = 76;
    pub const SINCOS: u32 = 77;
    pub const UDIV: u32 = 78;
    pub const ULT: u32 = 79;
    pub const UGE: u32 = 80;
    pub const UMUL: u32 = 81;
    pub const UMAX: u32 = 83;
    pub const UMIN: u32 = 84;
    pub const USHR: u32 = 85;
    pub const UTOF: u32 = 86;
    pub const XOR: u32 = 87;
    pub const DCL_RESOURCE: u32 = 88;
    pub const DCL_CONSTANT_BUFFER: u32 = 89;
    pub const DCL_SAMPLER: u32 = 90;
    pub const DCL_INPUT: u32 = 95;
    pub const DCL_INPUT_SGV: u32 = 96;
    pub const DCL_INPUT_PS: u32 = 98;
    pub const DCL_INPUT_PS_SGV: u32 = 99;
    pub const DCL_INPUT_PS_SIV: u32 = 100;
    pub const DCL_OUTPUT: u32 = 101;
    pub const DCL_OUTPUT_SIV: u32 = 103;
    pub const DCL_TEMPS: u32 = 104;
    pub const DCL_INDEXABLE_TEMP: u32 = 105;
    pub const DCL_GLOBAL_FLAGS: u32 = 106;
    pub const DERIV_RTX_COARSE: u32 = 122;
    pub const DERIV_RTX_FINE: u32 = 123;
    pub const DERIV_RTY_COARSE: u32 = 124;
    pub const DERIV_RTY_FINE: u32 = 125;
    pub const F32TOF16: u32 = 130;
    pub const F16TOF32: u32 = 131;
    pub const COUNTBITS: u32 = 134;
    pub const UBFE: u32 = 138;
    pub const IBFE: u32 = 139;
    pub const BFI: u32 = 140;
    pub const BFREV: u32 = 141;
    pub const DCL_THREAD_GROUP: u32 = 155;
    pub const DCL_UAV_TYPED: u32 = 156;
    pub const DCL_UAV_RAW: u32 = 157;
    pub const DCL_UAV_STRUCTURED: u32 = 158;
    pub const DCL_RESOURCE_RAW: u32 = 161;
    pub const DCL_RESOURCE_STRUCTURED: u32 = 162;
    pub const LD_UAV_TYPED: u32 = 163;
    pub const STORE_UAV_TYPED: u32 = 164;
    pub const LD_RAW: u32 = 165;
    pub const STORE_RAW: u32 = 166;
    pub const LD_STRUCTURED: u32 = 167;
    pub const STORE_STRUCTURED: u32 = 168;
}
