//! Instruction fields are numbered from the least significant bit of the first byte.
//! General registers are addressed in 16-bit halves, including full-word operands.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Register(u8);

impl Register {
    pub fn new(word: u8) -> Result<Self, String> {
        if word >= 128 { return Err(format!("invalid AGX register r{word}")); }
        Ok(Self(word))
    }

    pub const fn index(self) -> u8 { self.0 }

    fn half(self) -> u128 { u128::from(self.0) * 2 }
}

#[derive(Clone, Copy)]
#[repr(u8)]
pub enum RegCacheHint { None = 0b01, Cache = 0b10, Discard = 0b11 }

#[derive(Clone, Copy)]
pub enum Source {
    Word(Register),
    Half(Register),
    Hinted(Register, RegCacheHint),
    Uniform(u8),
    Immediate(u8),
}

impl Source {
    // Low ten source bits, then two extension bits. Floating point modifiers
    // are inserted separately so integer and float operands share this path.
    fn parts(self) -> (u128, u128) {
        let (index, tag) = match self {
            Self::Word(r) => (r.half(), 0x200 | (RegCacheHint::None as u128) << 6),
            Self::Hinted(r, hint) => (r.half(), 0x200 | (hint as u128) << 6),
            Self::Half(r) => (r.half(), (RegCacheHint::None as u128) << 6),
            Self::Uniform(r) => (u128::from(r) * 2, 0x180 | u128::from(r >> 7) << 6),
            Self::Immediate(i) => (u128::from(i), 0),
        };
        (tag | (index & 63), (index >> 6) & 3)
    }
}

impl From<Register> for Source {
    fn from(r: Register) -> Self { Self::Word(r) }
}

#[derive(Clone, Copy)]
pub enum FloatOp { Add, Multiply, Fma }

#[derive(Clone, Copy)]
#[repr(u8)]
pub enum Unary {
    Floor = 0, RsqrtSpecial = 1, Dfdx = 4, Dfdy = 6, Rcp = 8, Rsqrt = 9,
    SinPt1 = 10, Log2 = 12, Exp2 = 13, SinPt2 = 14, Ceil = 16, Trunc = 32, Round = 48,
}

#[derive(Clone, Copy)]
pub enum Compare {
    FloatEqual, FloatLess, FloatGreaterEqual, FloatLessEqual, FloatMin, FloatMax,
    Equal, UnsignedLess, SignedLess, SignedGreater, UnsignedGreater,
}

impl Compare {
    fn encoding(self) -> (bool, u128) {
        use Compare::*;
        match self {
            FloatEqual => (true, 0), FloatLess => (true, 1), FloatMin => (true, 3),
            FloatGreaterEqual => (true, 5), FloatLessEqual => (true, 6), FloatMax => (true, 7),
            Equal => (false, 0), UnsignedLess => (false, 1), UnsignedGreater => (false, 2),
            SignedLess => (false, 5), SignedGreater => (false, 6),
        }
    }
}

#[derive(Clone, Copy)]
#[repr(u8)]
pub enum Logic { Move = 10, Invert = 5, And = 8, Or = 14, Xor = 6 }

#[derive(Clone, Copy)]
pub enum Shift { Left, Right, SignedRight }

#[derive(Clone, Copy)]
pub enum Conversion { FloatToSigned, FloatToUnsigned, SignedToFloat, UnsignedToFloat }

#[derive(Clone, Copy)]
pub enum Exec { If, Else }

/// Per-sample tilebuffer encoding of a colour target. `Unorm8` and `Rgb10A2` carry their AGX2
/// `st_tile` format codes; the other discriminants are MKPAGX1 tags only.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum TileFormat {
    /// Four 8-bit unorm channels in one word (`RGBA8`, `BGRA8` and their sRGB forms).
    #[default] Unorm8 = 4,
    Rgb10A2 = 8,
    /// One 8-bit unorm channel in the low byte of one word.
    R8 = 0x20,
    /// Two 8-bit unorm channels in the low half of one word.
    Rg8 = 0x21,
    /// Four IEEE half floats in two words (`[R | G << 16, B | A << 16]`).
    F16x4 = 0x22,
    /// One f32 word.
    F32 = 0x23,
    /// Four f32 words.
    F32x4 = 0x24,
}

