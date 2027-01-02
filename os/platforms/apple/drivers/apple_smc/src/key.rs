//! Four-character SMC keys, their type codes and value decoding.

/// A key: four ASCII characters packed big-endian (`'T'` in bits 31:24), as the SMC protocol
/// carries them in bits 63:32 of a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SmcKey(pub u32);

impl SmcKey {
    pub const fn new(name: &[u8; 4]) -> Self {
        Self(u32::from_be_bytes(*name))
    }
    pub const fn bytes(self) -> [u8; 4] {
        self.0.to_be_bytes()
    }
    /// `F<n><suffix>`-style keys with one decimal digit at position `at` (fans: `F0Ac`, ...).
    pub const fn with_digit(name: &[u8; 4], at: usize, n: u8) -> Option<Self> {
        if n > 9 || at > 3 {
            return None;
        }
        let mut b = *name;
        b[at] = b'0' + n;
        Some(Self::new(&b))
    }
    pub const fn starts_with(self, prefix: &[u8; 2]) -> bool {
        let b = self.bytes();
        b[0] == prefix[0] && b[1] == prefix[1]
    }
}

pub const KEY_COUNT: SmcKey = SmcKey::new(b"#KEY");
pub const FAN_COUNT: SmcKey = SmcKey::new(b"FNum");
pub const BATTERY_VOLTAGE: SmcKey = SmcKey::new(b"B0AV");
/// Battery charge in percent.
pub const BATTERY_PERCENT: SmcKey = SmcKey::new(b"BUIC");
pub const BATTERY_FULL: SmcKey = SmcKey::new(b"BSFC");
pub const MINUTES_TO_EMPTY: SmcKey = SmcKey::new(b"B0TE");
pub const MINUTES_TO_FULL: SmcKey = SmcKey::new(b"B0TF");
/// Non-zero while external power is online.
pub const EXTERNAL_POWER: SmcKey = SmcKey::new(b"CHIS");
pub const ADAPTER_MILLIVOLTS: SmcKey = SmcKey::new(b"AC-n");
pub const ADAPTER_MILLIAMPS: SmcKey = SmcKey::new(b"AC-i");
pub const ADAPTER_MILLIWATTS: SmcKey = SmcKey::new(b"ACPW");
/// 64-bit charge status mask.
pub const CHARGE_STATUS: SmcKey = SmcKey::new(b"CHNC");
pub const CHARGE_CONTROL: SmcKey = SmcKey::new(b"CH0C");
/// System event: writing a command ("offw", "rest", ...) acts on the whole machine.
pub const SYSTEM_EVENT: SmcKey = SmcKey::new(b"MBSE");
/// The cause the SMC recorded for the last shutdown (read-only diagnostics).
pub const SHUTDOWN_CAUSE: SmcKey = SmcKey::new(b"MSSD");
pub const CMD_POWER_OFF: u32 = u32::from_be_bytes(*b"offw");
pub const CMD_RESTART: u32 = u32::from_be_bytes(*b"rest");

/// The SMC's type codes for the values this driver decodes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SmcType {
    Flt,
    Ui8,
    Ui16,
    Ui32,
    Ui64,
    Si8,
    Si16,
    Si32,
    Flag,
    /// Signed 8.8 fixed point.
    Sp78,
    /// Signed 48.16 fixed point.
    Ioft,
    /// Four ASCII characters (e.g. `MBSE` commands).
    Ch8,
    Other(u32),
}

impl SmcType {
    pub const fn from_code(code: u32) -> Self {
        match &code.to_be_bytes() {
            b"flt " => SmcType::Flt,
            b"ui8 " => SmcType::Ui8,
            b"ui16" => SmcType::Ui16,
            b"ui32" => SmcType::Ui32,
            b"ui64" => SmcType::Ui64,
            b"si8 " => SmcType::Si8,
            b"si16" => SmcType::Si16,
            b"si32" => SmcType::Si32,
            b"flag" => SmcType::Flag,
            b"sp78" => SmcType::Sp78,
            b"ioft" => SmcType::Ioft,
            b"ch8*" | b"hex_" => SmcType::Ch8,
            _ => SmcType::Other(code),
        }
    }
    pub const fn code(self) -> u32 {
        u32::from_be_bytes(*match self {
            SmcType::Flt => b"flt ",
            SmcType::Ui8 => b"ui8 ",
            SmcType::Ui16 => b"ui16",
            SmcType::Ui32 => b"ui32",
            SmcType::Ui64 => b"ui64",
            SmcType::Si8 => b"si8 ",
            SmcType::Si16 => b"si16",
            SmcType::Si32 => b"si32",
            SmcType::Flag => b"flag",
            SmcType::Sp78 => b"sp78",
            SmcType::Ioft => b"ioft",
            SmcType::Ch8 => b"ch8*",
            SmcType::Other(code) => return code,
        })
    }
}

