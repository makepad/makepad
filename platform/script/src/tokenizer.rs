use relax_api::relax_api;
// Makepad script streaming tokenizer

use crate::colorhex::hex_bytes_to_u32;
use crate::heap::*;
use crate::makepad_live_id::LiveId;
use crate::makepad_live_id_macros::*;
use crate::value::*;
use crate::units::{UnitIx, UnitTable};

#[relax_api(plain, run)]
#[repr(C, u8)]
#[derive(Copy, Clone, Debug)]
pub enum ScriptToken {
    End,
    StreamEnd,
    Identifier(LiveId),
    Operator(LiveId),
    Separator(LiveId),
    OpenCurly,
    CloseCurly,
    OpenRound,
    CloseRound,
    OpenSquare,
    CloseSquare,
    StringUnfinished,
    String(ScriptValue),
    F32(f32),
    U32(u32),
    I32(i32),
    F16(f32),
    F64(f64),
    U40(u64),
    Color(u32),
    RustValue(u32),
    U8(u8),
    I8(i8),
    U16(u16),
    I16(i16),
    U64(u64),
    I64(i64),
    /// An unsuffixed integer above the 40 bits a `U40` holds (`0xffff_ffff_ffff`).
    AbstractU64(u64),
    /// The magnitude of a signed type's minimum (`128i8`): valid only right after a unary `-`.
    NegMinInt(MinIntKind),
    /// A malformed number literal (`0x`, `0b2`, `1e`, `256u8`): the parser reports it.
    InvalidNumber(InvalidNumberKind),
}

#[relax_api(plain, run)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScriptTokenTag { End, StreamEnd, Identifier, Operator, Separator, OpenCurly, CloseCurly, OpenRound, CloseRound, OpenSquare, CloseSquare, StringUnfinished, String, F32, U32, I32, F16, F64, U40, Color, RustValue, U8, I8, U16, I16, U64, I64, AbstractU64, NegMinInt, InvalidNumber }

/// The signed type whose minimum a `NegMinInt` magnitude (`iN::MAX + 1`) negates to.
#[relax_api(plain, run)]
#[repr(u8)]
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum MinIntKind { I8, I16, I32, I64 }

impl MinIntKind {
    /// The Rust type the literal was written with.
    pub fn type_name(self) -> &'static str {
        match self { Self::I8 => "i8", Self::I16 => "i16", Self::I32 => "i32", Self::I64 => "i64" }
    }
    /// The magnitude `iN::MAX + 1` the token holds.
    pub fn magnitude(self) -> u64 {
        match self { Self::I8 => 1 << 7, Self::I16 => 1 << 15, Self::I32 => 1 << 31, Self::I64 => 1 << 63 }
    }
}

/// Why a number literal is malformed.
#[relax_api(plain, run)]
#[repr(u8)]
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum InvalidNumberKind {
    /// `0x`, `0x_`, `0b`, `0o`: a radix prefix with no digit.
    EmptyDigits,
    /// `0b2`, `0o9`: a digit outside the radix.
    InvalidDigit,
    /// `1e`, `1e+`, `1e-`: an exponent with no digit.
    IncompleteExponent,
    /// `0x10.5`, `0b10.1`: a radix literal has no fraction.
    RadixFloat,
    /// `0x10h`, `0b10f32`, `0o7f64`: a radix literal is an integer.
    FloatSuffixOnRadix,
    /// `1.5u32`, `1e3i64`: a fraction or exponent with an integer type.
    IntSuffixOnFloat,
    /// `0x10z`, `0x10px`, `0b10u128`: no type or unit of that name.
    InvalidSuffix,
    /// `256u8`, `0x1_0000_0000u32`, `0x1_0000_0000_0000_0000`: too large for its type.
    Overflow,
}

impl InvalidNumberKind {
    /// What is wrong, for an error its author sees.
    pub fn message(self) -> &'static str {
        match self {
            Self::EmptyDigits => "a radix prefix with no digits",
            Self::InvalidDigit => "invalid digit in number literal",
            Self::IncompleteExponent => "an exponent with no digits",
            Self::RadixFloat => "a hex, binary or octal literal can't have a fraction",
            Self::FloatSuffixOnRadix => "a hex, binary or octal literal can't have a float type",
            Self::IntSuffixOnFloat => "a number with a fraction or exponent can't have an integer type",
            Self::InvalidSuffix => "invalid suffix on number literal",
            Self::Overflow => "integer literal overflows its type",
        }
    }
}

impl ScriptToken {
    pub fn number_f64(&self) -> Option<f64> {
        match self {
            Self::U40(v) | Self::U64(v) | Self::AbstractU64(v) => Some(*v as f64),
            Self::F64(v) => Some(*v),
            Self::F32(v) | Self::F16(v) => Some(*v as f64),
            Self::U32(v) => Some(*v as f64),
            Self::I32(v) => Some(*v as f64),
            Self::U8(v) => Some(*v as f64),
            Self::I8(v) => Some(*v as f64),
            Self::U16(v) => Some(*v as f64),
            Self::I16(v) => Some(*v as f64),
            Self::I64(v) => Some(*v as f64),
            Self::NegMinInt(kind) => Some(kind.magnitude() as f64),
            _ => None,
        }
    }
    /// A valid number literal of any type (`InvalidNumber` is not one).
    pub fn is_number(&self) -> bool { self.number_f64().is_some() }
    pub fn operator_or_separator(&self) -> Option<LiveId> { match self { Self::Operator(v) | Self::Separator(v) => Some(*v), _ => None } }
    pub fn as_identifier(&self) -> Option<LiveId> { match self { Self::Identifier(v) => Some(*v), _ => None } }

    pub fn kind(&self) -> ScriptTokenTag {
        match self {
            Self::End => ScriptTokenTag::End,
            Self::StreamEnd => ScriptTokenTag::StreamEnd,
            Self::Identifier(_) => ScriptTokenTag::Identifier,
            Self::Operator(_) => ScriptTokenTag::Operator,
            Self::Separator(_) => ScriptTokenTag::Separator,
            Self::OpenCurly => ScriptTokenTag::OpenCurly,
            Self::CloseCurly => ScriptTokenTag::CloseCurly,
            Self::OpenRound => ScriptTokenTag::OpenRound,
            Self::CloseRound => ScriptTokenTag::CloseRound,
            Self::OpenSquare => ScriptTokenTag::OpenSquare,
            Self::CloseSquare => ScriptTokenTag::CloseSquare,
            Self::StringUnfinished => ScriptTokenTag::StringUnfinished,
            Self::String(_) => ScriptTokenTag::String,
            Self::F32(_) => ScriptTokenTag::F32,
            Self::U32(_) => ScriptTokenTag::U32,
            Self::I32(_) => ScriptTokenTag::I32,
            Self::F16(_) => ScriptTokenTag::F16,
            Self::F64(_) => ScriptTokenTag::F64,
            Self::U40(_) => ScriptTokenTag::U40,
            Self::Color(_) => ScriptTokenTag::Color,
            Self::RustValue(_) => ScriptTokenTag::RustValue,
            Self::U8(_) => ScriptTokenTag::U8,
            Self::I8(_) => ScriptTokenTag::I8,
            Self::U16(_) => ScriptTokenTag::U16,
            Self::I16(_) => ScriptTokenTag::I16,
            Self::U64(_) => ScriptTokenTag::U64,
            Self::I64(_) => ScriptTokenTag::I64,
            Self::AbstractU64(_) => ScriptTokenTag::AbstractU64,
            Self::NegMinInt(_) => ScriptTokenTag::NegMinInt,
            Self::InvalidNumber(_) => ScriptTokenTag::InvalidNumber,
        }
    }
}

impl ScriptToken {
    /// How the token reads in the source, for an error its author sees.
    pub fn describe(&self) -> String {
        match self {
            Self::End | Self::StreamEnd => "the end of the source".to_owned(),
            Self::Identifier(id) | Self::Operator(id) | Self::Separator(id) => format!("`{id}`"),
            Self::OpenCurly => "`{`".to_owned(),
            Self::CloseCurly => "`}`".to_owned(),
            Self::OpenRound => "`(`".to_owned(),
            Self::CloseRound => "`)`".to_owned(),
            Self::OpenSquare => "`[`".to_owned(),
            Self::CloseSquare => "`]`".to_owned(),
            Self::StringUnfinished => "an unfinished string".to_owned(),
            Self::String(_) => "a string".to_owned(),
            Self::F32(v) | Self::F16(v) => format!("`{v}`"),
            Self::F64(v) => format!("`{v}`"),
            Self::U32(v) => format!("`{v}`"),
            Self::I32(v) => format!("`{v}`"),
            Self::U40(v) => format!("`{v}`"),
            Self::Color(c) => format!("`#{c:08x}`"),
            Self::RustValue(_) => "a Rust value".to_owned(),
            Self::U8(v) => format!("`{v}u8`"),
            Self::I8(v) => format!("`{v}i8`"),
            Self::U16(v) => format!("`{v}u16`"),
            Self::I16(v) => format!("`{v}i16`"),
            Self::U64(v) => format!("`{v}u64`"),
            Self::I64(v) => format!("`{v}i64`"),
            Self::AbstractU64(v) => format!("`{v}`"),
            Self::NegMinInt(kind) => format!("`{}{}`", kind.magnitude(), kind.type_name()),
            Self::InvalidNumber(kind) => format!("an invalid number ({})", kind.message()),
        }
    }

