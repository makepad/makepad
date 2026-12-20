#![forbid(unsafe_code)]

//! Lexer for GLSL ES 1.00 and GLSL ES 3.00 with line/column spans.

use makepad_web_types::GpuError;

use crate::lex::{scan_number, punctuation, Number};

use crate::glsl_keywords::{classify_word, WordClass};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Span {
    pub line: u32,
    pub col: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct GlslToken {
    pub kind: GlslTokKind,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq)]
pub enum GlslTokKind {
    Ident(String),
    /// Built-in type name of the shader's language version.
    TypeName(String),
    IntLit(i64),
    UintLit(u64),
    FloatLit(f64),
    BoolLit(bool),
    // Keywords
    KwVoid, KwStruct, KwConst, KwIn, KwOut, KwInOut, KwUniform, KwAttribute, KwVarying,
    KwLayout, KwFlat, KwSmooth, KwNoPerspective, KwCentroid, KwSample, KwInvariant, KwPrecision, KwLowp, KwMediump, KwHighp,
    KwIf, KwElse, KwFor, KwWhile, KwDo, KwSwitch, KwCase, KwDefault,
    KwBreak, KwContinue, KwReturn, KwDiscard,
    // Punctuation & operators
    LParen, RParen, LBrace, RBrace, LBracket, RBracket,
    Semi, Comma, Dot, Question, Colon,
    Plus, Minus, Star, Slash, Percent,
    Bang, Tilde, Amp, Pipe, Caret,
    PlusPlus, MinusMinus,
    Shl, Shr,
    Lt, Le, Gt, Ge, EqEq, BangEq,
    AndAnd, OrOr, CaretCaret,
    Assign, PlusAssign, MinusAssign, StarAssign, SlashAssign, PercentAssign,
    AmpAssign, PipeAssign, CaretAssign, ShlAssign, ShrAssign,
    Eof,
}

pub fn lex_glsl(source: &str, es3: bool) -> Result<Vec<GlslToken>, GpuError> {
    let b = source.as_bytes();
    let mut out = Vec::with_capacity(source.len() / 4);
    let mut i = 0usize;
    let mut line = 1u32;
    let mut col = 1u32;

    while i < b.len() {
        let c = b[i];
        if c == b'\n' {
            i += 1;
            line += 1;
            col = 1;
            continue;
        }
        if c == b' ' || c == b'\t' || c == b'\r' || c == 0x0c {
            i += 1;
            col += 1;
            continue;
        }
        let span = Span { line, col };
        if c.is_ascii_alphabetic() || c == b'_' {
            let start = i;
            i += 1;
            col += 1;
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                i += 1;
                col += 1;
            }
            let word = &source[start..i];
            let kind = match word {
                "true" => GlslTokKind::BoolLit(true),
                "false" => GlslTokKind::BoolLit(false),
                "void" => GlslTokKind::KwVoid,
                "struct" => GlslTokKind::KwStruct,
                "const" => GlslTokKind::KwConst,
                "in" => GlslTokKind::KwIn,
                "out" => GlslTokKind::KwOut,
                "inout" => GlslTokKind::KwInOut,
                "uniform" => GlslTokKind::KwUniform,
                "attribute" => GlslTokKind::KwAttribute,
                "varying" => GlslTokKind::KwVarying,
                "layout" if es3 => GlslTokKind::KwLayout,
                "flat" => GlslTokKind::KwFlat,
                "smooth" if es3 => GlslTokKind::KwSmooth,
                "noperspective" if es3 => GlslTokKind::KwNoPerspective,
                "centroid" if es3 => GlslTokKind::KwCentroid,
                "sample" if es3 => GlslTokKind::KwSample,
                "invariant" => GlslTokKind::KwInvariant,
                "precision" => GlslTokKind::KwPrecision,
                "lowp" => GlslTokKind::KwLowp,
                "mediump" => GlslTokKind::KwMediump,
                "highp" => GlslTokKind::KwHighp,
                "if" => GlslTokKind::KwIf,
                "else" => GlslTokKind::KwElse,
                "for" => GlslTokKind::KwFor,
                "while" => GlslTokKind::KwWhile,
                "do" => GlslTokKind::KwDo,
                "switch" => GlslTokKind::KwSwitch,
                "case" if es3 => GlslTokKind::KwCase,
                "default" => GlslTokKind::KwDefault,
                "break" => GlslTokKind::KwBreak,
                "continue" => GlslTokKind::KwContinue,
                "return" => GlslTokKind::KwReturn,
                "discard" => GlslTokKind::KwDiscard,
                _ => match classify_word(word, es3) {
                    WordClass::Ident => GlslTokKind::Ident(word.to_string()),
                    WordClass::Type => GlslTokKind::TypeName(word.to_string()),
                    WordClass::Reserved => {
                        return Err(GpuError::ShaderCompile(format!("GLSL line {line}:{}: '{word}' is a reserved word", span.col)));
                    }
                },
            };
            out.push(GlslToken { kind, span });
            continue;
        }
        if let Some((number, end)) = scan_number(b, i) {
            let start = i;
            i = end;
            col += (end - start) as u32;
            if number == Number::Hex {
                let digits = &source[start + 2..i];
                let val = u64::from_str_radix(digits, 16).map_err(|_| {
                    GpuError::ShaderCompile(format!("line {line}:{col}: invalid hex literal"))
                })?;
                if matches!(b.get(i), Some(b'u' | b'U')) {
                    i += 1;
                    col += 1;
                    out.push(GlslToken { kind: GlslTokKind::UintLit(val), span });
                } else {
                    out.push(GlslToken { kind: GlslTokKind::IntLit(val as i64), span });
                }
                continue;
            }
            let mut is_float = number == Number::Float;
            let raw = &source[start..end];
            let mut is_uint = false;
            if i < b.len() && matches!(b[i], b'f' | b'F') {
                is_float = true;
                i += 1;
                col += 1;
            } else if !is_float && i < b.len() && matches!(b[i], b'u' | b'U') {
                is_uint = true;
                i += 1;
                col += 1;
            }
            let kind = if is_float {
                let v = raw.parse::<f64>().map_err(|_| {
                    GpuError::ShaderCompile(format!("line {line}:{col}: invalid float literal '{raw}'"))
                })?;
                GlslTokKind::FloatLit(v)
            } else {
                let (digits, radix) = if raw.len() > 1 && raw.starts_with('0') {
                    (&raw[1..], 8)
                } else {
                    (raw, 10)
                };
                if is_uint {
                    u64::from_str_radix(digits, radix).map(GlslTokKind::UintLit)
                } else {
                    i64::from_str_radix(digits, radix).map(GlslTokKind::IntLit)
                }.map_err(|_| {
                    let ty = if is_uint { "uint" } else { "int" };
                    GpuError::ShaderCompile(format!("line {line}:{col}: invalid {ty} literal '{raw}'"))
                })?
            };
            out.push(GlslToken { kind, span });
            continue;
        }

        let (kind, adv) = match &b[i..] {
            [b'?', ..] => (GlslTokKind::Question, 1),
            [b'^', b'^', ..] => (GlslTokKind::CaretCaret, 2),
            bytes => punctuation!(bytes, GlslTokKind).ok_or_else(|| {
                GpuError::ShaderCompile(format!("line {line}:{col}: unexpected character '{}'", c as char))
            })?,
        };
        out.push(GlslToken { kind, span });
        i += adv;
        col += adv as u32;
    }

    out.push(GlslToken { kind: GlslTokKind::Eof, span: Span { line, col } });
    Ok(out)
}
