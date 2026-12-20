//! VideoCore VII QPU instruction operands and slot layouts.
//! See docs/hw-specs/rpi5-v3d-71-qpu-isa.md §§2–3.

pub const VERSION: u8 = 71;

/// Immediate values are raw bits. In particular index 40, not 1, denotes 1.0.
pub const fn small_imm(index: u8) -> Option<u32> {
    match index {
        0..=15 => Some(index as u32),
        16..=31 => Some((index as i32 - 32) as u32),
        32..=47 => Some((index as u32 + 87) << 23),
        _ => None,
    }
}

pub const fn small_imm_index(bits: u32) -> Option<u8> {
    match bits {
        0..=15 | 0xffff_fff0..=u32::MAX => Some((bits & 31) as u8),
        0x3b80_0000..=0x4300_0000 if bits & 0x7f_ffff == 0 => Some((bits >> 23) as u8 - 87),
        _ => None,
    }
}

macro_rules! field {
    ($name:ident { $($item:ident = $code:literal),+ $(,)? }) => {
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        #[repr(u8)]
        pub enum $name { $($item = $code),+ }

        impl TryFrom<u8> for $name {
            type Error = &'static str;
            fn try_from(code: u8) -> Result<Self, Self::Error> {
                match code {
                    $($code => Ok(Self::$item),)+
                    _ => Err(concat!("invalid ", stringify!($name), " field")),
                }
            }
        }
    };
}

field!(Magic {
    Reserved0 = 0, Reserved1 = 1, Reserved2 = 2, Reserved3 = 3, Reserved4 = 4,
    Quad = 5, Nop = 6, Tlb = 7, Tlbu = 8, Unifa = 9, Tmul = 10, Tmud = 11,
    Tmua = 12, Tmuau = 13, Vpm = 14, Vpmu = 15, Sync = 16, Syncu = 17, Syncb = 18,
    Reserved19 = 19, Reserved20 = 20, Reserved21 = 21, Reserved22 = 22,
    Reserved23 = 23, Reserved24 = 24, Reserved25 = 25, Reserved26 = 26,
    Reserved27 = 27, Reserved28 = 28, Reserved29 = 29, Reserved30 = 30, Reserved31 = 31,
    Tmuc = 32, Tmus = 33, Tmut = 34, Tmur = 35, Tmui = 36, Tmub = 37,
    Tmudref = 38, Tmuoff = 39, Tmuscm = 40, Tmusf = 41, Tmuslod = 42,
    Tmuhs = 43, Tmuhscm = 44, Tmuhsf = 45, Tmuhslod = 46,
    Reserved47 = 47, Reserved48 = 48, Reserved49 = 49, Reserved50 = 50,
    Reserved51 = 51, Reserved52 = 52, Reserved53 = 53, Reserved54 = 54, Rep = 55,
    Reserved56 = 56, Reserved57 = 57, Reserved58 = 58, Reserved59 = 59,
    Reserved60 = 60, Reserved61 = 61, Reserved62 = 62, Reserved63 = 63,
});

impl Magic {
    pub const fn reserved(self) -> bool {
        matches!(self as u8, 0..=4 | 19..=31 | 47..=54 | 56..=63)
    }

    pub const fn consumes_uniform(self) -> bool {
        matches!(self, Self::Tlbu | Self::Tmuau | Self::Vpmu | Self::Syncu)
    }
}

field!(Sig {
    None = 0, Thrsw = 1, Ldunif = 2, ThrswLdunif = 3, Ldtmu = 4, ThrswLdtmu = 5,
    LdtmuLdunif = 6, ThrswLdtmuLdunif = 7, Ldvary = 8, ThrswLdvary = 9,
    LdvaryLdunif = 10, ThrswLdvaryLdunif = 11, Ldunifrf = 12, ThrswLdunifrf = 13,
    SmallImmA = 14, SmallImmB = 15, Ldtlb = 16, Ldtlbu = 17, Wrtmuc = 18,
    ThrswWrtmuc = 19, LdvaryWrtmuc = 20, ThrswLdvaryWrtmuc = 21, Ucb = 22,
    Reserved23 = 23, Ldunifa = 24, Ldunifarf = 25, LdtmuWrtmuc = 26,
    ThrswLdtmuWrtmuc = 27, Reserved28 = 28, Reserved29 = 29, SmallImmC = 30, SmallImmD = 31,
});