    pub fn identifier(&self) -> LiveId {
        match self {
            ScriptToken::Identifier(id) => *id,
            _ => id!(),
        }
    }
    pub fn operator(&self) -> LiveId {
        match self {
            ScriptToken::Operator(id) => *id,
            _ => id!(),
        }
    }
    pub fn separator(&self) -> LiveId {
        match self {
            ScriptToken::Separator(id) => *id,
            _ => id!(),
        }
    }
    pub fn f64(&self) -> f64 {
        match self {
            ScriptToken::F64(v) => *v,
            _ => 0.0,
        }
    }
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            ScriptToken::F64(v) => Some(*v),
            _ => None,
        }
    }
    pub fn as_u40(&self) -> Option<u64> {
        match self {
            ScriptToken::U40(v) => Some(*v),
            _ => None,
        }
    }
    pub fn as_f32(&self) -> Option<f32> {
        match self {
            ScriptToken::F32(v) => Some(*v),
            _ => None,
        }
    }
    pub fn as_u32(&self) -> Option<u32> {
        match self {
            ScriptToken::U32(v) => Some(*v),
            _ => None,
        }
    }
    pub fn as_i32(&self) -> Option<i32> {
        match self {
            ScriptToken::I32(v) => Some(*v),
            _ => None,
        }
    }
    pub fn as_f16(&self) -> Option<f32> {
        match self {
            ScriptToken::F16(v) => Some(*v),
            _ => None,
        }
    }
    pub fn as_u8(&self) -> Option<u8> { match self { ScriptToken::U8(v) => Some(*v), _ => None } }
    pub fn as_i8(&self) -> Option<i8> { match self { ScriptToken::I8(v) => Some(*v), _ => None } }
    pub fn as_u16(&self) -> Option<u16> { match self { ScriptToken::U16(v) => Some(*v), _ => None } }
    pub fn as_i16(&self) -> Option<i16> { match self { ScriptToken::I16(v) => Some(*v), _ => None } }
    pub fn as_u64(&self) -> Option<u64> { match self { ScriptToken::U64(v) => Some(*v), _ => None } }
    pub fn as_i64(&self) -> Option<i64> { match self { ScriptToken::I64(v) => Some(*v), _ => None } }
    pub fn as_abstract_u64(&self) -> Option<u64> { match self { ScriptToken::AbstractU64(v) => Some(*v), _ => None } }
    pub fn as_neg_min_int(&self) -> Option<MinIntKind> { match self { ScriptToken::NegMinInt(v) => Some(*v), _ => None } }
    pub fn as_invalid_number(&self) -> Option<InvalidNumberKind> { match self { ScriptToken::InvalidNumber(v) => Some(*v), _ => None } }
    pub fn as_color(&self) -> Option<u32> {
        match self {
            ScriptToken::Color(v) => Some(*v),
            _ => None,
        }
    }
    pub fn as_string(&self) -> Option<ScriptValue> {
        match self {
            ScriptToken::String(v) => Some(*v),
            ScriptToken::StringUnfinished => Some(ScriptValue::EMPTY_STRING),
            _ => None,
        }
    }
    pub fn as_rust_value(&self) -> Option<u32> {
        match self {
            ScriptToken::RustValue(v) => Some(*v),
            _ => None,
        }
    }

    pub fn is_identifier(&self) -> bool {
        match self {
            ScriptToken::Identifier { .. } => true,
            _ => false,
        }
    }
    pub fn is_operator(&self) -> bool {
        match self {
            ScriptToken::Operator(_) => true,
            _ => false,
        }
    }
    pub fn is_open_curly(&self) -> bool {
        match self {
            ScriptToken::OpenCurly => true,
            _ => false,
        }
    }
    pub fn is_close_curly(&self) -> bool {
        match self {
            ScriptToken::CloseCurly => true,
            _ => false,
        }
    }
    pub fn is_open_round(&self) -> bool {
        match self {
            ScriptToken::OpenRound => true,
            _ => false,
        }
    }
    pub fn is_close_round(&self) -> bool {
        match self {
            ScriptToken::CloseRound => true,
            _ => false,
        }
    }
    pub fn is_open_square(&self) -> bool {
        match self {
            ScriptToken::OpenSquare => true,
            _ => false,
        }
    }
    pub fn is_close_square(&self) -> bool {
        match self {
            ScriptToken::CloseSquare => true,
            _ => false,
        }
    }
    pub fn is_string(&self) -> bool {
        match self {
            ScriptToken::StringUnfinished | ScriptToken::String(_) => true,
            _ => false,
        }
    }
    pub fn is_f64(&self) -> bool {
        match self {
            ScriptToken::F64(_) => true,
            _ => false,
        }
    }
    pub fn is_u40(&self) -> bool {
        match self {
            ScriptToken::U40(_) => true,
            _ => false,
        }
    }
    pub fn is_f32(&self) -> bool {
        match self {
            ScriptToken::F32(_) => true,
            _ => false,
        }
    }
    pub fn is_u32(&self) -> bool {
        match self {
            ScriptToken::U32(_) => true,
            _ => false,
        }
    }
    pub fn is_i32(&self) -> bool {
        match self {
            ScriptToken::I32(_) => true,
            _ => false,
        }
    }
    pub fn is_f16(&self) -> bool {
        match self {
            ScriptToken::F16(_) => true,
            _ => false,
        }
    }
    pub fn is_color(&self) -> bool {
        match self {
            ScriptToken::Color(_) => true,
            _ => false,
        }
    }
    pub fn is_rust_value(&self) -> bool {
        match self {
            ScriptToken::RustValue(_) => true,
            _ => false,
        }
    }
}

#[relax_api(plain, run)]
#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct ScriptTokenPos {
    pub token: ScriptToken,
    /// True if whitespace containing a newline separated this token from the
    /// previous one. Lets the parser keep statements newline-delimited (a
    /// continuation token on a new line begins a new statement, Go/Swift-style).
    pub preceded_by_newline: bool,
    /// True if any whitespace separated this token from the previous one.
    /// Inside an array literal `[a] [b]` is two elements, `a[b]` an index.
    pub preceded_by_space: bool,
    /// The characters the token was written in, as char indices into the
    /// source (`start` first character, `end` one past the last). Exact for
    /// every token but an unterminated string.
    start: u32,
    end: u32,
    /// The unit a number literal was written in (`0.12s`, `120ms`, `90deg`, `150mm`):
    /// its value is already in the base unit; the unit says what it is.
    pub unit: Option<UnitIx>,
}

impl ScriptTokenPos {
    /// Positions relative to the character `base` (a fn's first, when its
    /// tokens move to a body of their own).
    pub(crate) fn rebase(&mut self, base: usize) {
        self.start -= (base as u32).min(self.start);
        self.end -= (base as u32).min(self.end);
    }

    pub fn token(&self) -> &ScriptToken { &self.token }
    pub fn preceded_by_newline(&self) -> bool { self.preceded_by_newline }
    /// The token's characters in the source, as char indices.
    #[inline(always)]
    pub fn span(&self) -> std::ops::Range<usize> { self.start()..self.end() }
    pub fn start(&self) -> usize { self.start as usize }
    pub fn end(&self) -> usize { self.end as usize }
}

/// One captured `/** ... */` doc annotation (see `ScriptTokenizer::docs`).
#[derive(Clone, Debug)]
pub struct ScriptTokDoc {
    /// Index the NEXT token gets (`tokens.len()` at capture end).
    pub next_token: u32,
    pub text: String,
}

#[derive(Clone, Default, Eq, PartialEq)]
enum State {
    #[default]
    Whitespace,
    Identifier,
    Operator,
    RustValue,
    String(bool),
    EscapeInString(bool),
    /// `\` then a newline in a string: the newline and the next line's
    /// leading whitespace are skipped (Rust's line continuation).
    ContinueInString(bool),
    /// `r` then this many `#`: a raw string opens at the `"`.
    RawStringOpen(usize),
    /// Inside `r#…"…"#…` with this many `#`: no escapes, any line.
    RawString(usize),
    /// A `"` inside a raw string with this many `#`, then `seen` of them:
    /// the string ends when they match.
    RawStringClose(usize, usize),
    UnicodeHexInString(bool),
    UnicodeCurlyInString(bool),
    AsciiHexInString(bool),
    BlockComment(usize),
    MaybeEndBlock(usize),
    /// Just entered `/*`; a following `*` may open a `/**name*/` doc.
    BlockCommentStart,
    /// Saw `/**`; the next char decides doc (`/**x`), empty (`/**/`) or
    /// plain (`/***`, Rust convention).
    BlockDocStart,
    /// Inside `/**...*/`: text accumulates into `temp`.
    BlockDoc,
    /// Saw `*` inside a block doc; `/` closes it.
    BlockDocMaybeEnd,
    LineComment,
    /// Just after `//`: a third `/` makes a `///` doc line (a fourth, a plain comment).
    LineCommentStart,
    /// Just after `///`: a fourth `/` makes it plain (`////`), else the doc text begins.
    LineDocStart,
    /// Inside a `///` doc line: text accumulates into `temp`.
    LineDoc,
    Number(NumberLex),
    Color,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum NumberRadix { Decimal, Hex, Binary, Octal }

impl NumberRadix {
    fn base(self) -> u32 {
        match self { Self::Decimal => 10, Self::Hex => 16, Self::Binary => 2, Self::Octal => 8 }
    }
    /// `Some(true)` for a digit of this radix, `Some(false)` for an ASCII
    /// digit outside it (`2` in binary), `None` for anything else.
    fn digit(self, c: char) -> Option<bool> {
        match self {
            Self::Decimal => c.is_ascii_digit().then_some(true),
            Self::Hex => c.is_ascii_hexdigit().then_some(true),
            Self::Binary => c.is_ascii_digit().then_some(matches!(c, '0' | '1')),
            Self::Octal => c.is_ascii_digit().then_some(matches!(c, '0'..='7')),
        }
    }
}

/// A number being lexed. Lives in `State::Number`, so the provisional
/// token of a streamed source saves and restores it with the state.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
struct NumberLex {
    radix: NumberRadix,
    /// The prefix letter (`x`/`b`/`o`) that switched out of decimal, so a registered
    /// unit like `0ohm` can recover when no radix digits follow.
    radix_prefix: Option<char>,
    /// A digit was seen (after `0x`/`0b`/`0o`; always for decimal).
    has_any_digit: bool,
    /// An ASCII digit outside the radix was seen (`0b2`, `0o9`).
    has_bad_digit: bool,
    /// A decimal fraction `.` is in `temp`.
    has_dot: bool,
    /// A `.` waits for the next character: `0.5` and `6.` keep it, `0.abs()`
    /// and `1..2` give it back to an operator, `0x10.5` is an error.
    pending_dot: bool,
    /// An `e`/`E` waits for the next character: `1e-5` makes it an
    /// exponent, `1em` the start of a suffix.
    pending_exp: Option<char>,
    /// An exponent is in `temp`.
    has_exp: bool,
    /// The exponent has a digit.
    exp_has_digit: bool,
    /// The last character was a `_` digit separator.
    last_was_sep: bool,
    /// A `_` came right before the suffix (`1_000.5_f32`).
    had_sep_before_suffix: bool,
    /// `0x10.5`: the rest of the literal is one `InvalidNumber(RadixFloat)`.
    radix_float_err: bool,
}

impl NumberLex {
    fn decimal() -> Self {
        Self {
            radix: NumberRadix::Decimal, radix_prefix: None, has_any_digit: true, has_bad_digit: false, has_dot: false,
            pending_dot: false, pending_exp: None, has_exp: false, exp_has_digit: false,
            last_was_sep: false, had_sep_before_suffix: false, radix_float_err: false,
        }
    }
}

/// A Rust or Splash numeric type suffix (`u8`, `i64`, `f32`, `u`, `h`).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum NumSuffix { U8, U16, U32, U64, I8, I16, I32, I64, F16, F32, F64 }

impl NumSuffix {
    fn parse(suffix: &str) -> Option<Self> {
        Some(match suffix {
            "u8" => Self::U8, "u16" => Self::U16, "u32" | "u" => Self::U32, "u64" => Self::U64,
            "i8" => Self::I8, "i16" => Self::I16, "i32" | "i" => Self::I32, "i64" => Self::I64,
            "f16" | "h" => Self::F16, "f32" | "f" => Self::F32, "f64" => Self::F64,
            _ => return None,
        })
    }
    fn is_float(self) -> bool { matches!(self, Self::F16 | Self::F32 | Self::F64) }
}

impl State {
    /// A token is being lexed (not whitespace or a comment).
    fn lexing_token(&self) -> bool {
        matches!(
            self,
            State::Identifier
                | State::Operator
                | State::RustValue
                | State::Number(_)
                | State::Color
                | State::String(_)
                | State::EscapeInString(_)
                | State::RawStringOpen(_)
                | State::ContinueInString(_)
                | State::RawString(_)
                | State::RawStringClose(..)
                | State::UnicodeHexInString(_)
                | State::UnicodeCurlyInString(_)
                | State::AsciiHexInString(_)
        )
    }

