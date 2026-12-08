#![forbid(unsafe_code)]

//! Lexer for GLSL ES 1.00 and GLSL ES 3.00 with line/column spans.

use makepad_web_types::GpuError;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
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
    IntLit(i64),
    UintLit(u64),
    FloatLit(f64),
    BoolLit(bool),
    // Keywords
    KwVoid, KwStruct, KwConst, KwIn, KwOut, KwInOut, KwUniform, KwAttribute, KwVarying,
    KwLayout, KwFlat, KwSmooth, KwCentroid, KwInvariant, KwPrecision, KwLowp, KwMediump, KwHighp,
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

pub fn lex_glsl(source: &str) -> Result<Vec<GlslToken>, GpuError> {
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
                "layout" => GlslTokKind::KwLayout,
                "flat" => GlslTokKind::KwFlat,
                "smooth" => GlslTokKind::KwSmooth,
                "centroid" => GlslTokKind::KwCentroid,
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
                "case" => GlslTokKind::KwCase,
                "default" => GlslTokKind::KwDefault,
                "break" => GlslTokKind::KwBreak,
                "continue" => GlslTokKind::KwContinue,
                "return" => GlslTokKind::KwReturn,
                "discard" => GlslTokKind::KwDiscard,
                _ => GlslTokKind::Ident(word.to_string()),
            };
            out.push(GlslToken { kind, span });
            continue;
        }
        if c.is_ascii_digit() || (c == b'.' && b.get(i + 1).is_some_and(u8::is_ascii_digit)) {
            let start = i;
            if c == b'0' && matches!(b.get(i + 1), Some(b'x' | b'X')) {
                i += 2;
                col += 2;
                while i < b.len() && b[i].is_ascii_hexdigit() {
                    i += 1;
                    col += 1;
                }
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
            let mut is_float = false;
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
                col += 1;
            }
            if i < b.len() && b[i] == b'.' {
                is_float = true;
                i += 1;
                col += 1;
                while i < b.len() && b[i].is_ascii_digit() {
                    i += 1;
                    col += 1;
                }
            }
            if i < b.len() && matches!(b[i], b'e' | b'E') {
                is_float = true;
                i += 1;
                col += 1;
                if i < b.len() && matches!(b[i], b'+' | b'-') {
                    i += 1;
                    col += 1;
                }
                while i < b.len() && b[i].is_ascii_digit() {
                    i += 1;
                    col += 1;
                }
            }
            let num_end = i;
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
            let raw = &source[start..num_end];
            let kind = if is_float {
                let v = raw.parse::<f64>().map_err(|_| {
                    GpuError::ShaderCompile(format!("line {line}:{col}: invalid float literal '{raw}'"))
                })?;
                GlslTokKind::FloatLit(v)
            } else if is_uint {
                let v = if raw.len() > 1 && raw.starts_with('0') {
                    u64::from_str_radix(&raw[1..], 8)
                } else {
                    raw.parse::<u64>()
                }
                .map_err(|_| GpuError::ShaderCompile(format!("line {line}:{col}: invalid uint literal '{raw}'")))?;
                GlslTokKind::UintLit(v)
            } else {
                let v = if raw.len() > 1 && raw.starts_with('0') {
                    i64::from_str_radix(&raw[1..], 8)
                } else {
                    raw.parse::<i64>()
                }
                .map_err(|_| GpuError::ShaderCompile(format!("line {line}:{col}: invalid int literal '{raw}'")))?;
                GlslTokKind::IntLit(v)
            };
            out.push(GlslToken { kind, span });
            continue;
        }

        let next = b.get(i + 1).copied();
        let next2 = b.get(i + 2).copied();
        let (kind, adv) = match (c, next, next2) {
            (b'<', Some(b'<'), Some(b'=')) => (GlslTokKind::ShlAssign, 3),
            (b'>', Some(b'>'), Some(b'=')) => (GlslTokKind::ShrAssign, 3),
            (b'+', Some(b'+'), _) => (GlslTokKind::PlusPlus, 2),
            (b'-', Some(b'-'), _) => (GlslTokKind::MinusMinus, 2),
            (b'<', Some(b'<'), _) => (GlslTokKind::Shl, 2),
            (b'>', Some(b'>'), _) => (GlslTokKind::Shr, 2),
            (b'<', Some(b'='), _) => (GlslTokKind::Le, 2),
            (b'>', Some(b'='), _) => (GlslTokKind::Ge, 2),
            (b'=', Some(b'='), _) => (GlslTokKind::EqEq, 2),
            (b'!', Some(b'='), _) => (GlslTokKind::BangEq, 2),
            (b'&', Some(b'&'), _) => (GlslTokKind::AndAnd, 2),
            (b'|', Some(b'|'), _) => (GlslTokKind::OrOr, 2),
            (b'^', Some(b'^'), _) => (GlslTokKind::CaretCaret, 2),
            (b'+', Some(b'='), _) => (GlslTokKind::PlusAssign, 2),
            (b'-', Some(b'='), _) => (GlslTokKind::MinusAssign, 2),
            (b'*', Some(b'='), _) => (GlslTokKind::StarAssign, 2),
            (b'/', Some(b'='), _) => (GlslTokKind::SlashAssign, 2),
            (b'%', Some(b'='), _) => (GlslTokKind::PercentAssign, 2),
            (b'&', Some(b'='), _) => (GlslTokKind::AmpAssign, 2),
            (b'|', Some(b'='), _) => (GlslTokKind::PipeAssign, 2),
            (b'^', Some(b'='), _) => (GlslTokKind::CaretAssign, 2),
            (b'(', _, _) => (GlslTokKind::LParen, 1),
            (b')', _, _) => (GlslTokKind::RParen, 1),
            (b'{', _, _) => (GlslTokKind::LBrace, 1),
            (b'}', _, _) => (GlslTokKind::RBrace, 1),
            (b'[', _, _) => (GlslTokKind::LBracket, 1),
            (b']', _, _) => (GlslTokKind::RBracket, 1),
            (b';', _, _) => (GlslTokKind::Semi, 1),
            (b',', _, _) => (GlslTokKind::Comma, 1),
            (b'.', _, _) => (GlslTokKind::Dot, 1),
            (b'?', _, _) => (GlslTokKind::Question, 1),
            (b':', _, _) => (GlslTokKind::Colon, 1),
            (b'+', _, _) => (GlslTokKind::Plus, 1),
            (b'-', _, _) => (GlslTokKind::Minus, 1),
            (b'*', _, _) => (GlslTokKind::Star, 1),
            (b'/', _, _) => (GlslTokKind::Slash, 1),
            (b'%', _, _) => (GlslTokKind::Percent, 1),
            (b'!', _, _) => (GlslTokKind::Bang, 1),
            (b'~', _, _) => (GlslTokKind::Tilde, 1),
            (b'&', _, _) => (GlslTokKind::Amp, 1),
            (b'|', _, _) => (GlslTokKind::Pipe, 1),
            (b'^', _, _) => (GlslTokKind::Caret, 1),
            (b'<', _, _) => (GlslTokKind::Lt, 1),
            (b'>', _, _) => (GlslTokKind::Gt, 1),
            (b'=', _, _) => (GlslTokKind::Assign, 1),
            _ => {
                return Err(GpuError::ShaderCompile(format!(
                    "line {line}:{col}: unexpected character '{}'",
                    c as char
                )));
            }
        };
        out.push(GlslToken { kind, span });
        i += adv;
        col += adv as u32;
    }

    out.push(GlslToken { kind: GlslTokKind::Eof, span: Span { line, col } });
    Ok(out)
}