/// `SMC_GET_KEY_INFO`'s answer: 6 bytes (size, type code, flags).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyInfo {
    pub size: u8,
    pub ty: SmcType,
    pub flags: u8,
}

impl KeyInfo {
    pub const LEN: usize = 6;
    pub const FLAG_WRITABLE: u8 = 1 << 6;
    pub const FLAG_READABLE: u8 = 1 << 7;

    pub fn decode(b: &[u8; 6]) -> Self {
        Self { size: b[0], ty: SmcType::from_code(u32::from_be_bytes([b[1], b[2], b[3], b[4]])), flags: b[5] }
    }
    pub fn encode(&self) -> [u8; 6] {
        let c = self.ty.code().to_be_bytes();
        [self.size, c[0], c[1], c[2], c[3], self.flags]
    }

    /// `bytes` as a non-negative whole number, read by this key's own type and width.
    /// `None` for a short read, the all-ones "unavailable" pattern, a negative or non-finite
    /// value, or a type that is not a number.
    pub fn quantity(&self, bytes: &[u8]) -> Option<u64> {
        match SmcValue::decode(self.ty, self.available(bytes)?) {
            SmcValue::Unsigned(v) => Some(v),
            SmcValue::Flag(v) => Some(u64::from(v)),
            v => u64::try_from(v.milli(self.ty)?).ok().map(|m| m / 1000),
        }
    }

    /// `bytes` as a yes/no value of any width: set when any byte is non-zero, whatever the byte
    /// order. `None` for a short read, all ones, or a type that is not an integer, flag or
    /// byte string.
    pub fn is_set(&self, bytes: &[u8]) -> Option<bool> {
        let bytes = self.available(bytes)?;
        match self.ty {
            SmcType::Flt | SmcType::Sp78 | SmcType::Ioft | SmcType::Other(_) => None,
            SmcType::Ch8 => Some(bytes.iter().any(|&b| b != 0)),
            ty => match SmcValue::decode(ty, bytes) {
                SmcValue::Raw(..) => None,
                _ => Some(bytes.iter().any(|&b| b != 0)),
            },
        }
    }

    /// The whole value, unless the read was short or every bit is one.
    fn available<'a>(&self, bytes: &'a [u8]) -> Option<&'a [u8]> {
        (!bytes.is_empty() && bytes.len() == usize::from(self.size) && bytes.iter().any(|&b| b != 0xff)).then_some(bytes)
    }
}

/// A decoded value. Numbers are little-endian on Apple Silicon's SMC.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SmcValue {
    Unsigned(u64),
    Signed(i64),
    Float(f32),
    Flag(bool),
    Chars(u32),
    Raw([u8; 8], u8),
}

impl SmcValue {
    /// Decodes `bytes` (the key's size) as `ty`; Raw when the size does not fit the type.
    pub fn decode(ty: SmcType, bytes: &[u8]) -> Self {
        let mut le = [0u8; 8];
        let n = bytes.len().min(8);
        le[..n].copy_from_slice(&bytes[..n]);
        let u = u64::from_le_bytes(le);
        match (ty, bytes.len()) {
            (SmcType::Flt, 4) => SmcValue::Float(f32::from_bits(u as u32)),
            (SmcType::Ui8, 1) | (SmcType::Ui16, 2) | (SmcType::Ui32, 4) | (SmcType::Ui64, 8) => SmcValue::Unsigned(u),
            (SmcType::Si8, 1) => SmcValue::Signed(i64::from(u as u8 as i8)),
            (SmcType::Si16, 2) => SmcValue::Signed(i64::from(u as u16 as i16)),
            (SmcType::Si32, 4) => SmcValue::Signed(i64::from(u as u32 as i32)),
            (SmcType::Flag, 1) => SmcValue::Flag(u != 0),
            (SmcType::Sp78, 2) => SmcValue::Signed(i64::from(u as u16 as i16)),
            (SmcType::Ioft, 8) => SmcValue::Signed(u as i64),
            (SmcType::Ch8, 4) => SmcValue::Chars(u32::from_be_bytes([le[0], le[1], le[2], le[3]])),
            _ => SmcValue::Raw(le, n as u8),
        }
    }

    /// The value in thousandths (temperatures in m°C, RPM in milli-RPM), for numeric types.
    /// `ty` says how fixed-point integers scale.
    pub fn milli(self, ty: SmcType) -> Option<i64> {
        match (self, ty) {
            (SmcValue::Float(f), _) => f.is_finite().then_some((f * 1000.0) as i64),
            (SmcValue::Signed(v), SmcType::Sp78) => Some(v * 1000 / 256),
            (SmcValue::Signed(v), SmcType::Ioft) => Some(((i128::from(v) * 1000) >> 16) as i64),
            (SmcValue::Signed(v), _) => Some(v * 1000),
            (SmcValue::Unsigned(v), _) => i64::try_from(v).ok()?.checked_mul(1000),
            _ => None,
        }
    }
}