    fn in_string(&self) -> bool {
        matches!(
            self,
            State::String(_)
                | State::EscapeInString(_)
                | State::ContinueInString(_)
                | State::RawString(_)
                | State::RawStringClose(..)
                | State::UnicodeHexInString(_)
                | State::UnicodeCurlyInString(_)
                | State::AsciiHexInString(_)
        )
    }
}

#[relax_api(handle, default, run)]
pub struct ScriptTokenizer {
    units: UnitTable,
    pos: usize,
    /// Set when a newline is consumed; stamped onto (and cleared by) the next
    /// emitted token as `preceded_by_newline`.
    newline_pending: bool,
    /// Same for any whitespace (`preceded_by_space`).
    space_pending: bool,
    /// The last token is the provisional one `push_pending_token` added.
    provisional: bool,
    pub tokens: Vec<ScriptTokenPos>,
    /// Captured `/** ... */` doc annotations, keyed by the index the NEXT
    /// token gets (`tokens.len()` at capture end). ONE form; position
    /// determines meaning at resolution time (`docs::resolve_docs`):
    /// before `key:` it documents the field, before an object literal it
    /// documents the object, immediately before a value literal it names
    /// that value (`/**glow tint*/ #8f0`). The parser never sees these;
    /// `//` and `/* */` remain plain discarded comments.
    pub docs: Vec<ScriptTokDoc>,
    pub original: String,
    /// The char index each line of `original` after the first starts at
    /// (one past each `\n`): token positions to rows and columns by a
    /// binary search, not a scan of the source.
    line_starts: Vec<u32>,
    unfinished: String,
    temp: String,
    /// Where a number's unit suffix starts in `temp` (`0.12s`), when it has one.
    unit_start: Option<usize>,
    /// Where a unit literal is written with its exponent shifted, kept for its buffer.
    unit_scratch: String,
    state: State,
    /// First character of the token being lexed, and one past its last
    /// when it is emitted (see `ScriptTokenPos::span`).
    lex_start: usize,
    tok_end: usize,
}

pub struct ScriptLoc {
    pub row: usize,
    pub col: usize,
}

impl Default for ScriptTokenizer {
    fn default() -> Self { Self::with_units(UnitTable::default()) }
}

#[relax_api(run)]
impl ScriptTokenizer {
    /// A vacant body's placeholder, never used for tokenizing; `place_body` overwrites the slot before reuse.
    pub(crate) fn vacant() -> Self { Self::with_units(UnitTable::vacant()) }

    /// Lex number suffixes with the host's table.
    #[relax_api(run)]
    pub fn with_units(units: UnitTable) -> Self {
        Self {
            units, pos: 0, newline_pending: false, space_pending: false, provisional: false,
            tokens: Vec::new(), docs: Vec::new(), original: String::new(), line_starts: Vec::new(),
            unfinished: String::new(), temp: String::new(), unit_start: None, unit_scratch: String::new(), state: State::default(),
            lex_start: 0, tok_end: 0,
        }
    }

    /// The table the tokens' unit indices refer to.
    #[relax_api(run)]
    pub fn units(&self) -> &UnitTable { &self.units }

    /// Whether the last token is the provisional one `push_pending_token` added.
    pub fn has_provisional_token(&self) -> bool { self.provisional }

    /// A tokenizer holding tokens another VM read from `original` (their
    /// positions are characters of `original`): what an adopted fn's body
    /// reads ([`crate::vm::ScriptFnImage`]). Nothing is lexed again.
    pub(crate) fn adopted(original: &str, tokens: Vec<ScriptTokenPos>) -> Self {
        let mut line_starts = Vec::new();
        let mut pos = 0usize;
        for c in original.chars() {
            pos += 1;
            if c == '\n' {
                line_starts.push(pos as u32);
            }
        }
        Self { pos, tokens, original: original.to_string(), line_starts, ..Self::default() }
    }

    #[inline]
    pub fn tokens_ref(&self) -> &[ScriptTokenPos] { self.view(0).tokens }

    /// Reads the tokenizer: its tokens, and the zero-based row and column (characters) of token
    /// `tok_index` (`found` false when it lies past the lexed source).
    #[relax_api(run)]
    pub fn view(&self, tok_index: u32) -> TokenizerView<'_> {
        let mut v = TokenizerView { tokens: &self.tokens, row: 0, col: 0, found: false };
        if let Some(t) = self.tokens.get(tok_index as usize) {
            let char_index = t.start();
            if char_index < self.pos {
                let line = self.line_starts.partition_point(|&start| start as usize <= char_index);
                let line_start = if line == 0 { 0 } else { self.line_starts[line - 1] as usize };
                v.row = line as u32;
                v.col = (char_index - line_start) as u32;
                v.found = true;
            }
        }
        v
    }
    pub fn clear(&mut self) {
        self.pos = 0;
        self.newline_pending = false;
        self.space_pending = false;
        self.provisional = false;
        self.tokens.clear();
        self.docs.clear();
        self.original.clear();
        self.line_starts.clear();
        self.unfinished.clear();
        self.temp.clear();
        self.unit_start = None;
        self.state = State::Whitespace;
        self.lex_start = 0;
        self.tok_end = 0;
    }