impl TileFormat {
    pub const ALL: [Self; 7] = [Self::Unorm8, Self::Rgb10A2, Self::R8, Self::Rg8, Self::F16x4, Self::F32, Self::F32x4];

    /// Tilebuffer words one sample occupies.
    pub const fn words(self) -> u8 {
        match self { Self::F16x4 => 2, Self::F32x4 => 4, _ => 1 }
    }

    pub const fn is_unorm(self) -> bool { matches!(self, Self::Unorm8 | Self::Rgb10A2 | Self::R8 | Self::Rg8) }

    pub fn from_tag(tag: u8) -> Option<Self> { Self::ALL.into_iter().find(|f| *f as u8 == tag) }

    /// AGX2 `st_tile` format code; NEEDS-PROBE for every format past `Unorm8` and `Rgb10A2`.
    pub fn agx2_code(self) -> Result<u128, String> {
        match self {
            Self::Unorm8 | Self::Rgb10A2 => Ok(self as u128),
            _ => Err(format!("AGX2 tile format {self:?} is not characterised")),
        }
    }
}

fn dst(reg: Register, full: bool, extension: usize) -> u128 {
    ((reg.half() & 63) << 9) | ((reg.half() >> 6) << extension) | (u128::from(full) << 8)
}

fn src(s: Source, low: usize, high: usize) -> u128 {
    let (body, ext) = s.parts();
    (body << low) | (ext << high)
}

#[derive(Default)]
pub struct Program { bytes: Vec<u8> }

impl Program {
    fn emit(&mut self, word: u128, len: usize) {
        self.bytes.extend_from_slice(&word.to_le_bytes()[..len]);
    }

    pub fn position(&self) -> usize { self.bytes.len() }

    pub fn mov_imm(&mut self, d: Register, bits: u32) {
        let long = d.0 >= 32;
        self.emit(0x62 | dst(d, true, 60) | u128::from(long) << 15 | u128::from(bits) << 16,
            if long { 8 } else { 6 });
    }

    pub fn init_exec(&mut self) { self.emit(0x62, 4); }

    pub fn bitop(&mut self, op: Logic, d: Register, a: Source, b: Source) {
        let table = op as u128;
        self.emit(0x7e | dst(d, true, 44) | src(a, 16, 42) | src(b, 28, 40)
            | (table & 3) << 26 | (table >> 2) << 38, 6);
    }

    pub fn copy(&mut self, d: Register, a: Source) {
        if !matches!(a, Source::Word(src) if src == d) {
            self.bitop(Logic::Move, d, a, Source::Immediate(0));
        }
    }

    pub fn float(&mut self, op: FloatOp, d: Register, a: Source, b: Source, c: Source) {
        match op {
            FloatOp::Fma => self.emit(0x803a | dst(d, true, 60) | src(a, 16, 58)
                | src(b, 28, 56) | src(c, 40, 54), 8),
            FloatOp::Add | FloatOp::Multiply => {
                let opcode = if matches!(op, FloatOp::Add) { 0x802a } else { 0x801a };
                self.emit(opcode | dst(d, true, 44) | src(a, 16, 42) | src(b, 28, 40), 6);
            }
        }
    }

    // Multiply by the minifloat 1.0. Destination size performs IEEE precision conversion.
    pub fn fmov(&mut self, d: Register, full: bool, a: Source, abs: bool, neg: bool, sat: bool) {
        self.emit(0x801a | dst(d, full, 44) | src(a, 16, 42) | src(Source::Immediate(0x30), 28, 40)
            | u128::from(abs) << 26 | u128::from(neg) << 27 | u128::from(sat) << 6, 6);
    }