impl Sig {
    pub const fn reserved(self) -> bool {
        matches!(self as u8, 23 | 28 | 29)
    }
    pub const fn writes_address(self) -> bool {
        matches!(self as u8, 4..=13 | 16 | 17 | 20 | 21 | 25..=27)
    }
    pub const fn writes_rf0(self) -> bool {
        self.ldunif() || self.ldvary() || matches!(self, Self::Ldunifa)
    }
    pub const fn thrsw(self) -> bool {
        matches!(self as u8, 1 | 3 | 5 | 7 | 9 | 11 | 13 | 19 | 21 | 27)
    }
    pub const fn ldunif(self) -> bool {
        matches!(self as u8, 2 | 3 | 6 | 7 | 10 | 11)
    }
    pub const fn ldvary(self) -> bool {
        matches!(self as u8, 8..=11 | 20 | 21)
    }
    pub const fn ldtmu(self) -> bool {
        matches!(self as u8, 4..=7 | 26 | 27)
    }
    pub const fn wrtmuc(self) -> bool {
        matches!(self as u8, 18..=21 | 26 | 27)
    }
    pub const fn immediate(self) -> bool {
        matches!(self as u8, 14 | 15 | 30 | 31)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Dst {
    Rf(u8),
    Magic(Magic),
}

impl Dst {
    pub const NONE: Self = Self::Magic(Magic::Nop);
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Src {
    None,
    Rf(u8),
    /// Index in the 48-entry constant table. The signal follows the operand.
    Imm(u8),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Unpack {
    None, Abs, Low, High, Sat, Nsat, Max0, Ff, Ll, Hh, Swp, Ul, Uh, Il, Ih,
}

field!(Pack { None = 0, Low = 1, High = 2 });

field!(Predicate { Ifa = 0, Ifb = 1, Ifna = 2, Ifnb = 3 });
field!(Flag {
    Pushz = 1, Pushn = 2, Pushc = 3,
    Andz = 4, Andnz = 5, Nornz = 6, Norz = 7,
    Andn = 8, Andnn = 9, Nornn = 10, Norn = 11,
    Andc = 12, Andnc = 13, Nornc = 14, Norc = 15,
});

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Action {
    None,
    If(Predicate),
    Set(Flag),
}

/// Both ALU slots share one 7-bit control field.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Cond(pub u8);

impl Cond {
    pub const NONE: Self = Self(0);
    pub const PUSHZ: Self = Self(1);
    pub const PUSHN: Self = Self(2);
    pub const PUSHC: Self = Self(3);
    pub const IFA: Self = Self(0x20);
    pub const IFB: Self = Self(0x24);
    pub const IFNA: Self = Self(0x28);
    pub const IFNB: Self = Self(0x2c);

    pub fn new(add: Action, mul: Action) -> Result<Self, &'static str> {
        use Action::*;
        let bits = match (add, mul) {
            (None, None) => 0,
            (Set(a), None) => a as u8,
            (None, Set(m)) => 0x10 | m as u8,
            (If(a), None) => 0x20 | (a as u8) << 2,
            (None, If(m)) => 0x30 | (m as u8) << 2,
            (If(a), Set(m)) if (m as u8) < 4 => 0x20 | (a as u8) << 2 | m as u8,
            (Set(a), If(m)) if (a as u8) < 4 => 0x30 | (m as u8) << 2 | a as u8,
            (If(a), If(m)) => 0x40 | (m as u8) << 4 | a as u8,
            (Set(a), If(m)) => 0x40 | (m as u8) << 4 | a as u8,
            _ => return Err("unencodable ALU flag combination"),
        };
        Ok(Self(bits))
    }

    pub fn actions(self) -> Result<(Action, Action), &'static str> {
        use Action::*;
        let flag = |n| match n {
            0 => Ok(None),
            n => Flag::try_from(n).map(Set),
        };
        let pred = |n| Predicate::try_from(n & 3).map(If);
        let x = self.0;
        Ok(match x {
            0..=15 => (flag(x)?, None),
            17..=31 => (None, flag(x & 15)?),
            32..=47 => (pred(x >> 2)?, flag(x & 3)?),
            48..=63 => (flag(x & 3)?, pred(x >> 2)?),
            64..=127 if x & 12 == 0 => (pred(x)?, pred(x >> 4)?),
            64..=127 => (flag(x & 15)?, pred(x >> 4)?),
            _ => return Err("reserved ALU condition"),
        })
    }
}

field!(BranchCond { Always = 0, A0 = 2, Na0 = 3, Alla = 4, Anyna = 5, Anya = 6, Allna = 7 });
field!(BranchTarget { Abs = 0, Rel = 1, Lr = 2, Regfile = 3 });
field!(Msfign { None = 0, P = 1, Q = 2 });

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Branch {
    /// Byte offset, two's complement for a PC-relative branch.
    pub offset: u32,
    pub cond: BranchCond,
    pub msfign: Msfign,
    pub bdi: BranchTarget,
    pub bdu: Option<BranchTarget>,
    pub raddr_a: u8,
}

impl Branch {
    pub const fn relative(offset: i32, cond: BranchCond) -> Self {
        Self {
            offset: offset as u32,
            cond,
            msfign: Msfign::None,
            bdi: BranchTarget::Rel,
            bdu: None,
            raddr_a: 0,
        }
    }
}

// Fixed-format slots share their encoding and decoding table. Variable-format
// entries carry pack/unpack, operand-order, or VPM direction bits.
macro_rules! operations {
    ($name:ident {
        zero: $($zero:ident = ($z:literal, $zs:literal)),*;
        unary: $($one:ident = ($u:literal, $us:literal)),*;
        binary: $($two:ident = $b:literal),*;
        variable: $($var:ident = $arity:literal),*;
    }) => {
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        pub enum $name { $($zero,)* $($one,)* $($two,)* $($var,)* }

        impl $name {
            pub const fn arity(self) -> u8 {
                match self {
                    $(Self::$zero => 0,)*
                    $(Self::$one => 1,)*
                    $(Self::$two => 2,)*
                    $(Self::$var => $arity,)*
                }
            }

            pub(crate) const fn fixed(self) -> Option<(u8, u8)> {
                match self {
                    $(Self::$zero => Some(($z, $zs)),)*
                    $(Self::$one => Some(($u, $us)),)*
                    $(Self::$two => Some(($b, 0)),)*
                    _ => None,
                }
            }

            pub(crate) const fn from_fixed(op: u8, sub: u8) -> Option<Self> {
                match (op, sub) {
                    $(($z, $zs) => Some(Self::$zero),)*
                    $(($u, $us) => Some(Self::$one),)*
                    $(($b, _) => Some(Self::$two),)*
                    _ => None,
                }
            }
        }
    };
}

operations!(Add {
    zero:
        Nop = (187,0), Tidx = (187,1), Eidx = (187,2), Lr = (187,3),
        Vfla = (187,4), Vflna = (187,5), Vflb = (187,6), Vflnb = (187,7),
        Xcd = (187,8), Ycd = (187,9), Msf = (187,10), Revf = (187,11),
        Iid = (187,12), Sampid = (187,13), Barrierid = (187,14),
        Tmuwt = (187,15), Vpmwt = (187,16), Flafirst = (187,17), Flnafirst = (187,18),
        SetnnmodeUu = (187,48), SetnnmodeSu = (187,49),
        SetnnmodeUs = (187,50), SetnnmodeSs = (187,51);
    unary:
        Not = (186,0), Neg = (186,1), Flapush = (186,2), Flbpush = (186,3),
        Flpop = (186,4), Clz = (186,5), Setmsf = (186,6), Setrevf = (186,7),
        Ldvpmp = (188,2), Recip = (188,32), Rsqrt = (188,33), Exp = (188,34),
        Log = (188,35), Sin = (188,36), Rsqrt2 = (188,37),
        Ballot = (188,38), Bcastf = (188,39), Alleq = (188,40), Allfeq = (188,41),
        Vfmov = (191,0), Vfabs = (191,5), Vfneg = (191,10), Vfnab = (191,15);
    binary:
        Add = 56, Sub = 60, Min = 120, Max = 121, Umin = 122, Umax = 123,
        Shl = 124, Shr = 125, Asr = 126, Ror = 127, And = 181, Or = 182,
        Xor = 183, Vadd = 184, Vsub = 185, Vpack = 247, V8pack = 248,
        V10pack = 250, V11fpack = 251, Rotq = 252, Rot = 253, Shuffle = 254;
    variable:
        Fadd = 2, Faddnf = 2, Fmin = 2, Fmax = 2, Fsub = 2, Fcmp = 2,
        Vfadd = 2, Vfsub = 2, Vfmin = 2, Vfmax = 2, Vfcmp = 2, Vfpack = 2,
        LdvpmvIn = 1, LdvpmvOut = 1, LdvpmdIn = 1, LdvpmdOut = 1,
        LdvpmgIn = 2, LdvpmgOut = 2, Stvpmv = 2, Stvpmd = 2, Stvpmp = 2,
        Fround = 1, Ftrunc = 1, Ffloor = 1, Fceil = 1,
        Ftoin = 1, Ftoiz = 1, Ftouz = 1, Ftoc = 1, Fdx = 1, Fdy = 1,
        Itof = 1, Utof = 1, Fmov = 1, Mov = 1, Fxcd = 0, Fycd = 0;
});

impl Add {
    pub const fn sfu(self) -> bool {
        use self::Add::*;
        matches!(self, Recip | Rsqrt | Exp | Log | Sin | Rsqrt2 | Ballot | Bcastf
            | Alleq | Allfeq | Rotq | Rot | Shuffle)
    }

    pub const fn vpm_load(self) -> bool {
        use self::Add::*;
        matches!(self, LdvpmvIn | LdvpmvOut | LdvpmdIn | LdvpmdOut | Ldvpmp | LdvpmgIn | LdvpmgOut)
    }

    pub const fn vpm_store(self) -> bool {
        matches!(self, Self::Stvpmv | Self::Stvpmd | Self::Stvpmp)
    }

    pub const fn has_dst(self) -> bool {
        use self::Add::*;
        !self.vpm_store() && !matches!(self, Nop | Tmuwt | Vpmwt
            | SetnnmodeUu | SetnnmodeSu | SetnnmodeUs | SetnnmodeSs)
    }
}

operations!(Mul {
    zero: Nop = (14,63);
    unary:
        Ftounorm16 = (14,32), Ftosnorm16 = (14,33), Vftounorm8 = (14,34), Vftosnorm8 = (14,35),
        Funpackunormlo = (14,36), Funpackunormhi = (14,37),
        Funpacksnormlo = (14,38), Funpacksnormhi = (14,39),
        Vftounorm10lo = (14,48), Vftounorm10hi = (14,49);
    binary:
        Add = 1, Sub = 2, Umul24 = 3, Smul24 = 9, Multop = 10, V8dot = 11;
    variable: Fmul = 2, Vfmul = 2, Fmov = 1, Mov = 1;
});

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Slot<T> {
    pub op: T,
    pub dst: Dst,
    pub a: Src,
    pub b: Src,
    pub unpack_a: Unpack,
    pub unpack_b: Unpack,
    pub pack: Pack,
}

impl<T> Slot<T> {
    pub const fn new(op: T, dst: Dst, a: Src, b: Src) -> Self {
        Self { op, dst, a, b, unpack_a: Unpack::None, unpack_b: Unpack::None, pack: Pack::None }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Alu {
    pub add: Slot<Add>,
    pub mul: Slot<Mul>,
    /// Non-immediate signal. Use Src::Imm for a small immediate.
    pub sig: Sig,
    pub sig_dst: Option<Dst>,
    pub cond: Cond,
}

impl Default for Alu {
    fn default() -> Self {
        Self {
            add: Slot::new(Add::Nop, Dst::NONE, Src::None, Src::None),
            mul: Slot::new(Mul::Nop, Dst::NONE, Src::None, Src::None),
            sig: Sig::None,
            sig_dst: None,
            cond: Cond::NONE,
        }
    }
}

impl Alu {
    pub fn add(mut self, op: Add, dst: Dst, a: Src, b: Src) -> Self {
        self.add = Slot::new(op, dst, a, b);
        self
    }

    pub fn mul(mut self, op: Mul, dst: Dst, c: Src, d: Src) -> Self {
        self.mul = Slot::new(op, dst, c, d);
        self
    }

    pub fn signal(mut self, sig: Sig, dst: Option<Dst>) -> Self {
        self.sig = sig;
        self.sig_dst = dst;
        self
    }

    pub fn flags(mut self, cond: Cond) -> Self {
        self.cond = cond;
        self
    }

    pub fn sources(self) -> [Src; 4] {
        [self.add.a, self.add.b, self.mul.a, self.mul.b]
    }

    /// Explicit write destinations. For the implicit rf0 write see Sig::writes_rf0.
    pub fn destinations(self) -> [Dst; 3] {
        [self.add.dst, self.mul.dst, self.sig_dst.unwrap_or(Dst::NONE)]
    }

    /// Clear lane coverage via setmsf with an immediate zero (§4.2 C).
    pub fn clrmsf(cond: Cond) -> Self {
        Self::default().add(Add::Setmsf, Dst::NONE, Src::Imm(0), Src::None).flags(cond)
    }

    /// Set dot-product signedness before v8dot. The mode persists across operations.
    pub fn sdot(dst: Dst, a: Src, b: Src) -> [Self; 2] {
        [Self::default().add(Add::SetnnmodeSs, Dst::NONE, Src::None, Src::None),
         Self::default().mul(Mul::V8dot, dst, a, b)]
    }

    pub fn udot(dst: Dst, a: Src, b: Src) -> [Self; 2] {
        [Self::default().add(Add::SetnnmodeUu, Dst::NONE, Src::None, Src::None),
         Self::default().mul(Mul::V8dot, dst, a, b)]
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Instruction {
    Alu(Alu),
    Branch(Branch),
}