    /// Iterate over all string values in the token stream.
    /// Used by GC to mark tokenizer strings as roots.
    pub fn iter_strings(&self) -> impl Iterator<Item = ScriptValue> + '_ {
        self.tokens.iter().filter_map(|tp| {
            if let ScriptToken::String(v) = tp.token {
                Some(v)
            } else {
                None
            }
        })
    }

    /// The zero-based row and column (characters) of the first character
    /// of token `tok_index` in the source.
    pub fn token_start_row_col(&self, tok_index: u32) -> Option<(u32, u32)> {
        let v = self.view(tok_index);
        v.found.then_some((v.row, v.col))
    }

    #[inline]
    /// Where token `tok_index` starts, as a char index into the tokenized text.
    pub fn token_char_pos(&self, tok_index: u32) -> Option<usize> {
        self.tokens.get(tok_index as usize).map(ScriptTokenPos::start).filter(|&p| p < self.pos)
    }

    /// Emits a token, stamping whether a newline preceded it (and clearing the
    /// pending flag). All token emission funnels through here.
    fn push_tok(&mut self, token: ScriptToken) {
        let preceded_by_newline = self.newline_pending;
        let preceded_by_space = self.space_pending;
        self.newline_pending = false;
        self.space_pending = false;
        self.tokens.push(ScriptTokenPos {
            token,
            preceded_by_newline,
            preceded_by_space,
            start: self.lex_start as u32,
            end: self.tok_end as u32,
            unit: None,
        });
    }

    /// Whether token `i` was preceded by whitespace (see `preceded_by_space`).
    pub fn token_preceded_by_space(&self, i: u32) -> bool {
        self.tokens.get(i as usize).is_some_and(|t| t.preceded_by_space)
    }

    /// Whether the token after `i` is written against it (`-x`, not `- x`).
    pub fn token_glued_to_next(&self, i: u32) -> bool {
        self.tokens.get(i as usize).zip(self.tokens.get(i as usize + 1)).is_some_and(|(t, next)| t.end == next.start)
    }

    /// Whether token `i` was preceded by a newline (see `preceded_by_newline`).
    pub fn token_preceded_by_newline(&self, i: u32) -> bool {
        self.tokens.get(i as usize).is_some_and(|t| t.preceded_by_newline)
    }


    pub fn pos_to_loc(&self, pos: usize) -> Option<ScriptLoc> {
        let mut row = 0;
        let mut col = 0;
        for (i, c) in self.original.chars().enumerate() {
            if c == '\n' {
                row += 1;
                col = 0;
            } else {
                col += 1;
            }
            if i >= pos {
                return Some(ScriptLoc { row, col });
            }
        }
        None
    }

    /// Whether lexing stopped inside a string literal, of any kind.
    fn in_string(&self) -> bool {
        self.state.in_string()
    }

    /// The source is complete: emit the token still being lexed at its end.
    /// A number, identifier, operator or color is only emitted by the
    /// character after it, so a source ending in one without a trailing
    /// newline lost it (`x * 100` parsed as `x *`). An unterminated string
    /// stays StringUnfinished.
    #[inline]
    pub fn finish(&mut self, heap: &mut ScriptHeap) {
        self.run(true, "", heap);
    }

    /// Streaming: push the token still being lexed at the end of the source
    /// so far, lexed as if the source ended there, as a provisional last
    /// token (more source may still extend it: `12`, then `3`). The next
    /// `tokenize` drops it and lexes on; it stays until then so error
    /// locations can still resolve it. Returns whether one was pushed. See
    /// `finish`.
    pub fn push_pending_token(&mut self, heap: &mut ScriptHeap) -> bool {
        if self.provisional {
            // no new source since the last push
            return true;
        }
        if self.state == State::Whitespace || self.in_string() {
            return false;
        }
        let pos = self.pos;
        let newline_pending = self.newline_pending;
        let space_pending = self.space_pending;
        let temp = self.temp.clone();
        let unit_start = self.unit_start;
        let state = self.state.clone();
        let (lex_start, tok_end) = (self.lex_start, self.tok_end);
        let (tokens_len, docs_len, original_len, lines_len) =
            (self.tokens.len(), self.docs.len(), self.original.len(), self.line_starts.len());
        self.tokenize("\n", heap);
        let token = self.tokens.get(tokens_len).copied();
        self.pos = pos;
        self.newline_pending = newline_pending;
        self.space_pending = space_pending;
        self.temp = temp;
        self.unit_start = unit_start;
        self.state = state;
        self.lex_start = lex_start;
        self.tok_end = tok_end;
        self.tokens.truncate(tokens_len);
        self.docs.truncate(docs_len);
        self.original.truncate(original_len);
        self.line_starts.truncate(lines_len);
        if let Some(token) = token {
            self.tokens.push(token);
            self.provisional = true;
        }
        self.provisional
    }

    fn emit_rust_value(&mut self) {
        let number = if let Ok(v) = self.temp.parse::<u32>() {
            self.temp.clear();
            v
        } else {
            0
        };
        self.temp.clear();
        self.push_tok(ScriptToken::RustValue(number));
    }

    /// Emits the number lexed into `temp` (digits without `_` or radix
    /// prefix, then the suffix from `unit_start`). A registered unit wins
    /// over a type suffix; an unknown decimal suffix becomes an identifier
    /// of its own (`2.5V` is `2.5` and `V`).
    fn emit_number(&mut self, nl: NumberLex) {
        let split = self.unit_start.take().unwrap_or(self.temp.len());
        // `temp` keeps its buffer: lent out here, back before the next token.
        let text = std::mem::take(&mut self.temp);
        let (digits, suffix) = text.split_at(split);
        let ident = self.emit_number_text(digits, suffix, nl);
        self.temp = text;
        let Some(ident) = ident else {
            self.temp.clear();
            return;
        };
        self.temp.drain(..split + ident);
        let end = self.tok_end;
        self.lex_start = end - self.temp.chars().count();
        self.emit_identifier();
    }

    /// `emit_number`'s number. Where in `suffix` an identifier starts, if one follows.
    fn emit_number_text(&mut self, digits: &str, suffix: &str, nl: NumberLex) -> Option<usize> {
        if !nl.has_any_digit
            && !nl.has_bad_digit
            && !nl.radix_float_err
            && !nl.last_was_sep
            && !nl.had_sep_before_suffix
        {
            if let Some(prefix) = nl.radix_prefix {
                let mut buf = [0u8; 64];
                let plen = prefix.len_utf8();
                if plen + suffix.len() <= buf.len() {
                    prefix.encode_utf8(&mut buf[..plen]);
                    buf[plen..plen + suffix.len()].copy_from_slice(suffix.as_bytes());
                    if let Ok(full_suffix) = std::str::from_utf8(&buf[..plen + suffix.len()]) {
                        if let Some(unit) = self.units.lookup(full_suffix) {
                            let v = self.units.entry(unit).literal("0", &mut self.unit_scratch);
                            self.push_tok(ScriptToken::F64(v));
                            if let Some(t) = self.tokens.last_mut() {
                                t.unit = Some(unit);
                            }
                            return None;
                        }
                    }
                }
            }
        }
        let invalid = if nl.radix_float_err {
            Some(InvalidNumberKind::RadixFloat)
        } else if nl.has_bad_digit {
            Some(InvalidNumberKind::InvalidDigit)
        } else if !nl.has_any_digit {
            Some(InvalidNumberKind::EmptyDigits)
        } else if nl.has_exp && !nl.exp_has_digit {
            Some(InvalidNumberKind::IncompleteExponent)
        } else {
            None
        };
        if let Some(kind) = invalid {
            self.push_tok(ScriptToken::InvalidNumber(kind));
            return None;
        }
        if suffix.is_empty() {
            let token = Self::number_token(digits, nl, None);
            self.push_tok(token);
            return None;
        }
        if nl.radix == NumberRadix::Decimal {
            if let Some(unit) = self.units.lookup(suffix) {
                let v = self.units.entry(unit).literal(digits, &mut self.unit_scratch);
                self.push_tok(ScriptToken::F64(v));
                if let Some(t) = self.tokens.last_mut() {
                    t.unit = Some(unit);
                }
                return None;
            }
        }
        if let Some(ty) = NumSuffix::parse(suffix) {
            let token = Self::number_token(digits, nl, Some(ty));
            self.push_tok(token);
            return None;
        }
        let first = suffix.as_bytes()[0];
        // A type letter can only type what it fits: `4.7uF` with no `uF`
        // registered is `4.7` and `uF`, as `2.5V` is.
        let fits = matches!(first, b'f' | b'h') || (matches!(first, b'u' | b'i') && !nl.has_dot && !nl.has_exp);
        let typed = !nl.had_sep_before_suffix && fits;
        // `0x10z`, and a type letter run into digits (`1u128`, `1_u128`,
        // `1.5u128`, `1.5_f128`): no such type.
        let type_with_digits = matches!(first, b'f' | b'h' | b'u' | b'i') && suffix.as_bytes().get(1).is_some_and(u8::is_ascii_digit);
        if nl.radix != NumberRadix::Decimal || type_with_digits {
            self.push_tok(ScriptToken::InvalidNumber(InvalidNumberKind::InvalidSuffix));
            return None;
        }
        // The number, then an identifier, each with its own span: a type
        // letter keeps its number (`1ux` is `1u` and `x`), anything else is
        // the plain number (`2.5V` with no `V` registered is `2.5` and `V`,
        // as `2.5 V` would be).
        let (ty, rest) = suffix.split_at(usize::from(typed));
        let end = self.tok_end;
        self.tok_end = end - rest.chars().count();
        let token = Self::number_token(digits, nl, NumSuffix::parse(ty));
        self.push_tok(token);
        self.tok_end = end;
        Some(ty.len())
    }

    /// The token for checked `digits` with an optional type suffix (§ value
    /// ranges: `U40` up to 40 bits, `AbstractU64` above, typed integers in
    /// their range, `NegMinInt` for a signed type's `MAX + 1`).
    fn number_token(digits: &str, nl: NumberLex, ty: Option<NumSuffix>) -> ScriptToken {
        let float = nl.has_dot || nl.has_exp;
        let invalid = ScriptToken::InvalidNumber;
        let Some(ty) = ty else {
            if float {
                return ScriptToken::F64(digits.parse::<f64>().unwrap_or(0.0));
            }
            return match u64::from_str_radix(digits, nl.radix.base()) {
                Ok(v) if v <= 0xFF_FFFF_FFFF => ScriptToken::U40(v),
                Ok(v) => ScriptToken::AbstractU64(v),
                Err(_) if nl.radix == NumberRadix::Decimal => match digits.parse::<f64>() {
                    Ok(v) if v.is_finite() => ScriptToken::F64(v),
                    _ => invalid(InvalidNumberKind::Overflow),
                },
                Err(_) => invalid(InvalidNumberKind::Overflow),
            };
        };
        if ty.is_float() {
            if nl.radix != NumberRadix::Decimal {
                return invalid(InvalidNumberKind::FloatSuffixOnRadix);
            }
            return match ty {
                NumSuffix::F16 => ScriptToken::F16(digits.parse::<f32>().unwrap_or(0.0)),
                NumSuffix::F32 => ScriptToken::F32(digits.parse::<f32>().unwrap_or(0.0)),
                _ => ScriptToken::F64(digits.parse::<f64>().unwrap_or(0.0)),
            };
        }
        if float {
            return invalid(InvalidNumberKind::IntSuffixOnFloat);
        }
        let Ok(mag) = u64::from_str_radix(digits, nl.radix.base()) else {
            return invalid(InvalidNumberKind::Overflow);
        };
        fn signed(mag: u64, max: u64, kind: MinIntKind, make: impl FnOnce(u64) -> ScriptToken) -> ScriptToken {
            if mag <= max {
                make(mag)
            } else if mag == max + 1 {
                ScriptToken::NegMinInt(kind)
            } else {
                ScriptToken::InvalidNumber(InvalidNumberKind::Overflow)
            }
        }
        let overflow = || invalid(InvalidNumberKind::Overflow);
        match ty {
            NumSuffix::U8 => u8::try_from(mag).map_or_else(|_| overflow(), ScriptToken::U8),
            NumSuffix::U16 => u16::try_from(mag).map_or_else(|_| overflow(), ScriptToken::U16),
            NumSuffix::U32 => u32::try_from(mag).map_or_else(|_| overflow(), ScriptToken::U32),
            NumSuffix::U64 => ScriptToken::U64(mag),
            NumSuffix::I8 => signed(mag, i8::MAX as u64, MinIntKind::I8, |v| ScriptToken::I8(v as i8)),
            NumSuffix::I16 => signed(mag, i16::MAX as u64, MinIntKind::I16, |v| ScriptToken::I16(v as i16)),
            NumSuffix::I32 => signed(mag, i32::MAX as u64, MinIntKind::I32, |v| ScriptToken::I32(v as i32)),
            NumSuffix::I64 => signed(mag, i64::MAX as u64, MinIntKind::I64, |v| ScriptToken::I64(v as i64)),
            NumSuffix::F16 | NumSuffix::F32 | NumSuffix::F64 => unreachable!("float suffixes return above"),
        }
    }

    fn emit_identifier(&mut self) {
        let id = match LiveId::from_str_with_lut(&self.temp) {
            Err(str) => {
                println!(
                    "--WARNING-- LiveId LUT collision between {} and {}",
                    self.temp, str
                );
                LiveId::from_str(&self.temp)
            }
            Ok(id) => id,
        };
        self.temp.clear();
        self.push_tok(ScriptToken::Identifier(id));
    }

    fn emit_operator(&mut self) {
        if self.temp.len() == 0 {
            return;
        }
        let id = match LiveId::from_str_with_lut(&self.temp) {
            Err(str) => {
                println!(
                    "--WARNING-- LiveId LUT collision between {} and {}",
                    self.temp, str
                );
                LiveId::from_str(&self.temp)
            }
            Ok(id) => id,
        };
        self.temp.clear();
        self.push_tok(ScriptToken::Operator(id));
    }

    fn emit_separator(&mut self, c: char) {
        if self.temp.len() != 0 {
            panic!()
        }
        self.lex_start = self.pos.saturating_sub(1);
        self.tok_end = self.pos;
        self.temp.push(c);
        let id = match LiveId::from_str_with_lut(&self.temp) {
            Err(str) => {
                println!(
                    "--WARNING-- LiveId LUT collision between {} and {}",
                    self.temp, str
                );
                LiveId::from_str(&self.temp)
            }
            Ok(id) => id,
        };
        self.temp.clear();
        self.push_tok(ScriptToken::Separator(id));
    }

    fn emit_color(&mut self) {
        let color = match hex_bytes_to_u32(&self.temp.as_bytes()) {
            Err(()) => 0xff00ffff,
            Ok(color) => color,
        };
        self.temp.clear();
        self.push_tok(ScriptToken::Color(color));
    }

    /// A single-character token for the character just consumed. The loop
    /// has already advanced `pos` past it, so its position is one back;
    /// every other token records its first character the same way.
    fn emit_token_here(&mut self, token: ScriptToken) {
        self.lex_start = self.pos.saturating_sub(1);
        self.tok_end = self.pos;
        self.push_tok(token)
    }

    fn append_unfinished_string(&mut self, c: char) {
        if let Some(ScriptTokenPos {
            token: ScriptToken::StringUnfinished,
            ..
        }) = self.tokens.last_mut()
        {
            self.unfinished.push(c);
        } else {
            self.unfinished.clear();
            self.unfinished.push(c);
            self.push_tok(ScriptToken::StringUnfinished);
        }
    }

    /// If the last token is `StringUnfinished`, intern the unfinished buffer content
    /// via the heap and return it as a ScriptValue. Does NOT modify the token — the
    /// tokenizer state remains unchanged for the next `tokenize()` call.
    /// Used at incremental parsing boundaries so the parser gets the real partial string.
    pub fn intern_unfinished_string(&mut self, heap: &mut ScriptHeap) -> Option<ScriptValue> {
        if let Some(ScriptTokenPos {
            token: ScriptToken::StringUnfinished,
            ..
        }) = self.tokens.last()
        {
            Some(heap.new_string_from_str(&self.unfinished))
        } else {
            None
        }
    }

    fn finish_string(&mut self, heap: &mut ScriptHeap) {
        self.tok_end = self.pos;
        if let Some(ScriptTokenPos {
            token: ScriptToken::StringUnfinished,
            ..
        }) = self.tokens.last()
        {
            self.tokens.pop();
            let v = heap.new_string_from_str(&self.unfinished);
            self.unfinished.clear();
            self.push_tok(ScriptToken::String(v))
        } else {
            self.push_tok(ScriptToken::String(ScriptValue::EMPTY_STRING))
        }
    }

    #[inline]
    pub fn tokenize(&mut self, new_chars: &str, heap: &mut ScriptHeap) -> &[ScriptTokenPos] {
        self.run(false, new_chars, heap)
    }

    /// Lexes `new_chars` (`tokenize`: the tokens it added), or with `finish` ends the source
    /// (`finish`: no text, an empty slice).
    #[relax_api(run)]
    pub fn run(&mut self, finish: bool, new_chars: &str, heap: &mut ScriptHeap) -> &[ScriptTokenPos] {
        if finish {
            if self.in_string() {
                // A string with no character yet has pushed no token: the unfinished string
                // is still there for the parser to see.
                if !matches!(self.tokens.last(), Some(ScriptTokenPos { token: ScriptToken::StringUnfinished, .. })) {
                    self.tok_end = self.pos;
                    self.unfinished.clear();
                    self.push_tok(ScriptToken::StringUnfinished);
                }
            } else if self.state != State::Whitespace {
                self.tokenize_up_to("\n", heap, usize::MAX);
            }
            return &[];
        }
        self.tokenize_up_to(new_chars, heap, usize::MAX)
    }

    // Keep the first excess token for its diagnostic location. A single
    // character can terminate a number, a suffix and a delimiter together.
    pub(crate) fn tokenize_up_to(&mut self, new_chars: &str, heap: &mut ScriptHeap, max_tokens: usize) -> &[ScriptTokenPos] {
        if self.provisional {
            self.provisional = false;
            self.tokens.pop();
        }
        let mut iter = new_chars.chars();

        fn is_operator(c: char) -> bool {
            c == '!'
                || c == '^'
                || c == '&'
                || c == '*'
                || c == '+'
                || c == '-'
                || c == '|'
                || c == '?'
                || c == ':'
                || c == '='
                || c == '@'
                || c == '>'
                || c == '<'
                || c == '.'
                || c == '/'
                || c == '~'
                || c == '%'
        }
        fn is_separator(c: char) -> bool {
            c == ',' || c == ';'
        }
        fn is_block(c: char) -> Option<ScriptToken> {
            match c {
                '{' => Some(ScriptToken::OpenCurly),
                '}' => Some(ScriptToken::CloseCurly),
                '[' => Some(ScriptToken::OpenSquare),
                ']' => Some(ScriptToken::CloseSquare),
                '(' => Some(ScriptToken::OpenRound),
                ')' => Some(ScriptToken::CloseRound),
                _ => None,
            }
        }
        // unfinished string at the end
        let start = if let Some(ScriptTokenPos {
            token: ScriptToken::StringUnfinished,
            ..
        }) = self.tokens.last_mut()
        {
            self.tokens.len() - 1
        } else {
            self.tokens.len()
        };

        while let Some(c) = iter.next() {
            if self.tokens.len() > max_tokens { break; }
            self.original.push(c);
            self.pos += 1;
            self.tok_end = self.pos - 1;
            let percent_replay = match self.state {
                State::Number(nl) => Some(nl).filter(|_| {
                    self.unit_start.is_some()
                        && self.temp.ends_with('%')
                        && (c.is_alphanumeric() || matches!(c, '_' | '$' | '(' | '='))
                }),
                _ => None,
            };
            if let Some(nl) = percent_replay {
                // Replay the number at the pending '%' position, as for an
                // unregistered suffix, then let the operator state consume c.
                self.unit_start = None;
                self.temp.pop();
                let end = self.tok_end;
                self.tok_end = end - 1;
                self.emit_number(nl);
                self.lex_start = self.tok_end;
                self.tok_end = end;
                self.temp.push('%');
                self.state = State::Operator;
            }
            // Snapshot after replay so extending '%' to '%=' keeps its start.
            let was_lexing = self.state.lexing_token() && !(self.state == State::Operator && self.temp.is_empty());
            let was_in_string = self.state.in_string();
            let tokens_before = self.tokens.len();
            if c == '\n' {
                self.line_starts.push(self.pos as u32);
            }
            // A suffix consumes a whole identifier run. Its terminator belongs
            // to the next token; degree and percent signs end it by themselves.
            if let State::Number(nl) = self.state {
                if self.unit_start.is_some()
                    && (self.temp.ends_with(['°', '%']) || !(c.is_alphanumeric() || c == '_' || c == '$'))
                {
                    self.emit_number(nl);
                    self.state = State::Whitespace;
                }
            }
            // A `.` or `e` the number held back: this character decides it.
            let pending = match self.state {
                State::Number(nl) if nl.pending_dot || nl.pending_exp.is_some() => Some(nl),
                _ => None,
            };
            if let Some(mut nl) = pending.filter(|nl| nl.pending_dot) {
                nl.pending_dot = false;
                let dot_pos = self.tok_end - 1;
                if c == '.' {
                    // `1..2`, `0x0..0x10`: the number ends before the range operator.
                    self.tok_end = dot_pos;
                    self.emit_number(nl);
                    self.lex_start = dot_pos;
                    self.temp.push_str("..");
                    self.state = State::Operator;
                    continue;
                }
                if nl.radix != NumberRadix::Decimal && c.is_ascii_digit() {
                    // `0x10.5`: no fraction on a radix literal; the rest joins one error.
                    nl.radix_float_err = true;
                    self.state = State::Number(nl);
                    continue;
                }
                if nl.radix == NumberRadix::Decimal && c.is_ascii_digit() {
                    nl.has_dot = true;
                    nl.last_was_sep = false;
                    self.temp.push('.');
                    self.temp.push(c);
                    self.state = State::Number(nl);
                    continue;
                }
                if nl.radix != NumberRadix::Decimal || c.is_alphabetic() || c == '_' || c == '$' {
                    // `0.abs()`, `0x10.to_f32()`: the integer, then `.` as an
                    // operator that this character continues.
                    self.tok_end = dot_pos;
                    self.emit_number(nl);
                    self.lex_start = dot_pos;
                    self.tok_end = dot_pos + 1;
                    self.temp.push('.');
                    self.state = State::Operator;
                } else {
                    // `6.`: a float with a trailing dot.
                    nl.has_dot = true;
                    self.temp.push('.');
                    self.emit_number(nl);
                    self.state = State::Whitespace;
                }
            } else if let Some((mut nl, e)) = pending.and_then(|nl| Some((nl, nl.pending_exp?))) {
                nl.pending_exp = None;
                if c.is_ascii_digit() || c == '+' || c == '-' || c == '_' {
                    self.temp.push(e);
                    nl.has_exp = true;
                    nl.last_was_sep = c == '_';
                    if c != '_' {
                        self.temp.push(c);
                        nl.exp_has_digit = c.is_ascii_digit();
                    }
                    self.state = State::Number(nl);
                    continue;
                }
                if c.is_alphabetic() || c == '$' {
                    // `1em`: no exponent, the start of a suffix.
                    nl.had_sep_before_suffix = nl.last_was_sep;
                    self.unit_start = Some(self.temp.len());
                    self.temp.push(e);
                    self.temp.push(c);
                    self.state = State::Number(nl);
                    continue;
                }
                // `1e` then the end of the number: an exponent with no digits.
                self.temp.push(e);
                nl.has_exp = true;
                self.emit_number(nl);
                self.state = State::Whitespace;
            }
            match self.state {
                State::Whitespace => {
                    if c.is_ascii_digit() {
                        self.state = State::Number(NumberLex::decimal());
                        self.temp.push(c);
                    } else if c == '_' || c == '$' || c.is_alphabetic() {
                        self.state = State::Identifier;
                        self.temp.push(c);
                    } else if c == '#' {
                        self.state = State::Color;
                    } else if is_separator(c) {
                        self.emit_separator(c);
                    } else if is_operator(c) {
                        self.state = State::Operator;
                        self.temp.push(c);
                    } else if c == '"' {
                        self.state = State::String(true);
                    } else if c == '\'' {
                        self.state = State::String(false);
                    } else if let Some(tok) = is_block(c) {
                        self.emit_token_here(tok);
                    }
                }
                State::Identifier => {
                    // `r"…"` / `r#"…"#`: a raw string, as in Rust
                    if self.temp == "r" && (c == '"' || c == '#') {
                        if c == '"' {
                            self.temp.clear();
                            self.state = State::RawString(0);
                        } else {
                            self.state = State::RawStringOpen(1);
                        }
                        continue;
                    }
                    if c == '_' || c == '$' || c.is_alphanumeric() {
                        self.temp.push(c);
                    } else if c.is_whitespace() {
                        self.emit_identifier();
                        self.state = State::Whitespace;
                    } else if is_operator(c) {
                        self.emit_identifier();
                        self.state = State::Operator;
                        self.temp.push(c);
                    } else if is_separator(c) {
                        self.emit_identifier();
                        self.emit_separator(c);
                        self.state = State::Whitespace;
                    } else if c == '#' {
                        self.emit_identifier();
                        self.state = State::Color;
                    } else if let Some(tok) = is_block(c) {
                        self.emit_identifier();
                        self.emit_token_here(tok);
                        self.state = State::Whitespace;
                    } else if c == '"' {
                        self.emit_identifier();
                        self.state = State::String(true);
                    } else if c == '\'' {
                        self.emit_identifier();
                        self.state = State::String(false);
                    } else {
                        self.emit_identifier();
                        self.state = State::Whitespace;
                    }
                }
                State::Operator => {
                    // Helper to check if a string is a valid operator or valid prefix of an operator
                    fn is_valid_operator(s: &str) -> bool {
                        matches!(
                            s,
                            // Single character operators
                            "!" | "~" | "+" | "-" | "*" | "/" | "%" | "&" | "|" | "^" |
                            "<" | ">" | "=" | "." | "?" | ":" | "@" |
                            // Double character operators
                            "==" | "!=" | "<=" | ">=" | "&&" | "||" | "|?" | "??" |
                            "+=" | "-=" | "*=" | "/=" | "%=" | "&=" | "|=" | "^=" | ":=" |
                            "<<" | ">>" | ".." | "->" | ".?" | ">:" | "<:" | "^:" | "+:" | "?=" |
                            "++" | "**" | "-:" | "=>" |
                            "/*" | "//" |
                            // Triple character operators
                            "===" | "!==" | "<<=" | ">>=" | "..." | "..="
                        )
                    }

                    fn could_be_operator_prefix(s: &str) -> bool {
                        // Check if s could be the start of a valid multi-char operator
                        matches!(
                            s,
                            // Single chars that could become 2-char operators
                            "!" |  // !=, !==
                            "=" |  // ==, ===
                            "<" |  // <=, <<, <:, <<=
                            ">" |  // >=, >>, >:, >>=
                            "&" |  // &&
                            "|" |  // ||, |?, |=
                            "+" |  // +=, +:, ++
                            "-" |  // -=, ->, -:
                            "*" |  // *=, **
                            "/" |  // /=, /*, //
                            "%" |  // %=
                            "^" |  // ^=, ^:
                            ":" |  // :=
                            "." |  // .., .?, ...
                            "?" |  // ?=, ??
                            // Double chars that could become 3-char operators
                            "==" | // ===
                            "!=" | // !==
                            "<<" | // <<=
                            ">>" | // >>=
                            ".." // ..., ..=
                        )
                    }

                    // Special case: @( starts a RustValue
                    if self.temp == "@" && c == '(' {
                        self.temp.clear();
                        self.state = State::RustValue;
                        continue;
                    }

                    // Handle non-operator characters - emit current operator and transition
                    if c.is_whitespace() {
                        self.emit_operator();
                        self.state = State::Whitespace;
                    } else if c.is_ascii_digit() {
                        // Handle .5 as 0.5 (float literal starting with dot)
                        if self.temp == "." {
                            self.temp.push(c);
                            self.state = State::Number(NumberLex { has_dot: true, ..NumberLex::decimal() });
                        } else {
                            self.emit_operator();
                            self.state = State::Number(NumberLex::decimal());
                            self.temp.push(c);
                        }
                    } else if is_separator(c) {
                        self.emit_operator();
                        self.emit_separator(c);
                        self.state = State::Whitespace;
                    } else if c == '_' || c == '$' || c.is_alphabetic() {
                        self.emit_operator();
                        self.state = State::Identifier;
                        self.temp.push(c);
                    } else if c == '#' {
                        self.emit_operator();
                        self.state = State::Color;
                    } else if c == '"' {
                        self.emit_operator();
                        self.state = State::String(true);
                    } else if c == '\'' {
                        self.emit_operator();
                        self.state = State::String(false);
                    } else if let Some(tok) = is_block(c) {
                        self.emit_operator();
                        self.emit_token_here(tok);
                        self.state = State::Whitespace;
                    } else if is_operator(c) {
                        // Try to extend the current operator
                        let mut extended = self.temp.clone();
                        extended.push(c);

                        if is_valid_operator(&extended) || could_be_operator_prefix(&extended) {
                            // Valid extension, keep building
                            self.temp.push(c);
                        } else {
                            // Can't extend - emit current operator and start new one
                            self.emit_operator();
                            self.temp.push(c);
                        }
                    } else {
                        self.emit_operator();
                        self.state = State::Whitespace;
                    }

                    // Check for comment start
                    if self.temp == "/*" {
                        self.state = State::BlockCommentStart;
                        self.temp.clear();
                    } else if self.temp == "//" {
                        self.state = State::LineCommentStart;
                        self.temp.clear();
                    }
                    // Emit complete operators that can't be extended
                    else if is_valid_operator(&self.temp) && !could_be_operator_prefix(&self.temp)
                    {
                        self.tok_end = self.pos;
                        self.emit_operator();
                    }
                }
                State::RawStringOpen(hashes) => {
                    if c == '#' {
                        self.state = State::RawStringOpen(hashes + 1);
                    } else if c == '"' {
                        self.temp.clear();
                        self.state = State::RawString(hashes);
                    } else {
                        // `r#x` is no raw string: the identifier `r`
                        self.emit_identifier();
                        self.state = State::Whitespace;
                    }
                }
                State::RawString(hashes) => {
                    if c == '"' {
                        if hashes == 0 {
                            self.finish_string(heap);
                            self.state = State::Whitespace;
                        } else {
                            self.state = State::RawStringClose(hashes, 0);
                        }
                    } else {
                        self.append_unfinished_string(c);
                    }
                }
                State::RawStringClose(hashes, seen) => {
                    if c == '#' && seen + 1 == hashes {
                        self.finish_string(heap);
                        self.state = State::Whitespace;
                    } else if c == '#' {
                        self.state = State::RawStringClose(hashes, seen + 1);
                    } else {
                        // not the closer: the `"` and the `#`s were text
                        self.append_unfinished_string('"');
                        for _ in 0..seen {
                            self.append_unfinished_string('#');
                        }
                        if c == '"' {
                            self.state = State::RawStringClose(hashes, 0);
                        } else {
                            self.append_unfinished_string(c);
                            self.state = State::RawString(hashes);
                        }
                    }
                }
                State::ContinueInString(double) => {
                    if !c.is_whitespace() {
                        self.state = State::String(double);
                        if c == '\\' {
                            self.temp.clear();
                            self.state = State::EscapeInString(double);
                        } else if (double && c == '"') || (!double && c == '\'') {
                            self.finish_string(heap);
                            self.state = State::Whitespace;
                        } else {
                            self.append_unfinished_string(c);
                        }
                    }
                }
                State::EscapeInString(double) => {
                    // ok lets see what we have for an escape character sequence
                    if c == '\\' {
                        self.append_unfinished_string('\\');
                        self.state = State::String(double);
                    } else if c == '"' {
                        self.append_unfinished_string('"');
                        self.state = State::String(double);
                    } else if c == '\'' {
                        self.append_unfinished_string('\'');
                        self.state = State::String(double);
                    } else if c == 'r' {
                        self.append_unfinished_string('\r');
                        self.state = State::String(double);
                    } else if c == 'n' {
                        self.append_unfinished_string('\n');
                        self.state = State::String(double);
                    } else if c == 't' {
                        self.append_unfinished_string('\t');
                        self.state = State::String(double);
                    } else if c == '0' {
                        self.append_unfinished_string('\0');
                        self.state = State::String(double);
                    } else if c == 'x' {
                        self.state = State::AsciiHexInString(double);
                    } else if c == 'u' {
                        self.state = State::UnicodeHexInString(double);
                    } else if c == '\n' {
                        self.state = State::ContinueInString(double);
                    } else {
                        // not an escape: the backslash and the char stay text
                        self.append_unfinished_string('\\');
                        self.append_unfinished_string(c);
                        self.state = State::String(double);
                    }
                }
                State::AsciiHexInString(double) => {
                    self.temp.push(c);
                    if self.temp.len() == 2 {
                        if let Ok(v) = i64::from_str_radix(&self.temp, 16) {
                            self.append_unfinished_string(v as u8 as char);
                        }
                        self.temp.clear();
                        self.state = State::String(double);
                    }
                }
                State::UnicodeHexInString(double) => {
                    if c == '{' {
                        self.state = State::UnicodeCurlyInString(double);
                    } else {
                        // its kinda unknown how long we need to keep pushing sself
                        self.temp.push(c);
                        if self.temp.len() == 4 {
                            if let Ok(v) = i64::from_str_radix(&self.temp, 16) {
                                if let Some(v) = char::from_u32(v as u32) {
                                    self.append_unfinished_string(v);
                                }
                            }
                            self.temp.clear();
                            self.state = State::String(double);
                        }
                    }
                }
                State::UnicodeCurlyInString(double) => {
                    if c == '}' {
                        if let Ok(v) = i64::from_str_radix(&self.temp, 16) {
                            if let Some(v) = char::from_u32(v as u32) {
                                self.append_unfinished_string(v);
                            }
                        }
                        self.temp.clear();
                        self.state = State::String(double);
                    } else {
                        self.temp.push(c);
                    }
                }
                State::String(double) => {
                    // check last token is
                    if c == '\\' {
                        // escape char
                        self.temp.clear();
                        self.state = State::EscapeInString(double);
                    } else if (double && c == '"') || (!double && c == '\'') {
                        self.finish_string(heap);
                        self.state = State::Whitespace;
                    } else {
                        self.append_unfinished_string(c);
                    }
                }
                State::BlockComment(depth) => {
                    if c == '*' {
                        // end block comment
                        self.state = State::MaybeEndBlock(depth);
                    }
                }
                State::MaybeEndBlock(depth) => {
                    if c == '/' {
                        // end block comment
                        if depth > 0 {
                            self.state = State::BlockComment(depth - 1)
                        } else {
                            self.state = State::Whitespace;
                        }
                    } else {
                        self.state = State::BlockComment(depth)
                    }
                }
                State::LineComment => {
                    if c == '\n' {
                        // end line comment
                        self.state = State::Whitespace;
                    }
                }
                State::LineCommentStart => {
                    self.state = if c == '/' {
                        State::LineDocStart
                    } else if c == '\n' {
                        State::Whitespace
                    } else {
                        State::LineComment
                    };
                }
                State::LineDocStart => {
                    if c == '/' {
                        self.state = State::LineComment;
                    } else if c == '\n' {
                        self.state = State::Whitespace;
                    } else {
                        self.temp.clear();
                        self.temp.push(c);
                        self.state = State::LineDoc;
                    }
                }
                State::LineDoc => {
                    if c == '\n' {
                        // `///text`: a doc for what follows, as `/**text*/` (Rust's doc line)
                        let text = self.temp.trim().to_string();
                        if !text.is_empty() {
                            self.docs.push(ScriptTokDoc { next_token: self.tokens.len() as u32, text });
                        }
                        self.temp.clear();
                        self.state = State::Whitespace;
                    } else {
                        self.temp.push(c);
                    }
                }
                State::BlockCommentStart => {
                    if c == '*' {
                        self.state = State::BlockDocStart;
                    } else if c == '/' {
                        // `/*/` : half-open plain comment, still open
                        self.state = State::BlockComment(0);
                    } else {
                        self.state = State::BlockComment(0);
                    }
                }
                State::BlockDocStart => {
                    if c == '/' {
                        // `/**/` : empty plain comment
                        self.state = State::Whitespace;
                    } else if c == '*' {
                        // `/***` : plain comment, per Rust convention; the
                        // `*` we saw may begin the closer
                        self.state = State::MaybeEndBlock(0);
                    } else {
                        self.temp.clear();
                        self.temp.push(c);
                        self.state = State::BlockDoc;
                    }
                }
                State::BlockDoc => {
                    if c == '*' {
                        self.state = State::BlockDocMaybeEnd;
                    } else {
                        self.temp.push(c);
                    }
                }
                State::BlockDocMaybeEnd => {
                    if c == '/' {
                        let text = self.temp.trim().to_string();
                        if !text.is_empty() {
                            self.docs.push(ScriptTokDoc {
                                next_token: self.tokens.len() as u32,
                                text,
                            });
                        }
                        self.temp.clear();
                        self.state = State::Whitespace;
                    } else if c == '*' {
                        self.temp.push('*');
                        // stay: this `*` may begin the closer
                    } else {
                        self.temp.push('*');
                        self.temp.push(c);
                        self.state = State::BlockDoc;
                    }
                }
                State::Number(mut nl) => {
                    // Whether `c` continues the number.
                    let mut consumed = true;
                    if self.unit_start.is_some() {
                        self.temp.push(c);
                    } else if nl.radix_float_err {
                        consumed = c.is_alphanumeric() || c == '_' || c == '$';
                    } else if nl.radix == NumberRadix::Decimal && !nl.has_dot && !nl.has_exp && !nl.last_was_sep
                        && self.temp == "0" && matches!(c, 'x' | 'X' | 'b' | 'B' | 'o' | 'O')
                    {
                        self.temp.clear();
                        nl.radix = match c {
                            'x' | 'X' => NumberRadix::Hex,
                            'b' | 'B' => NumberRadix::Binary,
                            _ => NumberRadix::Octal,
                        };
                        nl.radix_prefix = Some(c);
                        nl.has_any_digit = false;
                    } else if c == '_' {
                        // A digit separator: never part of the digits.
                        nl.last_was_sep = true;
                    } else if let Some(valid) = nl.radix.digit(c) {
                        if valid {
                            self.temp.push(c);
                        } else {
                            nl.has_bad_digit = true;
                        }
                        nl.has_any_digit = true;
                        nl.last_was_sep = false;
                        if nl.has_exp {
                            nl.exp_has_digit = true;
                        }
                    } else if c == '.' && (nl.radix != NumberRadix::Decimal || (!nl.has_dot && !nl.has_exp)) {
                        nl.pending_dot = true;
                    } else if matches!(c, 'e' | 'E') && nl.radix == NumberRadix::Decimal && !nl.has_exp {
                        nl.pending_exp = Some(c);
                    } else if c.is_alphabetic() || c == '$' || (nl.radix == NumberRadix::Decimal && c == '°') {
                        // A suffix: a whole identifier run (`u32`, `px`, `inch`),
                        // classified when the number ends.
                        nl.had_sep_before_suffix = nl.last_was_sep;
                        self.unit_start = Some(self.temp.len());
                        self.temp.push(c);
                    } else if c == '%' && nl.radix == NumberRadix::Decimal && self.units.lookup("%").is_some() {
                        // Defer until the next character (or finish) decides
                        // whether this is a unit suffix or a modulo operator.
                        self.unit_start = Some(self.temp.len());
                        self.temp.push(c);
                    } else {
                        consumed = false;
                    }
                    if consumed {
                        self.state = State::Number(nl);
                    } else {
                        self.emit_number(nl);
                        if c == '#' {
                            self.state = State::Color;
                            self.temp.push(c);
                        } else if is_operator(c) {
                            self.state = State::Operator;
                            self.temp.push(c);
                        } else if is_separator(c) {
                            self.emit_separator(c);
                            self.state = State::Whitespace;
                        } else if c == '"' {
                            self.state = State::String(true);
                        } else if c == '\'' {
                            self.state = State::String(false);
                        } else if let Some(tok) = is_block(c) {
                            self.emit_token_here(tok);
                            self.state = State::Whitespace;
                        } else {
                            self.state = State::Whitespace;
                        }
                    }
                }
                State::RustValue => {
                    if c >= '0' && c <= '9' {
                        self.temp.push(c);
                    } else {
                        if c == ')' {
                            self.tok_end = self.pos;
                        }
                        self.emit_rust_value();
                        self.state = State::Whitespace
                    }
                }
                State::Color => {
                    if self.temp.len() == 0 && c == '(' {
                        self.state = State::RustValue
                    } else if c >= '0' && c <= '9' || c >= 'a' && c <= 'f' || c >= 'A' && c <= 'F' {
                        self.temp.push(c);
                        if self.temp.len() == 8 {
                            self.tok_end = self.pos;
                            self.emit_color();
                            self.state = State::Whitespace
                        }
                    } else if c == 'x' && self.temp.len() == 0 { // eat first x
                    } else if c == '_' || c == '$' || c.is_alphabetic() {
                        self.emit_color();
                        self.state = State::Identifier;
                        self.temp.push(c);
                    } else if c == '#' {
                        self.emit_color();
                        self.state = State::Color;
                        self.temp.push(c);
                    } else if is_operator(c) {
                        self.emit_color();
                        self.state = State::Operator;
                        self.temp.push(c);
                    } else if is_separator(c) {
                        self.emit_color();
                        self.emit_separator(c);
                        self.state = State::Whitespace;
                    } else if c == '"' {
                        self.emit_color();
                        self.state = State::String(true);
                    } else if c == '\'' {
                        self.emit_color();
                        self.state = State::String(false);
                    } else if let Some(tok) = is_block(c) {
                        self.emit_color();
                        self.emit_token_here(tok);
                        self.state = State::Whitespace;
                    } else {
                        self.emit_color();
                        self.state = State::Whitespace;
                    }
                }
            }
            // A token begins at this character when none was being lexed, or
            // when this character ended the one that was.
            if self.state.lexing_token()
                && !was_in_string
                && (!was_lexing || self.tokens.len() != tokens_before)
            {
                self.lex_start = self.pos - 1;
            }
            // Register the newline AFTER this char's token emission, so a token
            // terminated BY this newline keeps whatever preceded it, and the flag
            // attaches to the NEXT token instead.
            if c == '\n' {
                self.newline_pending = true;
            }
            if c.is_whitespace() {
                self.space_pending = true;
            }
        }
        &self.tokens[start..self.tokens.len()]
    }
}