    pub fn sub(&mut self, d: Register, a: Source, b: Source) {
        self.emit(0x802a | dst(d, true, 44) | src(a, 16, 42) | src(b, 28, 40) | 1 << 39, 6);
    }

    pub fn unary(&mut self, op: Unary, d: Register, a: Source) {
        self.emit(0x800a | dst(d, true, 44) | src(a, 16, 42) | (op as u128) << 28, 6);
    }

    pub fn iadd(&mut self, d: Register, a: Source, b: Source, subtract: bool) {
        self.emit(0x0e | dst(d, true, 44) | src(a, 16, 42) | src(b, 28, 40)
            | u128::from(subtract) << 27, 8);
    }

    pub fn imad(&mut self, d: Register, a: Source, b: Source, c: Source) {
        self.emit(0x1e | dst(d, true, 60) | src(a, 16, 58) | src(b, 28, 56) | src(c, 40, 54), 8);
    }

    pub fn shift(&mut self, op: Shift, d: Register, a: Source, count: Source) {
        let mode = match op { Shift::Left => 0, Shift::Right => 1 << 15, Shift::SignedRight => (1 << 15) | (1 << 26) };
        self.emit(0x2e | mode | dst(d, true, 60) | src(a, 28, 56) | src(count, 40, 54), 8);
    }

    pub fn convert(&mut self, op: Conversion, d: Register, a: Source) {
        let mode = match op {
            Conversion::FloatToSigned => 9, Conversion::FloatToUnsigned => 8,
            Conversion::SignedToFloat => 11, Conversion::UnsignedToFloat => 10,
        };
        self.emit(0x803e | dst(d, true, 44) | src(a, 28, 40) | mode << 16
            | u128::from(mode >= 10) << 26, 6);
    }

    pub fn select(&mut self, cmp: Compare, d: Register, a: Source, b: Source, yes: Register, no: Register) {
        let (float, cond) = cmp.encoding();
        let choice = |r: Register, low: usize, high: usize| {
            ((((RegCacheHint::None as u128) << 6) | (r.half() & 63)) << low) | ((r.half() >> 6) << high)
        };
        self.emit((if float { 0x8002 } else { 0x8012 }) | dst(d, true, 76)
            | src(a, 16, 74) | src(b, 28, 72) | choice(yes, 40, 70) | choice(no, 52, 68) | cond << 61, 10);
    }

    pub fn exec(&mut self, op: Exec, cmp: Compare, invert: bool, nest: bool, a: Source, b: Source) {
        let (float, cond) = cmp.encoding();
        self.emit((if float { 0x42 } else { 0x52 }) | u128::from(matches!(op, Exec::Else)) << 9
            | cond << 13 | u128::from(invert) << 8 | u128::from(nest) << 11
            | src(a, 16, 42) | src(b, 28, 40), 6);
    }

    pub fn pop_exec(&mut self) { self.emit(0xe52, 6); }

    pub fn jump(&mut self, any: bool) -> usize {
        let at = self.position();
        self.emit(if any { 0xc000 } else { 0xc020 }, 6);
        at
    }

    pub fn resolve(&mut self, at: usize, target: usize) -> Result<(), String> {
        let delta = i32::try_from(target as i128 - at as i128).map_err(|_| "AGX jump exceeds i32")?;
        if target > self.position() || target % 2 != 0 { return Err("invalid AGX branch target".into()); }
        let bytes = self.bytes.get_mut(at..).and_then(|b| b.get_mut(..6)).ok_or("invalid AGX jump")?;
        if !matches!(&bytes[..2], [0, 0xc0] | [0x20, 0xc0]) { return Err("expected AGX jump".into()); }
        bytes[2..].copy_from_slice(&delta.to_le_bytes());
        Ok(())
    }

