#![forbid(unsafe_code)]

//! Lexer for WGSL 1.0 (handling nested block comments, attributes `@...`,
//! numeric suffixes `f`/`h`/`i`/`u`, and line/column spans).

use makepad_web_types::GpuError;

use crate::glsl_lex::Span;

#[derive(Clone, Debug, PartialEq)]
pub struct WgslToken {
    pub kind: WgslTokKind,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq)]
pub enum WgslTokKind {
    Ident(String),
    AbstractInt(i64),
    I32Lit(i32),
    U32Lit(u32),
    AbstractFloat(f64),
    F32Lit(f32),
    F16Lit(f32),
    BoolLit(bool),
    // Keywords
    KwEnable, KwDiagnostic, KwRequires, KwStruct, KwAlias, KwConst, KwOverride,
    KwVar, KwLet, KwFn, KwIf, KwElse, KwSwitch, KwCase, KwDefault,
    KwFor, KwWhile, KwLoop, KwContinuing, KwBreak, KwContinue, KwReturn, KwDiscard,
    // Punctuation & operators
    At, Arrow,
    LParen, RParen, LBrace, RBrace, LBracket, RBracket,
    Semi, Comma, Dot, Colon, Underscore,
    Plus, Minus, Star, Slash, Percent,
    Bang, Tilde, Amp, Pipe, Caret,
    PlusPlus, MinusMinus,
    Shl, Shr,
    Lt, Le, Gt, Ge, EqEq, BangEq,
    AndAnd, OrOr,
    Assign, PlusAssign, MinusAssign, StarAssign, SlashAssign, PercentAssign,
    AmpAssign, PipeAssign, CaretAssign, ShlAssign, ShrAssign,
    Eof,
}