/// One token of a source as the real tokenizer reads it, with the bytes it
/// was written in. Nothing is evaluated or parsed.
#[relax_api(handle, clone, run)]
#[derive(Clone, Debug)]
pub struct LexedToken {
    pub token: ScriptToken,
    /// Byte range in the source.
    pub span: std::ops::Range<usize>,
    /// A string token's value, escapes resolved.
    pub string: Option<String>,
    pub preceded_by_newline: bool,
    pub preceded_by_space: bool,
}

/// What a lexed token reads as (LexedToken::view).
#[relax_api(plain, run)]
#[repr(C)]
pub struct LexedTokenView<'a> {
    pub token: &'a ScriptToken,
    pub start: usize,
    pub end: usize,
    pub string: &'a str,
    pub has_string: bool,
    pub preceded_by_newline: bool,
    pub preceded_by_space: bool,
}

/// What ScriptTokenizer::view answers.
#[relax_api(plain, run)]
#[repr(C)]
pub struct TokenizerView<'a> {
    pub tokens: &'a [ScriptTokenPos],
    pub row: u32,
    pub col: u32,
    pub found: bool,
}

#[relax_api(marked, run)]
impl LexedToken {
    #[relax_api(run)]
    pub fn view(&self) -> LexedTokenView<'_> {
        LexedTokenView {
            token: &self.token,
            start: self.span.start,
            end: self.span.end,
            string: self.string.as_deref().unwrap_or(""),
            has_string: self.string.is_some(),
            preceded_by_newline: self.preceded_by_newline,
            preceded_by_space: self.preceded_by_space,
        }
    }

    #[inline(always)]
    pub fn span(&self) -> std::ops::Range<usize> { self.start()..self.end() }

    #[inline]
    pub fn token(&self) -> &ScriptToken { self.view().token }
    #[inline]
    pub fn start(&self) -> usize { self.view().start }
    #[inline]
    pub fn end(&self) -> usize { self.view().end }
    #[inline]
    pub fn string(&self) -> Option<&str> { let v = self.view(); v.has_string.then_some(v.string) }
    #[inline]
    pub fn preceded_by_newline(&self) -> bool { self.view().preceded_by_newline }
    #[inline]
    pub fn preceded_by_space(&self) -> bool { self.view().preceded_by_space }
}