    pub fn device(&mut self, store: bool, data: Register, base_uniform: u8, index: Register, count: u8) -> Result<(), String> {
        if base_uniform % 2 != 0 || !matches!(count, 1..=4) || u16::from(data.0) + u16::from(count) > 128 {
            return Err("invalid AGX device memory operands".into());
        }
        let base = u128::from(base_uniform) * 2;
        if base >= 256 { return Err("device base exceeds uniform address field".into()); }
        let off = index.half();
        self.emit((if store { 0x45 } else { 5 }) | 2 << 7 | (data.half() & 63) << 10 | (data.half() >> 6) << 40
            | (base & 15) << 16 | (base >> 4) << 36 | (off & 15) << 20 | (off >> 4) << 32
            | 0xe << 24 | 3 << 46 | 1 << 49 | ((1u128 << count) - 1) << 52, 8);
        Ok(())
    }

    pub fn st_var(&mut self, r: Register, slot: u8, last: bool) {
        let slot = u128::from(slot);
        self.emit(0x8080_0011 | dst(r, false, 24) | (slot & 63) << 16
            | (slot >> 6) << 26 | u128::from(last) << 7, 4);
    }

    pub fn iter(&mut self, d: Register, cf: u8, perspective: bool) {
        let cf = u128::from(cf);
        self.emit((if perspective { 0x8061 } else { 0x8021 }) | dst(d, true, 56)
            | (cf & 63) << 16 | (cf >> 6) << 58 | 1 << 30, 8);
    }

    pub fn sample(&mut self, d: Register, coord: Register, texture: u8, sampler: u8) -> Result<(), String> {
        if d.0 > 124 || coord.0 > 126 { return Err("texture register tuple crosses r127".into()); }
        let (t, s) = (u128::from(texture), u128::from(sampler));
        self.emit(0x8031 | dst(d, true, 72) | (coord.half() & 63) << 16 | (coord.half() >> 6) << 74
            | (t & 63) << 32 | (t >> 6) << 78 | (s & 63) << 56 | (s >> 6) << 92
            | 0x62 << 40 | 15 << 48, 12);
        Ok(())
    }

    pub fn tile(&mut self, load: bool, rgba: Register, format: TileFormat) -> Result<(), String> {
        if rgba.0 > 124 { return Err("tile register tuple crosses r127".into()); }
        self.emit((if load { 0x49 | (1 << 35) } else { 9 }) | dst(rgba, true, 60)
            | format.agx2_code()? << 24 | 15 << 36 | 63 << 42 | 3 << 56, 8);
        Ok(())
    }

    pub fn discard(&mut self) {
        // Remove all samples covered by the active lanes.
        self.emit(0x0380_7fc1, 4);
    }
    pub fn wait(&mut self) { self.emit(0x38, 2); }
    pub fn pixwait(&mut self) { self.emit(0xc48, 4); }

    pub fn finish(mut self) -> Vec<u8> {
        self.emit(0x88, 2);
        while self.position() % 128 != 0 { self.emit(8, 2); }
        self.bytes
    }

    /// The clear USC binds four f32 components at u2 through u5.
    pub fn background(format: TileFormat) -> Result<Vec<u8>, String> {
        let mut p = Self::default();
        for i in 0..4 { p.copy(Register(i), Source::Uniform(2 + i)); }
        p.tile(false, Register(0), format)?;
        Ok(p.finish())
    }

    /// The end-of-tile USC binds the destination PBE descriptor at ts0.
    pub fn end_of_tile(format: TileFormat) -> Result<Vec<u8>, String> {
        let mut p = Self::default();
        p.mov_imm(Register(0), 0);
        let fmt = format.agx2_code()?;
        p.emit(0xb1 | 1 << 15 | 1 << 31 | 0x4a << 40 | 1 << 67
            | (fmt & 1) << 8 | (fmt >> 1) << 64, 10);
        Ok(p.finish())
    }
}

