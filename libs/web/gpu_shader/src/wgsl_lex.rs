#![forbid(unsafe_code)]

//! Lexer for WGSL 1.0 (handling nested block comments, attributes `@...`,
//! numeric suffixes `f`/`h`/`i`/`u`, and line/column spans).

use makepad_web_types::GpuError;

use crate::lex::{scan_number, punctuation, Number};

use crate::glsl_lex::Span;
use crate::wgsl_const_fns::ldexp_f64;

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
    KwFor, KwWhile, KwLoop, KwContinuing, KwBreak, KwContinue, KwReturn, KwDiscard, KwConstAssert,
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

/// The words WGSL keeps for later use, in byte order. No identifier may be one.
const RESERVED: &[&str] = &[
    "NULL", "Self", "abstract", "active", "alignas", "alignof", "as", "asm", "asm_fragment", "async",
    "attribute", "auto", "await", "become", "cast", "catch", "class", "co_await", "co_return", "co_yield",
    "coherent", "column_major", "common", "compile", "compile_fragment", "concept", "const_cast",
    "consteval", "constexpr", "constinit", "crate", "debugger", "decltype", "delete", "demote",
    "demote_to_helper", "do", "dynamic_cast", "enum", "explicit", "export", "extends", "extern", "external",
    "fallthrough", "filter", "final", "finally", "friend", "from", "fxgroup", "get", "goto", "groupshared",
    "highp", "impl", "implements", "import", "inline", "instanceof", "interface", "layout", "lowp", "macro",
    "macro_rules", "match", "mediump", "meta", "mod", "module", "move", "mut", "mutable", "namespace",
    "new", "nil", "noexcept", "noinline", "nointerpolation", "non_coherent", "noncoherent", "noperspective",
    "null", "nullptr", "of", "operator", "package", "packoffset", "partition", "pass", "patch",
    "pixelfragment", "precise", "precision", "premerge", "priv", "protected", "pub", "public", "readonly",
    "ref", "regardless", "register", "reinterpret_cast", "require", "resource", "restrict", "self", "set",
    "shared", "sizeof", "smooth", "snorm", "static", "static_assert", "static_cast", "std", "subroutine",
    "super", "target", "template", "this", "thread_local", "throw", "trait", "try", "type", "typedef",
    "typeid", "typename", "typeof", "union", "unless", "unorm", "unsafe", "unsized", "use", "using",
    "varying", "virtual", "volatile", "wgsl", "where", "with", "writeonly", "yield",
];