/// The tokens of `source`, each with its byte range. Comments are not
/// tokens: they stay in the gaps between ranges, so a host that edits by
/// range keeps them. This is the tokenizer a script runs on, so anything
/// the language reads as one token is one token here.
#[inline(always)]
pub fn lex(source: &str) -> Vec<LexedToken> {
    let mut out = Vec::new();
    lex_into(source, &mut ScriptLexedOut::new(&mut out));
    out
}

/// [`lex`] with the host's registered number suffixes.
#[inline(always)]
pub fn lex_with(source: &str, units: &UnitTable) -> Vec<LexedToken> {
    let mut out = Vec::new();
    lex_into_with(source, units, &mut ScriptLexedOut::new(&mut out));
    out
}

#[relax_api(run)]
pub fn lex_into(source: &str, out: &mut ScriptLexedOut) {
    lex_into_with(source, &UnitTable::standard(), out);
}

/// [`lex_into`] with the host's registered number suffixes.
#[relax_api(run)]
pub fn lex_into_with(source: &str, units: &UnitTable, out: &mut ScriptLexedOut) {
    let mut heap = ScriptHeap::default();
    let mut tokenizer = ScriptTokenizer::with_units(units.clone());
    tokenizer.tokenize(source, &mut heap);
    tokenizer.finish(&mut heap);
    let mut bytes: Vec<usize> = source.char_indices().map(|(at, _)| at).collect();
    bytes.push(source.len());
    for pos in &tokenizer.tokens {
            let span = pos.span();
            let string = pos.token.as_string().and_then(|value| heap.string_with(value, |_, text| text.to_string()));
            out.push(&LexedToken {
                token: pos.token,
                span: bytes[span.start.min(bytes.len() - 1)]..bytes[span.end.min(bytes.len() - 1)],
                string,
                preceded_by_newline: pos.preceded_by_newline,
                preceded_by_space: pos.preceded_by_space,
            });
    }
}