/// Validate the instruction boundaries, direct branches, and executable/padding
/// boundary of a cached draw stage in the compiler's instruction subset.
pub(crate) fn validate_stage(bytes: &[u8]) -> Result<(), String> {
    let mut starts = Vec::new();
    let mut targets = Vec::new();
    let mut at = 0;
    while let Some(header) = bytes.get(at..).and_then(|b| b.get(..2)) {
        let h = u16::from_le_bytes([header[0], header[1]]);
        let long = (h >> 15) as usize;
        starts.push(at);
        if h == 0x88 {
            if bytes[at+2..].chunks_exact(2).any(|w| w != [8,0]) { return Err("invalid AGX trap padding".into()); }
            for target in targets {
                if starts.binary_search(&target).is_err() { return Err("AGX jump outside an instruction boundary".into()); }
            }
            return Ok(());
        }
        let len = match (h, header[0] & 0x7f) {
            (0xc000 | 0xc020, _) => {
                let field = bytes.get(at+2..at+6).ok_or("truncated AGX jump")?;
                let delta = i32::from_le_bytes(field.try_into().unwrap());
                targets.push(at.checked_add_signed(delta as isize).ok_or("AGX jump overflow")?);
                6
            }
            (_, 0x62) => 4 + 2 * usize::from(h & 0x100 != 0) + 2 * long,
            (_, 0x38) => 2,
            (_, 0x48 | 0x11 | 0x41) => 4,
            (_, 0x42 | 0x52 | 0x3e | 0x7e) => 6,
            (_, 0x02 | 0x12) => 8 + 2 * long,
            (_, 0x0e | 0x1e | 0x2e) => 8,
            (_, 0x05 | 0x45) => {
                let length_byte = *bytes.get(at+5).ok_or("truncated AGX memory instruction")?;
                6 + 2 * usize::from(length_byte >> 7)
            }
            (_, 0x09 | 0x49) => 8 + 2 * long,
            (_, 0x21 | 0x61) => 4 + 4 * long,
            (_, 0x31) if header[0] & 0x80 != 0 => 6 + 4 * long, // imgwblk
            (_, 0x31) => 8 + 4 * long,
            (_, op) => match op & 0x3f {
                0x0a | 0x1a | 0x2a => 4 + 2 * long,
                0x3a => 6 + 2 * long,
                _ => return Err(format!("unknown AGX opcode at byte {at}")),
            },
        };
        at += len;
    }
    Err("AGX stage ends without stop".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tile_programs_match_g16g_milestones() {
        let bg = Program::background(TileFormat::Unorm8).unwrap();
        assert_eq!(&bg[..34], &[
            0x7e,1,0x84,9,0x80,0, 0x7e,5,0x86,9,0x80,0,
            0x7e,9,0x88,9,0x80,0, 0x7e,13,0x8a,9,0x80,0,
            9,1,0,4,0xf0,0xfc,0,3, 0x88,0]);
        let eot = Program::end_of_tile(TileFormat::Unorm8).unwrap();
        assert_eq!(&eot[..18], &[0x62,1,0,0,0,0, 0xb1,0x80,0,0x80,0,0x4a,0,0,0xa,0, 0x88,0]);
        assert!(eot[18..].chunks_exact(2).all(|w| w == [8,0]));
        assert!(Program::background(TileFormat::F16x4).is_err());
    }

    #[test]
    fn tile_format_tags_round_trip() {
        for f in TileFormat::ALL {
            assert_eq!(TileFormat::from_tag(f as u8), Some(f));
        }
        assert_eq!(TileFormat::ALL.map(TileFormat::words), [1, 1, 1, 1, 2, 1, 4]);
        assert_eq!(TileFormat::from_tag(0), None);
    }

    #[test]
    fn extended_registers_and_backward_jump() {
        let mut p = Program::default();
        p.mov_imm(Register(32), 0x1234_5678);
        let at = p.jump(true);
        p.resolve(at, 0).unwrap();
        let code = p.finish();
        assert_eq!(&code[..8], &[0x62,0x81,0x78,0x56,0x34,0x12,0,0x10]);
        assert_eq!(&code[8..14], &[0,0xc0,0xf8,0xff,0xff,0xff]);
        assert!(Register::new(128).is_err());
    }
}