pub fn lex_wgsl(source: &str) -> Result<Vec<WgslToken>, GpuError> {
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
        if c == b' ' || c == b'\t' || c == b'\r' {
            i += 1;
            col += 1;
            continue;
        }
        // Line comment
        if c == b'/' && b.get(i + 1) == Some(&b'/') {
            i += 2;
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Nested block comment
        if c == b'/' && b.get(i + 1) == Some(&b'*') {
            let mut depth = 1usize;
            i += 2;
            col += 2;
            while i < b.len() && depth > 0 {
                if b[i] == b'/' && b.get(i + 1) == Some(&b'*') {
                    depth += 1;
                    i += 2;
                    col += 2;
                } else if b[i] == b'*' && b.get(i + 1) == Some(&b'/') {
                    depth -= 1;
                    i += 2;
                    col += 2;
                } else if b[i] == b'\n' {
                    i += 1;
                    line += 1;
                    col = 1;
                } else {
                    i += 1;
                    col += 1;
                }
            }
            if depth != 0 {
                return Err(GpuError::ShaderCompile(format!(
                    "WGSL line {line}:{col}: unterminated block comment"
                )));
            }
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
                "_" => WgslTokKind::Underscore,
                "true" => WgslTokKind::BoolLit(true),
                "false" => WgslTokKind::BoolLit(false),
                "enable" => WgslTokKind::KwEnable,
                "diagnostic" => WgslTokKind::KwDiagnostic,
                "requires" => WgslTokKind::KwRequires,
                "struct" => WgslTokKind::KwStruct,
                "alias" => WgslTokKind::KwAlias,
                "const" => WgslTokKind::KwConst,
                "override" => WgslTokKind::KwOverride,
                "var" => WgslTokKind::KwVar,
                "let" => WgslTokKind::KwLet,
                "fn" => WgslTokKind::KwFn,
                "if" => WgslTokKind::KwIf,
                "else" => WgslTokKind::KwElse,
                "switch" => WgslTokKind::KwSwitch,
                "case" => WgslTokKind::KwCase,
                "default" => WgslTokKind::KwDefault,
                "for" => WgslTokKind::KwFor,
                "while" => WgslTokKind::KwWhile,
                "loop" => WgslTokKind::KwLoop,
                "continuing" => WgslTokKind::KwContinuing,
                "break" => WgslTokKind::KwBreak,
                "continue" => WgslTokKind::KwContinue,
                "return" => WgslTokKind::KwReturn,
                "discard" => WgslTokKind::KwDiscard,
                _ => WgslTokKind::Ident(word.to_string()),
            };
            out.push(WgslToken { kind, span });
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
                    GpuError::ShaderCompile(format!("WGSL line {line}:{col}: invalid hex literal"))
                })?;
                let kind = match b.get(i) {
                    Some(b'u') => { i += 1; col += 1; WgslTokKind::U32Lit(val as u32) }
                    Some(b'i') => { i += 1; col += 1; WgslTokKind::I32Lit(val as i32) }
                    _ => WgslTokKind::AbstractInt(val as i64),
                };
                out.push(WgslToken { kind, span });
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
            let suffix = b.get(i).copied();
            let raw = &source[start..num_end];
            let kind = match suffix {
                Some(b'f') => {
                    i += 1; col += 1;
                    let v = raw.parse::<f32>().map_err(|_| GpuError::ShaderCompile(format!("WGSL line {line}:{col}: bad f32 '{raw}'")))?;
                    WgslTokKind::F32Lit(v)
                }
                Some(b'h') => {
                    i += 1; col += 1;
                    let v = raw.parse::<f32>().map_err(|_| GpuError::ShaderCompile(format!("WGSL line {line}:{col}: bad f16 '{raw}'")))?;
                    WgslTokKind::F16Lit(v)
                }
                Some(b'u') if !is_float => {
                    i += 1; col += 1;
                    let v = raw.parse::<u32>().map_err(|_| GpuError::ShaderCompile(format!("WGSL line {line}:{col}: bad u32 '{raw}'")))?;
                    WgslTokKind::U32Lit(v)
                }
                Some(b'i') if !is_float => {
                    i += 1; col += 1;
                    let v = raw.parse::<i32>().map_err(|_| GpuError::ShaderCompile(format!("WGSL line {line}:{col}: bad i32 '{raw}'")))?;
                    WgslTokKind::I32Lit(v)
                }
                _ if is_float => {
                    let v = raw.parse::<f64>().map_err(|_| GpuError::ShaderCompile(format!("WGSL line {line}:{col}: bad float '{raw}'")))?;
                    WgslTokKind::AbstractFloat(v)
                }
                _ => {
                    let v = raw.parse::<i64>().map_err(|_| GpuError::ShaderCompile(format!("WGSL line {line}:{col}: bad int '{raw}'")))?;
                    WgslTokKind::AbstractInt(v)
                }
            };
            out.push(WgslToken { kind, span });
            continue;
        }

        let n1 = b.get(i + 1).copied();
        let n2 = b.get(i + 2).copied();
        let (kind, adv) = match (c, n1, n2) {
            (b'<', Some(b'<'), Some(b'=')) => (WgslTokKind::ShlAssign, 3),
            (b'>', Some(b'>'), Some(b'=')) => (WgslTokKind::ShrAssign, 3),
            (b'-', Some(b'>'), _) => (WgslTokKind::Arrow, 2),
            (b'+', Some(b'+'), _) => (WgslTokKind::PlusPlus, 2),
            (b'-', Some(b'-'), _) => (WgslTokKind::MinusMinus, 2),
            (b'<', Some(b'<'), _) => (WgslTokKind::Shl, 2),
            (b'>', Some(b'>'), _) => (WgslTokKind::Shr, 2),
            (b'<', Some(b'='), _) => (WgslTokKind::Le, 2),
            (b'>', Some(b'='), _) => (WgslTokKind::Ge, 2),
            (b'=', Some(b'='), _) => (WgslTokKind::EqEq, 2),
            (b'!', Some(b'='), _) => (WgslTokKind::BangEq, 2),
            (b'&', Some(b'&'), _) => (WgslTokKind::AndAnd, 2),
            (b'|', Some(b'|'), _) => (WgslTokKind::OrOr, 2),
            (b'+', Some(b'='), _) => (WgslTokKind::PlusAssign, 2),
            (b'-', Some(b'='), _) => (WgslTokKind::MinusAssign, 2),
            (b'*', Some(b'='), _) => (WgslTokKind::StarAssign, 2),
            (b'/', Some(b'='), _) => (WgslTokKind::SlashAssign, 2),
            (b'%', Some(b'='), _) => (WgslTokKind::PercentAssign, 2),
            (b'&', Some(b'='), _) => (WgslTokKind::AmpAssign, 2),
            (b'|', Some(b'='), _) => (WgslTokKind::PipeAssign, 2),
            (b'^', Some(b'='), _) => (WgslTokKind::CaretAssign, 2),
            (b'@', _, _) => (WgslTokKind::At, 1),
            (b'(', _, _) => (WgslTokKind::LParen, 1),
            (b')', _, _) => (WgslTokKind::RParen, 1),
            (b'{', _, _) => (WgslTokKind::LBrace, 1),
            (b'}', _, _) => (WgslTokKind::RBrace, 1),
            (b'[', _, _) => (WgslTokKind::LBracket, 1),
            (b']', _, _) => (WgslTokKind::RBracket, 1),
            (b';', _, _) => (WgslTokKind::Semi, 1),
            (b',', _, _) => (WgslTokKind::Comma, 1),
            (b'.', _, _) => (WgslTokKind::Dot, 1),
            (b':', _, _) => (WgslTokKind::Colon, 1),
            (b'+', _, _) => (WgslTokKind::Plus, 1),
            (b'-', _, _) => (WgslTokKind::Minus, 1),
            (b'*', _, _) => (WgslTokKind::Star, 1),
            (b'/', _, _) => (WgslTokKind::Slash, 1),
            (b'%', _, _) => (WgslTokKind::Percent, 1),
            (b'!', _, _) => (WgslTokKind::Bang, 1),
            (b'~', _, _) => (WgslTokKind::Tilde, 1),
            (b'&', _, _) => (WgslTokKind::Amp, 1),
            (b'|', _, _) => (WgslTokKind::Pipe, 1),
            (b'^', _, _) => (WgslTokKind::Caret, 1),
            (b'<', _, _) => (WgslTokKind::Lt, 1),
            (b'>', _, _) => (WgslTokKind::Gt, 1),
            (b'=', _, _) => (WgslTokKind::Assign, 1),
            _ => {
                return Err(GpuError::ShaderCompile(format!(
                    "WGSL line {line}:{col}: unexpected character '{}'",
                    c as char
                )));
            }
        };
        out.push(WgslToken { kind, span });
        i += adv;
        col += adv as u32;
    }

    out.push(WgslToken { kind: WgslTokKind::Eof, span: Span { line, col } });
    Ok(out)
}