#[cfg(all(test, not(all(target_arch = "wasm32", target_feature = "atomics"))))]
#[path = "../../src/test_alloc.rs"]
mod test_alloc;

#[cfg(test)]
mod tests {
    use super::*;

    /// Source of a length already lexed costs no allocation: numbers of every form, registered
    /// units, exponents past any double, and names. The tokens say what the source does.
    #[cfg(not(all(target_arch = "wasm32", target_feature = "atomics")))]
    #[test]
    fn a_warm_tokenizer_allocates_nothing() {
        let mut heap = ScriptHeap::default();
        let mut tokenizer = ScriptTokenizer::default();
        let line = "12 0.5 1e-3 0x1f 3u32 2.5V 10px 2.5ms 18mm 1e-2147483648ms 1e9223372036854775807ms 1e-9223372036854775808ms 1e99999999999999999999ms 0b101 -128i8 1_000.5_f32 1ux 0xg 1e 99999999999999999999 #f80 a+b;\n";
        let source = line.repeat(20);
        tokenizer.tokenize(&source, &mut heap);
        let tokens = tokenizer.tokens.len();
        tokenizer.clear();
        let allocations = test_alloc::measured(|| { tokenizer.tokenize(&source, &mut heap); });
        assert_eq!((allocations, tokenizer.tokens.len()), (0, tokens));

        use ScriptTokenTag::{F64, U32, U40};
        let expected = [
            ("12", U40, 12.0), ("0.5", F64, 0.5), ("1e-3", F64, 1e-3), ("0x1f", U40, 31.0), ("3u32", U32, 3.0), ("2.5", F64, 2.5),
            ("V", ScriptTokenTag::Identifier, 0.0), ("10px", F64, 10.0), ("2.5ms", F64, 0.0025), ("18mm", F64, 0.018),
            ("1e-2147483648ms", F64, 0.0), ("1e9223372036854775807ms", F64, f64::INFINITY), ("1e-9223372036854775808ms", F64, 0.0),
            ("1e99999999999999999999ms", F64, f64::INFINITY),
        ];
        for (token, (text, kind, value)) in tokenizer.tokens.iter().zip(expected) {
            let span = token.span();
            assert_eq!((&source[span], token.token.kind()), (text, kind));
            assert_eq!(token.token.number_f64().unwrap_or(0.0), value, "{text}");
        }
        let invalid = |kind| tokenizer.tokens.iter().filter(|t| matches!(t.token, ScriptToken::InvalidNumber(k) if k == kind)).count();
        assert_eq!((invalid(InvalidNumberKind::EmptyDigits), invalid(InvalidNumberKind::IncompleteExponent)), (20, 20), "0xg and 1e");
    }