pub fn lex_wgsl(source: &str) -> Result<Vec<WgslToken>, GpuError> {
    let b = source.as_bytes();
    let mut out = Vec::with_capacity(source.len() / 4);
    let mut i = 0usize;
    let mut line = 1u32;
    let mut col = 1u32;

    if b.contains(&0) {
        return Err(GpuError::ShaderCompile("WGSL source holds a null character".into()));
    }
    while i < b.len() {
        let c = b[i];
        if c == b'\n' {
            i += 1;
            line += 1;
            col = 1;
            continue;
        }
        if let Some(n) = blank(b, i) {
            i += n;
            col += 1;
            continue;
        }
        // Line comment
        if c == b'/' && b.get(i + 1) == Some(&b'/') {
            i += 2;
            while i < b.len() && !ends_line(b, i) {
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
        // Identifiers are XID_Start XID_Continue*, approximated by the Unicode alphabetic and
        // alphanumeric properties outside ASCII.
        let wide = |at: usize| source[at..].chars().next().filter(|ch| !ch.is_ascii());
        if c.is_ascii_alphabetic() || c == b'_' || wide(i).is_some_and(char::is_alphabetic) {
            let start = i;
            loop {
                let step = match wide(i) {
                    Some(ch) if ch.is_alphanumeric() => ch.len_utf8(),
                    Some(_) => break,
                    None if i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') => 1,
                    None => break,
                };
                i += step;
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
                "const_assert" => WgslTokKind::KwConstAssert,
                _ if word.starts_with("__") => {
                    return Err(GpuError::ShaderCompile(format!("WGSL line {}:{}: '{word}' starts with two underscores", span.line, span.col)));
                }
                _ if RESERVED.binary_search(&word).is_ok() => {
                    return Err(GpuError::ShaderCompile(format!("WGSL line {}:{}: '{word}' is a reserved word", span.line, span.col)));
                }
                _ => WgslTokKind::Ident(word.to_string()),
            };
            out.push(WgslToken { kind, span });
            continue;
        }

        if let Some((number, end)) = scan_number(b, i) {
            let start = i;
            i = end;
            col += (end - start) as u32;
            if number == Number::Hex {
                let bad = || GpuError::ShaderCompile(format!("WGSL line {}:{}: invalid hex literal", span.line, span.col));
                let kind = if matches!(b.get(i), Some(b'.' | b'p' | b'P')) {
                    let (kind, end) = hex_float(b, start + 2).ok_or_else(bad)?;
                    col += (end - i) as u32;
                    i = end;
                    kind
                } else {
                    let val = u64::from_str_radix(&source[start + 2..i], 16).map_err(|_| bad())?;
                    let kind = match b.get(i) {
                        Some(b'u') => u32::try_from(val).ok().map(WgslTokKind::U32Lit),
                        Some(b'i') => i32::try_from(val).ok().map(WgslTokKind::I32Lit),
                        _ => i64::try_from(val).ok().map(WgslTokKind::AbstractInt),
                    };
                    if matches!(b.get(i), Some(b'u' | b'i')) { i += 1; col += 1; }
                    kind.ok_or_else(bad)?
                };
                out.push(WgslToken { kind, span });
                continue;
            }
            let is_float = number == Number::Float;
            let raw = &source[start..end];
            let suffix = b.get(i).copied();
            if !is_float && raw.len() > 1 && raw.starts_with('0') {
                return Err(GpuError::ShaderCompile(format!("WGSL line {line}:{col}: number '{raw}' starts with a zero")));
            }
            if matches!(suffix, Some(b'f' | b'h')) || (!is_float && matches!(suffix, Some(b'u' | b'i'))) {
                i += 1;
                col += 1;
            }
            let bad = |ty: &str| GpuError::ShaderCompile(format!("WGSL line {line}:{col}: bad {ty} '{raw}'"));
            let kind = match suffix {
                Some(b'f' | b'h') => {
                    let half = suffix == Some(b'h');
                    let value = raw.parse::<f32>().ok().filter(|v| v.is_finite())
                        .ok_or_else(|| bad(if half { "f16" } else { "f32" }))?;
                    if half { WgslTokKind::F16Lit(value) } else { WgslTokKind::F32Lit(value) }
                }
                Some(b'u') if !is_float => WgslTokKind::U32Lit(raw.parse().map_err(|_| bad("u32"))?),
                Some(b'i') if !is_float => WgslTokKind::I32Lit(raw.parse().map_err(|_| bad("i32"))?),
                _ if is_float => {
                    let value = raw.parse::<f64>().ok().filter(|v| v.is_finite()).ok_or_else(|| bad("float"))?;
                    WgslTokKind::AbstractFloat(value)
                }
                _ => WgslTokKind::AbstractInt(raw.parse().map_err(|_| bad("int"))?),
            };
            out.push(WgslToken { kind, span });
            continue;
        }

        let (kind, adv) = match &b[i..] {
            [b'@', ..] => (WgslTokKind::At, 1),
            [b'-', b'>', ..] => (WgslTokKind::Arrow, 2),
            bytes => punctuation!(bytes, WgslTokKind).ok_or_else(|| {
                GpuError::ShaderCompile(format!("WGSL line {line}:{col}: unexpected character '{}'", c as char))
            })?,
        };
        out.push(WgslToken { kind, span });
        i += adv;
        col += adv as u32;
    }

    out.push(WgslToken { kind: WgslTokKind::Eof, span: Span { line, col } });
    Ok(out)
}

/// The bytes of the blank character at `i`, if there is one.
fn blank(b: &[u8], i: usize) -> Option<usize> {
    match b[i..] {
        [b' ' | b'\t' | b'\r' | 0x0b | 0x0c, ..] => Some(1),
        // Next line, the left-to-right and right-to-left marks, line and paragraph separator.
        [0xc2, 0x85, ..] => Some(2),
        [0xe2, 0x80, 0x8e | 0x8f | 0xa8 | 0xa9, ..] => Some(3),
        _ => None,
    }
}

/// Whether a line comment ends at `i`.
fn ends_line(b: &[u8], i: usize) -> bool {
    matches!(b[i..], [b'\n' | b'\r' | 0x0b | 0x0c, ..] | [0xc2, 0x85, ..] | [0xe2, 0x80, 0xa8 | 0xa9, ..])
}

/// The float whose hexadecimal digits start at `at`, and where it ends. None when it is no
/// literal or its type cannot hold it exactly.
fn hex_float(b: &[u8], at: usize) -> Option<(WgslTokKind, usize)> {
    let mut i = at;
    let (mut digits, mut mantissa, mut exponent, mut fraction) = (0, 0u64, 0i64, false);
    loop {
        match b.get(i) {
            Some(b'.') if !fraction => fraction = true,
            Some(&c) if c.is_ascii_hexdigit() => {
                digits += 1;
                let digit = u64::from((c as char).to_digit(16)?);
                // Zeros past the last digit that fits only move the point.
                if mantissa >> 60 == 0 {
                    mantissa = mantissa << 4 | digit;
                    if fraction { exponent -= 4; }
                } else if digit != 0 {
                    return None;
                } else if !fraction {
                    exponent += 4;
                }
            }
            _ => break,
        }
        i += 1;
    }
    if digits == 0 { return None; }
    let mut suffix = None;
    if matches!(b.get(i), Some(b'p' | b'P')) {
        i += 1;
        let negative = b.get(i) == Some(&b'-');
        if matches!(b.get(i), Some(b'+' | b'-')) { i += 1; }
        let start = i;
        let mut power = 0i64;
        while let Some(d) = b.get(i).filter(|c| c.is_ascii_digit()) {
            power = power.saturating_mul(10).saturating_add(i64::from(d - b'0'));
            i += 1;
        }
        if i == start { return None; }
        exponent = exponent.saturating_add(if negative { -power } else { power });
        suffix = b.get(i).copied().filter(|c| matches!(c, b'f' | b'h'));
        i += usize::from(suffix.is_some());
    }
    // The significant bits, as a whole number times a power of two.
    let zeros = if mantissa == 0 { 0 } else { mantissa.trailing_zeros() };
    let (bits, low) = (mantissa >> zeros, exponent.saturating_add(i64::from(zeros)));
    // Of each type: its significant bits, and its lowest and highest power of two.
    let (width, lowest, highest) = match suffix {
        Some(b'f') => (24, -149, 127),
        Some(_) => (11, -24, 15),
        None => (53, -1074, 1023),
    };
    let used = i64::from(64 - bits.leading_zeros());
    if bits != 0 && (used > width || low < lowest || low.saturating_add(used - 1) > highest) { return None; }
    let value = if bits == 0 { 0.0 } else { ldexp_f64(bits as f64, low) };
    Some((match suffix {
        Some(b'f') => WgslTokKind::F32Lit(value as f32),
        Some(_) => WgslTokKind::F16Lit(value as f32),
        None => WgslTokKind::AbstractFloat(value),
    }, i))
}