    #[test]
    fn numbers_keep_the_token_buffer() {
        let mut heap = ScriptHeap::default();
        let mut tokenizer = ScriptTokenizer::default();
        tokenizer.tokenize("a_name_that_sizes_the_buffer ", &mut heap);
        let buffer = (tokenizer.temp.as_ptr(), tokenizer.temp.capacity());
        tokenizer.tokenize("12 0.5 0x1f 3u32 1ux 2.5V 0xg 1e 7", &mut heap);
        tokenizer.finish(&mut heap);
        assert_eq!((tokenizer.temp.as_ptr(), tokenizer.temp.capacity()), buffer);
        let (x, v) = (tokenizer.tokens[6], tokenizer.tokens[8]);
        assert!(matches!(x.token, ScriptToken::Identifier(id) if id == id!(x)) && x.end - x.start == 1);
        assert!(matches!(v.token, ScriptToken::Identifier(id) if id == id!(V)) && v.end - v.start == 1);
        assert_eq!(tokenizer.tokens.len(), 12);
    }

    #[test]
    fn unicode_identifier_does_not_underflow_its_token_position() {
        let mut heap = ScriptHeap::default();
        let mut tokenizer = ScriptTokenizer::default();

        tokenizer.tokenize("\u{540d} ", &mut heap);

        assert_eq!(tokenizer.tokens.len(), 1);
        // Same position convention as an ASCII identifier of the same length.
        let mut ascii = ScriptTokenizer::default();
        ascii.tokenize("a ", &mut heap);
        assert_eq!(
            tokenizer.token_start_row_col(0),
            ascii.token_start_row_col(0)
        );
    }

    #[test]
    fn token_rows_and_columns_match_a_scan_of_the_source() {
        // Rows and columns come from the line index; they are what a scan
        // of the source up to the token gives, for a source streamed in
        // pieces (a provisional last token in between) too.
        fn scan(source: &str, at: usize) -> Option<(u32, u32)> {
            let (mut line, mut start) = (0, 0);
            for (i, c) in source.chars().enumerate() {
                if i >= at {
                    return Some((line, (i - start) as u32));
                }
                if c == '\n' {
                    start = i + 1;
                    line += 1;
                }
            }
            None
        }
        let mut heap = ScriptHeap::default();
        let mut tokenizer = ScriptTokenizer::default();
        let source = "let a = 1\n\n  b: \u{540d}+ 2\nc(3, 4)\n   x";
        for piece in ["let a = 1\n", "\n  b: \u{540d}", "+ 2\nc(3, 4)\n   x"] {
            tokenizer.tokenize(piece, &mut heap);
            tokenizer.push_pending_token(&mut heap);
        }
        assert!(tokenizer.tokens.len() > 8);
        for (i, token) in tokenizer.tokens.iter().enumerate() {
            assert_eq!(tokenizer.token_start_row_col(i as u32), scan(source, token.start()), "token {i}");
        }

        tokenizer.clear();
        tokenizer.tokenize("ab = \"hi\" #(0) 12u #fff\n  @(12) => x", &mut heap);
        tokenizer.finish(&mut heap);
        let expected = [(0, 0), (0, 3), (0, 5), (0, 10), (0, 15), (0, 19), (1, 2), (1, 8), (1, 11)];
        assert_eq!(tokenizer.tokens.len(), expected.len());
        for (i, at) in expected.into_iter().enumerate() {
            assert_eq!(tokenizer.token_start_row_col(i as u32), Some(at), "token {i} starts where it is written");
        }
    }

    #[test]
    fn numeric_underscores_stay_in_the_pending_number_until_a_separator() {
        let mut heap = ScriptHeap::default();
        let mut tokenizer = ScriptTokenizer::default();

        tokenizer.tokenize("0_;1_000;1.5_;1e2_;", &mut heap);

        assert_eq!(tokenizer.tokens.len(), 8);
        assert_eq!(tokenizer.tokens[0].token.as_u40(), Some(0));
        assert_eq!(tokenizer.tokens[2].token.as_u40(), Some(1_000));
        assert_eq!(tokenizer.tokens[4].token.as_f64(), Some(1.5));
        assert_eq!(tokenizer.tokens[6].token.as_f64(), Some(100.0));
        for separator in [1, 3, 5, 7] {
            assert!(matches!(
                tokenizer.tokens[separator].token,
                ScriptToken::Separator(_)
            ));
        }
    }

    #[test]
    fn numeric_underscore_before_whitespace_flushes_through_the_number_path() {
        // The old tokenizer moved to Whitespace on `_` while keeping the
        // buffered digits; the terminal preflight marker `\n;` then reached
        // emit_separator with stale text and panicked.
        let mut heap = ScriptHeap::default();
        let mut tokenizer = ScriptTokenizer::default();

        tokenizer.tokenize("1_000", &mut heap);
        tokenizer.tokenize("\n;", &mut heap);

        assert_eq!(tokenizer.tokens.len(), 2);
        assert_eq!(tokenizer.tokens[0].token.as_u40(), Some(1_000));
        assert!(matches!(tokenizer.tokens[1].token, ScriptToken::Separator(_)));

        let mut tokenizer = ScriptTokenizer::default();
        tokenizer.tokenize("1_ 2;", &mut heap);
        assert_eq!(tokenizer.tokens.len(), 3);
        assert_eq!(tokenizer.tokens[0].token.as_u40(), Some(1));
        assert_eq!(tokenizer.tokens[1].token.as_u40(), Some(2));
        assert!(matches!(tokenizer.tokens[2].token, ScriptToken::Separator(_)));
    }

    #[test]
    fn tokens_carry_the_exact_characters_they_were_written_in() {
        let source = "Rect{a:-1.5 b: @ease_out c: #ff5a36, d: \"h\\\"i\" // note\n e: vec2(1..2) f: 1.0f g: x->y}\n";
        let mut heap = ScriptHeap::default();
        let mut tokenizer = ScriptTokenizer::default();
        tokenizer.tokenize(source, &mut heap);
        tokenizer.finish(&mut heap);
        let chars: Vec<char> = source.chars().collect();
        let texts: Vec<String> = tokenizer
            .tokens
            .iter()
            .map(|token| chars[token.span()].iter().collect())
            .collect();
        assert_eq!(
            texts,
            [
                "Rect", "{", "a", ":", "-", "1.5", "b", ":", "@", "ease_out", "c", ":", "#ff5a36", ",", "d", ":",
                "\"h\\\"i\"", "e", ":", "vec2", "(", "1", "..", "2", ")", "f", ":", "1.0f", "g", ":", "x", "->", "y", "}"
            ]
        );
    }

    #[test]
    fn stars_are_a_power_a_product_or_a_comment() {
        for (source, want) in [
            ("a**b", &["a", "**", "b"][..]),
            ("a ** -b*c", &["a", "**", "-", "b", "*", "c"]),
            ("a*=2", &["a", "*=", "2"]),
            ("/** doc ** */ a /**/ * /* **x */ b", &["a", "*", "b"]),
            ("1..=5 1..5", &["1", "..=", "5", "1", "..", "5"]),
            ("use mod.std.*\n", &["use", "mod", ".", "std", ".", "*"]),
        ] {
            let tokens = lex(source);
            let texts: Vec<&str> = tokens.iter().map(|token| &source[token.span()]).collect();
            assert_eq!(texts, want, "{source}");
        }
    }

    #[test]
    fn rust_value_spans_include_closing_paren() {
        fn spans(source: &str) -> Vec<&str> {
            lex(source).iter()
                .filter(|token| token.token().kind() == ScriptTokenTag::RustValue)
                .map(|token| &source[token.span()])
                .collect()
        }

        assert_eq!(spans("a: #(0), b: @(12)}"), ["#(0)", "@(12)"], "both placeholder forms end at their closing parenthesis");
        assert_eq!(spans("#(0)"), ["#(0)"], "a complete placeholder at EOF includes its closing parenthesis");
        assert_eq!(spans("#(0"), ["#(0"], "an unfinished placeholder ends at EOF");
        assert_eq!(spans("#(0\n"), ["#(0"], "an unfinished placeholder excludes the following newline");
        assert_eq!(spans("@(+"), ["@("], "a malformed placeholder excludes the following operator");
    }

    /// A raw literal is one token through its matching delimiter, its
    /// backslashes and inner quotes kept as written, and a lone `r#` opens none.
    #[test]
    fn raw_strings_preserve_contents_and_literal_spans() {
        let source = r###"a: r"x\ge{1}" b: r#"say "hi" \n"# c: r##"one "# two"## d: r#x after"###;
        let mut tokens = lex(source).into_iter();
        for (literal, contents) in [
            (r#"r"x\ge{1}""#, r"x\ge{1}"),
            (r##"r#"say "hi" \n"#"##, r#"say "hi" \n"#),
            (r###"r##"one "# two"##"###, r##"one "# two"##),
        ] {
            // Each field starts with its name and a colon.
            let token = tokens.nth(2).unwrap_or_else(|| panic!("missing raw literal {literal}"));
            assert_eq!(token.string(), Some(contents), "{literal} lost its raw contents");
            assert_eq!(&source[token.span()], literal, "{literal} span must include both delimiters");
        }
        let field = tokens.next().expect("missing field after the last raw literal");
        assert_eq!(&source[field.span()], "d", "the last raw literal must end before field d");
        let prefix = tokens.nth(1).expect("missing token after d:");
        assert!(prefix.string().is_none(), "r#x opened a raw string without a quote");
        let after = tokens.last().expect("r#x swallowed the following identifier");
        assert_eq!(&source[after.span()], "after", "lexing must resume after r#x");
    }
}

/// Synchronous output into a caller-owned vector; opaque elements are cloned natively.
#[relax_api(plain, run)]
#[repr(C)]
pub struct ScriptLexedOut<'a> {
    ctx: *mut u8,
    push: unsafe extern "C-unwind" fn(*mut u8, *const LexedToken),
    _out: std::marker::PhantomData<&'a mut Vec<LexedToken>>,
}
impl<'a> ScriptLexedOut<'a> {
    #[inline(always)]
    pub fn new(out: &'a mut Vec<LexedToken>) -> Self {
        unsafe extern "C-unwind" fn push(ctx: *mut u8, value: *const LexedToken) {
            (&mut *(ctx as *mut Vec<LexedToken>)).push((&*value).clone());
        }
        Self { ctx: out as *mut _ as *mut u8, push, _out: std::marker::PhantomData }
    }
    pub fn push(&mut self, value: &LexedToken) {
        unsafe { (self.push)(self.ctx, value) }
    }
}
