//! Lexer: source bytes -> flat token list. Tokens carry byte spans only;
//! identifiers and literals are read back from the source when needed, so
//! lexing and parsing of different files share no state.
//! Rust's default entry drops comments; `lex_with` can retain comment trivia.

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum T {
    Eof,
    Ident,
    /// the untokenised body of a registered raw-body macro `name! { ... }` (between the braces)
    RawBody,
    RawIdent,
    Lifetime,
    Int,
    Float,
    Str,
    ByteStr,
    CStr,
    RawStr,
    Char,
    Byte,
    // keywords
    KwAs,
    KwAsync,
    KwAwait,
    KwBreak,
    KwConst,
    KwContinue,
    KwCrate,
    KwDyn,
    KwElse,
    KwEnum,
    KwExtern,
    KwFalse,
    KwFn,
    KwFor,
    KwIf,
    KwImpl,
    KwIn,
    KwLet,
    KwLoop,
    KwMatch,
    KwMod,
    KwMove,
    KwMut,
    KwPub,
    KwRef,
    KwReturn,
    KwSelfValue,
    KwSelfType,
    KwStatic,
    KwStruct,
    KwSuper,
    KwTrait,
    KwTrue,
    KwType,
    KwUnsafe,
    KwUse,
    KwWhere,
    KwWhile,
    KwYield,
    KwBox,
    KwTry,
    // delimiters
    OpenParen,
    CloseParen,
    OpenBracket,
    CloseBracket,
    OpenBrace,
    CloseBrace,
    // punctuation
    Semi,
    Comma,
    Dot,
    DotDot,
    DotDotDot,
    DotDotEq,
    Colon,
    PathSep,
    RArrow,
    FatArrow,
    Pound,
    Dollar,
    Question,
    At,
    Tilde,
    Eq,
    EqEq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Shl,
    Shr,
    ShlEq,
    ShrEq,
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    Caret,
    Not,
    And,
    Or,
    AndAnd,
    OrOr,
    PlusEq,
    MinusEq,
    StarEq,
    SlashEq,
    PercentEq,
    CaretEq,
    AndEq,
    OrEq,
    LArrow,
    /// an already-parsed expression spliced into a built-in macro expansion (fmtmac.rs);
    /// lo/hi are the expression's span, the id is in `Parser::interp`
    Interp,
    Comment,
    DocComment,
    /// a skeleton lex's untokenised fn body (`lex_skeleton_into`): the bytes between the braces,
    /// which `{` before and `}` after enclose; `LexToks::lazy_meta` holds its body flags
    LazyBody,
}

const _: () = {
    assert!(T::Interp as u8 == 106 && T::Comment as u8 == 107 && T::DocComment as u8 == 108 && T::LazyBody as u8 == 109);
    // packed.rs and compact_toks.rs tag escaped tokens with the high bit
    assert!((T::LazyBody as u8) < 0x80);
};

/// 9 bytes, packed (12 with padding): files keep their tokens (attributes, macro bodies,
/// lazily parsed fn bodies), ~6 per source line. Fields are read by value only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C, packed)]
pub struct Tok {
    pub kind: T,
    pub lo: u32,
    pub hi: u32,
}


/// Eight-byte, four-byte-aligned source span.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct Span32 {
    pub lo: u32,
    pub hi: u32,
}

/// A `T::LazyBody` token of a skeleton lex: its index and its body's `skip_body::SB_*` flags.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LazyBodyTok {
    pub tok_idx: u32,
    pub flags: u16,
}

/// Parallel token columns. A kind-only scan reads one byte per token.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LexToks {
    pub kinds: Vec<T>,
    pub spans: Vec<Span32>,
    /// One entry per `T::LazyBody` token (a skeleton lex's), by ascending `tok_idx`.
    pub lazy_meta: Vec<LazyBodyTok>,
}

impl LexToks {
    #[inline]
    pub fn with_capacity(cap: usize) -> Self {
        Self { kinds: Vec::with_capacity(cap), spans: Vec::with_capacity(cap), lazy_meta: Vec::new() }
    }
    #[inline]
    pub fn len(&self) -> usize { self.kinds.len() }
    #[inline]
    pub fn is_empty(&self) -> bool { self.kinds.is_empty() }
    #[inline]
    pub fn push(&mut self, kind: T, lo: u32, hi: u32) {
        self.kinds.push(kind);
        self.spans.push(Span32 { lo, hi });
    }
    #[inline]
    pub fn push_tok(&mut self, t: Tok) { self.push(t.kind, t.lo, t.hi); }
    #[inline(always)]
    pub fn kind_at(&self, i: usize) -> T { self.kinds[i] }
    #[inline(always)]
    pub fn span_at(&self, i: usize) -> Span32 { self.spans[i] }
    #[inline(always)]
    pub fn at(&self, i: usize) -> Tok { self.columns().at(i) }
    #[inline]
    pub fn get(&self, i: usize) -> Option<Tok> { (i < self.len()).then(|| self.at(i)) }

    pub fn shrink_to_fit(&mut self) {
        self.kinds.shrink_to_fit();
        self.spans.shrink_to_fit();
        self.lazy_meta.shrink_to_fit();
    }
    pub fn clear(&mut self) {
        self.kinds.clear();
        self.spans.clear();
        self.lazy_meta.clear();
    }
    pub fn truncate(&mut self, len: usize) {
        self.kinds.truncate(len);
        self.spans.truncate(len);
        let keep = self.lazy_meta.partition_point(|m| (m.tok_idx as usize) < len);
        self.lazy_meta.truncate(keep);
    }
    pub fn extend_range(&mut self, other: &Self, lo: usize, hi: usize) {
        let at = self.len() as u32;
        let kinds = &other.kinds[lo..hi];
        let spans = &other.spans[lo..hi];
        self.kinds.extend_from_slice(kinds);
        self.spans.extend_from_slice(spans);
        let a = other.lazy_meta.partition_point(|m| (m.tok_idx as usize) < lo);
        let b = other.lazy_meta.partition_point(|m| (m.tok_idx as usize) < hi);
        self.lazy_meta.extend(other.lazy_meta[a..b].iter().map(|m| LazyBodyTok { tok_idx: m.tok_idx - lo as u32 + at, flags: m.flags }));
    }
    /// The body flags of `T::LazyBody` token `i` (None: no such token, or no flags recorded).
    pub fn lazy_flags(&self, i: usize) -> Option<u16> {
        let k = self.lazy_meta.binary_search_by_key(&(i as u32), |m| m.tok_idx).ok()?;
        Some(self.lazy_meta[k].flags)
    }
    pub fn to_aos(&self) -> Vec<Tok> { (0..self.len()).map(|i| self.at(i)).collect() }
    pub fn from_aos(toks: &[Tok]) -> Self {
        let mut out = Self::with_capacity(toks.len());
        for &t in toks { out.push_tok(t); }
        out
    }
    /// `from_aos` of a skeleton lex's rows with the `lazy_meta` its lex gave (`lex_skeleton_into`)
    pub fn from_aos_with_meta(toks: &[Tok], lazy_meta: Vec<LazyBodyTok>) -> Self {
        let mut out = Self::from_aos(toks);
        out.lazy_meta = lazy_meta;
        out
    }

    pub(crate) fn columns(&self) -> (&[T], &[Span32]) { (&self.kinds, &self.spans) }
}

/// Indexed access shared by validation and token-tree construction.
pub(crate) trait TokenRead {
    fn len(&self) -> usize;
    fn kind_at(&self, i: usize) -> T;
    fn span_at(&self, i: usize) -> Span32;
    #[inline]
    fn at(&self, i: usize) -> Tok {
        let Span32 { lo, hi } = self.span_at(i);
        Tok { kind: self.kind_at(i), lo, hi }
    }
}
impl TokenRead for [Tok] {
    fn len(&self) -> usize { <[Tok]>::len(self) }
    fn kind_at(&self, i: usize) -> T { self[i].kind }
    fn span_at(&self, i: usize) -> Span32 { Span32 { lo: self[i].lo, hi: self[i].hi } }
    fn at(&self, i: usize) -> Tok { self[i] }
}
impl TokenRead for (&[T], &[Span32]) {
    fn len(&self) -> usize {
        assert_eq!(self.0.len(), self.1.len());
        self.0.len()
    }
    fn kind_at(&self, i: usize) -> T { self.0[i] }
    fn span_at(&self, i: usize) -> Span32 { self.1[i] }
}

/// Receives each token (including EOF) as soon as the scanner recognizes it.
pub trait TokenSink {
    fn push(&mut self, kind: T, lo: u32, hi: u32);
}

impl TokenSink for Vec<Tok> {
    #[inline(always)]
    fn push(&mut self, kind: T, lo: u32, hi: u32) { self.push(Tok { kind, lo, hi }); }
}

impl TokenSink for LexToks {
    #[inline(always)]
    fn push(&mut self, kind: T, lo: u32, hi: u32) { LexToks::push(self, kind, lo, hi); }
}

#[derive(Debug, PartialEq, Eq)]
pub struct LexError {
    pub pos: u32,
    pub msg: std::borrow::Cow<'static, str>,
}

#[derive(Clone, Copy, Debug)]
pub struct LexOptions {
    pub edition: u16,
    pub trivia: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TokenLexError {
    pub code: u16,
    pub lo: u32,
    pub hi: u32,
    pub msg: String,
}

/// Append tokens, including a final `Eof`. Without trivia this is exactly `lex`.
pub fn lex_with(src: &[u8], opts: &LexOptions, out: &mut Vec<Tok>) -> Result<(), TokenLexError> {
    let result = if opts.trivia {
        scan::<true, _>(src, opts.edition, out, true, true)
    } else {
        lex(src, opts.edition, out)
    };
    result.map_err(|e| TokenLexError {
        code: 2,
        lo: e.pos,
        hi: if matches!(&*e.msg, "unexpected character" | "bad char literal" | "bad quote") {
            (e.pos as usize + src.get(e.pos as usize).map_or(0, |&c| utf8_len(c)))
                .min(src.len()) as u32
        } else {
            src.len() as u32
        },
        msg: e.msg.into_owned(),
    })
}


impl T {
    /// Identifiers, raw identifiers and edition-classified keywords.
    #[inline]
    pub fn is_ident_like(self) -> bool {
        matches!(self, Self::Ident | Self::RawIdent)
            || (self as u8 >= Self::KwAs as u8 && self as u8 <= Self::KwTry as u8)
    }

    #[inline]
    pub fn is_number(self) -> bool {
        matches!(self, Self::Int | Self::Float)
    }

    /// Quoted literals; numbers have their own classification.
    #[inline]
    pub fn is_literal(self) -> bool {
        matches!(self, Self::Str | Self::ByteStr | Self::CStr | Self::RawStr | Self::Char | Self::Byte)
    }

    #[inline]
    pub fn is_trivia(self) -> bool {
        matches!(self, Self::Comment | Self::DocComment)
    }
}

impl Tok {
    /// (inline: called per token in every scan of another crate; the release profile has no LTO)
    #[inline]
    pub fn text<'a>(&self, source: &'a str) -> &'a str {
        &source[self.lo as usize..self.hi as usize]
    }
}

/// Indexed 1-based locations. Columns count Unicode characters, unlike the
/// legacy byte-column `line_col`. Queries take logarithmic time without rescans.
#[derive(Clone, Debug)]
pub struct LineIndex {
    len: u32,
    lines: Vec<u32>,
    continuations: Vec<u32>,
}

impl LineIndex {
    pub fn new(src: &[u8]) -> Self {
        let mut lines = vec![0];
        let mut continuations = Vec::new();
        for (i, &c) in src.iter().enumerate() {
            if c == b'\n' {
                lines.push(i as u32 + 1);
            } else if c & 0xc0 == 0x80 {
                continuations.push(i as u32);
            }
        }
        Self { len: src.len() as u32, lines, continuations }
    }

    #[inline]
    pub fn line_col(&self, pos: u32) -> (usize, usize) {
        let pos = pos.min(self.len);
        let line = self.lines.partition_point(|&start| start <= pos);
        let start = self.lines[line - 1];
        let extra = self.continuations.partition_point(|&p| p < pos)
            - self.continuations.partition_point(|&p| p < start);
        (line, (pos - start) as usize - extra + 1)
    }
}

// Preserve Relax's byte classes, including its permissive non-ASCII handling.
// A shared 256-byte table keeps the identifier loop compact in every scanner
// specialization instead of depending on the optimizer's register allocation.
const IDENT_BYTES: [u8; 256] = {
    let mut classes = [0; 256];
    let mut i = 0;
    while i < 256 {
        let c = i as u8;
        classes[i] = if c.is_ascii_alphabetic() || c == b'_' || c >= 0x80 {
            3
        } else if c.is_ascii_digit() {
            2
        } else {
            0
        };
        i += 1;
    }
    classes
};


const LO: u64 = 0x0101_0101_0101_0101;
const HI: u64 = 0x8080_8080_8080_8080;

/// The bytes of `w` equal to the byte repeated in `rep` have their high bit set in the result
/// (exact for the lowest matching byte; higher ones may be flagged falsely after it).
#[inline(always)]
fn swar_eq(w: u64, rep: u64) -> u64 {
    let x = w ^ rep;
    x.wrapping_sub(LO) & !x & HI
}

#[inline(always)]
fn load8(src: &[u8], i: usize) -> u64 {
    u64::from_le_bytes(src[i..i + 8].try_into().unwrap())
}

const OPEN: u8 = T::OpenParen as u8;
const _: () = {
    assert!(T::Eof as u8 == 0);
    assert!(T::CloseParen as u8 == OPEN + 1);
    assert!(T::OpenBracket as u8 == OPEN + 2);
    assert!(T::CloseBracket as u8 == OPEN + 3);
    assert!(T::OpenBrace as u8 == OPEN + 4);
    assert!(T::CloseBrace as u8 == OPEN + 5);
};

/// Index of the first delimiter or EOF at or after `start`, or the length when absent.
pub fn next_delim_or_eof(kinds: &[T], start: usize) -> usize {
    let Some(tail) = kinds.get(start..) else { return kinds.len() };
    #[cfg(target_arch = "aarch64")]
    let offset = delim_neon(tail);
    #[cfg(all(target_arch = "x86_64", not(feature = "no-avx2")))]
    let offset = unsafe {
        if std::is_x86_feature_detected!("avx2") { delim_x86::avx2(tail) } else { delim_x86::sse2(tail) }
    };
    #[cfg(all(target_arch = "x86_64", feature = "no-avx2"))]
    let offset = unsafe { delim_x86::sse2(tail) };
    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
    let offset = delim_swar(tail);
    start + offset
}

#[inline]
fn delim_swar(kinds: &[T]) -> usize {
    let chunks = kinds.chunks_exact(8);
    let tail = chunks.remainder();
    for (i, chunk) in chunks.enumerate() {
        // Each token is one byte. Lane zero must be the least significant byte.
        let w = u64::from_le(unsafe { chunk.as_ptr().cast::<u64>().read_unaligned() });
        // The guard bits keep the subtractions in their lanes. Only 7-bit kinds can match.
        let ge_open = (w | HI) - LO * OPEN as u64;
        let past_close = (w | HI) - LO * (OPEN + 6) as u64;
        let mask = (ge_open & !past_close & !w & HI) | swar_eq(w, 0);
        if mask != 0 { return i * 8 + (mask.trailing_zeros() / 8) as usize; }
    }
    let rest = tail.iter().position(|&k| k == T::Eof || (k as u8).wrapping_sub(OPEN) < 6);
    kinds.len() - tail.len() + rest.unwrap_or(tail.len())
}

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[inline(always)]
fn delim_vectors<const WIDTH: usize>(kinds: &[T], first_match: impl Fn(*const u8) -> usize) -> usize {
    let chunks = kinds.chunks_exact(WIDTH);
    let tail = chunks.remainder();
    for (i, chunk) in chunks.enumerate() {
        let lane = first_match(chunk.as_ptr().cast());
        if lane < WIDTH { return i * WIDTH + lane; }
    }
    kinds.len() - tail.len() + delim_swar(tail)
}

#[cfg(target_arch = "aarch64")]
fn delim_neon(kinds: &[T]) -> usize {
    use core::arch::aarch64::*;
    delim_vectors::<16>(kinds, |p| unsafe {
        let v = vld1q_u8(p);
        let delim = vcleq_u8(vsubq_u8(v, vdupq_n_u8(OPEN)), vdupq_n_u8(5));
        let hits = vorrq_u8(delim, vceqzq_u8(v));
        // Pack each half to a byte of lane bits by pairwise addition.
        let weights = [1, 2, 4, 8, 16, 32, 64, 128, 1, 2, 4, 8, 16, 32, 64, 128];
        let weighted = vandq_u8(hits, vld1q_u8(weights.as_ptr()));
        let sums = vpaddlq_u32(vpaddlq_u16(vpaddlq_u8(weighted)));
        let mask = vgetq_lane_u64::<0>(sums) as u32 | ((vgetq_lane_u64::<1>(sums) as u32) << 8);
        mask.trailing_zeros() as usize
    })
}

#[cfg(target_arch = "x86_64")]
mod delim_x86 {
    use super::{delim_vectors, T, OPEN};
    use core::arch::x86_64::*;

    // Shifting the unsigned distance by 128 turns the range 0..6 into -128..-122.
    const BIAS: i8 = OPEN.wrapping_sub(128) as i8;

    #[target_feature(enable = "sse2")]
    pub(super) unsafe fn sse2(kinds: &[T]) -> usize {
        delim_vectors::<16>(kinds, |p| {
            let v = _mm_loadu_si128(p.cast());
            let delim = _mm_cmpgt_epi8(_mm_set1_epi8(-122), _mm_sub_epi8(v, _mm_set1_epi8(BIAS)));
            let hits = _mm_or_si128(delim, _mm_cmpeq_epi8(v, _mm_setzero_si128()));
            _mm_movemask_epi8(hits).trailing_zeros() as usize
        })
    }

    #[cfg(not(feature = "no-avx2"))]
    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn avx2(kinds: &[T]) -> usize {
        delim_vectors::<32>(kinds, |p| {
            let v = _mm256_loadu_si256(p.cast());
            let delim = _mm256_cmpgt_epi8(_mm256_set1_epi8(-122), _mm256_sub_epi8(v, _mm256_set1_epi8(BIAS)));
            let hits = _mm256_or_si256(delim, _mm256_cmpeq_epi8(v, _mm256_setzero_si256()));
            _mm256_movemask_epi8(hits).trailing_zeros() as usize
        })
    }
}

/// Index of the first `a` at or after `i` (src.len() when there is none).
#[inline]
fn find_byte(src: &[u8], mut i: usize, a: u8) -> usize {
    let rep = LO * a as u64;
    while i + 8 <= src.len() {
        let m = swar_eq(load8(src, i), rep);
        if m != 0 {
            return i + (m.trailing_zeros() / 8) as usize;
        }
        i += 8;
    }
    while i < src.len() && src[i] != a {
        i += 1;
    }
    i
}

/// Index of the first `a` or `b` at or after `i` (src.len() when there is none).
#[inline]
fn find_byte2(src: &[u8], mut i: usize, a: u8, b: u8) -> usize {
    let (ra, rb) = (LO * a as u64, LO * b as u64);
    while i + 8 <= src.len() {
        let w = load8(src, i);
        let m = swar_eq(w, ra) | swar_eq(w, rb);
        if m != 0 {
            return i + (m.trailing_zeros() / 8) as usize;
        }
        i += 8;
    }
    while i < src.len() && src[i] != a && src[i] != b {
        i += 1;
    }
    i
}

/// End of the run of ASCII spaces starting at `i`.
#[inline]
fn skip_spaces(src: &[u8], mut i: usize) -> usize {
    while i + 8 <= src.len() && load8(src, i) == LO * 0x20 {
        i += 8;
    }
    while i < src.len() && src[i] == b' ' {
        i += 1;
    }
    i
}

#[inline]
fn is_ident_start(c: u8) -> bool {
    IDENT_BYTES[c as usize] & 1 != 0
}

static RAW_BODY: std::sync::OnceLock<&'static [&'static str]> = std::sync::OnceLock::new();

/// Extension point: fn-like macros whose `name! { .. }` bodies are not Rust (an embedder's
/// own language); the lexer keeps such a body as one RawBody token, which the macro's
/// registered expansion reads as text. Call once, before anything is lexed.
pub fn register_raw_body(names: &'static [&'static str]) {
    if RAW_BODY.set(names).is_err() {
        panic!("lexer::register_raw_body called twice");
    }
}

#[inline]
fn is_raw_body(ident: &[u8]) -> bool {
    match RAW_BODY.get() {
        Some(names) => names.iter().any(|n| n.as_bytes() == ident),
        None => false,
    }
}

#[inline]
fn is_ident_cont(c: u8) -> bool {
    IDENT_BYTES[c as usize] & 2 != 0
}

/// Byte length of the non-ASCII Pattern_White_Space character at `src[i]` (U+0085, U+200E,
/// U+200F, U+2028, U+2029: rustc_lexer `is_whitespace`), else 0.
#[inline]
fn pattern_whitespace_len(src: &[u8], i: usize) -> usize {
    match src[i] {
        0xC2 if src.get(i + 1) == Some(&0x85) => 2,
        0xE2 if src.get(i + 1) == Some(&0x80) && matches!(src.get(i + 2), Some(0x8E | 0x8F | 0xA8 | 0xA9)) => 3,
        _ => 0,
    }
}

/// End of the identifier-continue run starting at `j`: non-ASCII bytes continue it except
/// Pattern_White_Space characters.
#[inline]
fn ident_run_end(src: &[u8], mut j: usize) -> usize {
    while j < src.len() && is_ident_cont(src[j]) && (src[j] < 0x80 || pattern_whitespace_len(src, j) == 0) {
        j += 1;
    }
    j
}

pub fn keyword(s: &[u8], edition: u16) -> Option<T> {
    let k = match s {
        b"as" => T::KwAs,
        b"break" => T::KwBreak,
        b"const" => T::KwConst,
        b"continue" => T::KwContinue,
        b"crate" => T::KwCrate,
        b"else" => T::KwElse,
        b"enum" => T::KwEnum,
        b"extern" => T::KwExtern,
        b"false" => T::KwFalse,
        b"fn" => T::KwFn,
        b"for" => T::KwFor,
        b"if" => T::KwIf,
        b"impl" => T::KwImpl,
        b"in" => T::KwIn,
        b"let" => T::KwLet,
        b"loop" => T::KwLoop,
        b"match" => T::KwMatch,
        b"mod" => T::KwMod,
        b"move" => T::KwMove,
        b"mut" => T::KwMut,
        b"pub" => T::KwPub,
        b"ref" => T::KwRef,
        b"return" => T::KwReturn,
        b"self" => T::KwSelfValue,
        b"Self" => T::KwSelfType,
        b"static" => T::KwStatic,
        b"struct" => T::KwStruct,
        b"super" => T::KwSuper,
        b"trait" => T::KwTrait,
        b"true" => T::KwTrue,
        b"type" => T::KwType,
        b"unsafe" => T::KwUnsafe,
        b"use" => T::KwUse,
        b"where" => T::KwWhere,
        b"while" => T::KwWhile,
        b"yield" => T::KwYield,
        b"box" => T::KwBox,
        b"async" if edition >= 2018 => T::KwAsync,
        b"await" if edition >= 2018 => T::KwAwait,
        b"dyn" if edition >= 2018 => T::KwDyn,
        b"try" if edition >= 2018 => T::KwTry,
        _ => return None,
    };
    Some(k)
}

/// The validation of the literals and identifiers of a written source file's tokens (rustc_parse's
/// lexer cooking). Macro text lexed on the side is not held to it. The answer: the errors of the
/// literals the parser consumes that rustc reports where it lowers them (a suffix, an integer's
/// size), by position; the parser reports those outside cfg-stripped code.
pub fn validate_file(src: &[u8], toks: &[Tok], edition: u16) -> Result<Vec<LexError>, LexError> {
    file_errors(crate::validate::validate(src, toks, edition))
}

pub fn validate_file_soa(src: &[u8], toks: &LexToks, edition: u16) -> Result<Vec<LexError>, LexError> {
    file_errors(crate::validate::validate_soa(src, &toks.kinds, &toks.spans, edition))
}

fn file_errors(result: crate::validate::Validation) -> Result<Vec<LexError>, LexError> {
    match result {
        Ok(lowers) => Ok(lowers.into_iter().map(|(pos, msg)| LexError { pos, msg }).collect()),
        Err((pos, msg)) => Err(LexError { pos, msg }),
    }
}

/// `validate::validate_body_soa`: a skeleton lex's body, lexed alone, validated as in place.
pub fn validate_body_soa(src: &[u8], toks: &LexToks, edition: u16, base_offset: u32) -> (Option<LexError>, Vec<(u32, String)>) {
    crate::validate::validate_body_soa(src, toks, edition, base_offset)
}

/// `validate::validate_lazy_slice`: the lexical errors of a body that is never parsed.
pub fn validate_lazy_slice(src: &[u8], body_lo: u32, body_hi: u32, edition: u16) -> Option<LexError> {
    crate::validate::validate_lazy_slice(src, body_lo, body_hi, edition)
}

/// A number literal cooked by the parser outside the file validation (an expansion's).
pub fn validate_number(text: &[u8], float: bool) -> Result<(), String> {
    crate::validate::cooked_number(text, float)
}

/// A quoted literal cooked by the parser outside the file validation (an expansion's): its suffix.
pub fn validate_quoted(text: &[u8]) -> Result<(), String> {
    crate::validate::cooked_quoted(text)
}

pub fn lex(src: &[u8], edition: u16, out: &mut Vec<Tok>) -> Result<(), LexError> {
    scan::<false, _>(src, edition, out, true, true)
}

/// `lex` for a file `include!`d as an expression or statement: rustc strips a shebang only from the files it
/// parses as modules (`StripTokens::Nothing`), so a leading `#!` stays tokens there. A BOM is
/// still stripped: rustc's source map drops it from every file it loads (`normalize_src`).
pub fn lex_keep_shebang(src: &[u8], edition: u16, out: &mut Vec<Tok>) -> Result<(), LexError> {
    scan::<false, _>(src, edition, out, false, true)
}

pub fn lex_into<S: TokenSink>(src: &[u8], edition: u16, out: &mut S) -> Result<(), LexError> {
    scan::<false, S>(src, edition, out, true, true)
}

/// Visit a source fragment's tokens in spelling order, including documentation
/// and opaque macro bodies. Ordinary comments and whitespace have no positions
/// in this stream. No file prologue is stripped from the middle of a file.
pub fn semantic_tokens(src: &[u8], edition: u16, visit: impl FnMut(Tok)) -> Result<(), LexError> {
    struct Sink<'a, F>(F, &'a [u8]);
    impl<F: FnMut(Tok)> TokenSink for Sink<'_, F> {
        #[inline]
        fn push(&mut self, kind: T, lo: u32, hi: u32) {
            // The trivia lexer also tags /**/ as documentation, but it has
            // no doc attribute in the parser's gap model.
            if matches!(kind, T::Comment | T::Eof) { return; }
            if kind == T::DocComment && &self.1[lo as usize..hi as usize] == b"/**/" { return; }
            (self.0)(Tok { kind, lo, hi });
        }
    }
    scan::<true, _>(src, edition, &mut Sink(visit, src), false, false)
}

/// Coordinates for locations within an unchanged token stream. Each run starts
/// after a gap, with the physical byte and the byte counting only token text.
/// A split operator or a position inside a literal retains its exact offset.
pub struct TokenOffsets {
    runs: Vec<(u32, u32)>,
}

impl TokenOffsets {
    pub fn new(src: &[u8], edition: u16) -> Option<Self> {
        let len = u32::try_from(src.len()).ok()?;
        let mut runs = Vec::new();
        let (mut end, mut offset) = (0, 0);
        semantic_tokens(src, edition, |t| {
            if t.lo == t.hi { return; }
            if runs.is_empty() || t.lo != end { runs.push((t.lo, offset)); }
            offset += t.hi - t.lo;
            end = t.hi;
        }).ok()?;
        runs.push((len, offset));
        Some(Self { runs })
    }

    /// Whitespace and comments have no stable address.
    pub fn encode(&self, byte: u32) -> Option<u32> {
        let i = self.runs.partition_point(|r| r.0 <= byte);
        let &(start, base) = self.runs.get(i.checked_sub(1)?)?;
        let offset = base + (byte - start);
        match self.runs.get(i) {
            Some(&(_, next)) if offset < next => Some(offset),
            None if byte == start => Some(base),
            _ => None,
        }
    }

    pub fn decode(&self, offset: u32) -> Option<u32> {
        if offset > self.runs.last()?.1 { return None; }
        let i = self.runs.partition_point(|r| r.1 <= offset);
        let &(start, base) = self.runs.get(i.checked_sub(1)?)?;
        Some(start + (offset - base))
    }
}

pub fn lex_soa(src: &[u8], edition: u16, out: &mut LexToks) -> Result<(), LexError> {
    lex_into(src, edition, out)
}

/// A slice of a file lexed alone (a skeleton lex's `T::LazyBody`): neither a shebang nor a BOM
/// is stripped, so a body that starts with U+FEFF reports it as the file's lex does.
pub fn lex_soa_keep_shebang(src: &[u8], edition: u16, out: &mut LexToks) -> Result<(), LexError> {
    scan::<false, _>(src, edition, out, false, false)
}

fn scan<const TRIVIA: bool, S: TokenSink>(src: &[u8], edition: u16, out: &mut S, strip_shebang: bool, strip_bom: bool) -> Result<(), LexError> {
    scan_hooked::<TRIVIA, S, NoHook>(src, edition, out, strip_shebang, strip_bom, &mut NoHook)
}

/// Sees every token the scanner emits (after the sink has it); answering a byte position
/// resumes the scan there (the hook has emitted the tokens up to it).
trait ScanHook {
    fn token<S: TokenSink>(&mut self, src: &[u8], edition: u16, kind: T, lo: usize, hi: usize, out: &mut S) -> Option<usize>;
}

struct NoHook;

impl ScanHook for NoHook {
    #[inline(always)]
    fn token<S: TokenSink>(&mut self, _: &[u8], _: u16, _: T, _: usize, _: usize, _: &mut S) -> Option<usize> { None }
}

/// The braces the skeleton lexer is inside of.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ContainerCtx {
    /// the file root, an inline `mod`, `impl` or `trait` body: items, whose fn bodies may be lazy
    ItemScope,
    /// `extern [abi] { .. }`: foreign items have no bodies
    ForeignMod,
    /// anything else (struct, enum, use tree, macro, eager fn body, a brace in a header)
    Opaque,
}

/// Where an item header at item scope stands on its way to a fn body.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum FnHeaderState {
    Idle,
    /// `fn` (expecting the name: `fn(` is a type)
    SeenFn,
    /// `fn name`, in its generics until `(`
    SeenName { angle: u32 },
    /// in the parameter list, `(` depth >= 1
    InParams(u32),
    /// after the parameters: return type and where clause until `{` or `;`
    AfterParams { paren: u32, bracket: u32, angle: u32, arrow: bool },
}

/// Attributes that change nothing about how an item's tokens are read: an item with any other
/// outer attribute (an attribute macro may take the item's tokens, body included) keeps its
/// body as tokens.
fn inert_attr(name: &[u8]) -> bool {
    matches!(name, b"inline" | b"cold" | b"allow" | b"warn" | b"deny" | b"forbid" | b"expect" | b"deprecated"
        | b"must_use" | b"doc" | b"track_caller" | b"cfg" | b"stable" | b"unstable" | b"rustfmt" | b"clippy"
        | b"diagnostic" | b"no_mangle" | b"export_name" | b"link_section" | b"target_feature" | b"optimize"
        | b"allow_internal_unstable" | b"must_not_suspend" | b"coverage" | b"instruction_set")
        || name.starts_with(b"rustc_")
}

/// The skeleton lexer's state (`lex_skeleton_into`): stack only, about 100 bytes.
struct SkeletonState<'m> {
    ctx: [ContainerCtx; 64],
    ctx_len: usize,
    /// braces opened past the 64 the stack holds (all Opaque)
    overflow: u32,
    fn_state: FnHeaderState,
    /// `mod`, `impl` or `trait` at item scope: its `{` opens an item scope
    pending_container: bool,
    pending_extern: bool,
    header_paren: u32,
    header_bracket: u32,
    header_angle: u32,
    /// braces opened inside the current item header (const generics, array lengths, patterns)
    inner_brace: u32,
    /// `[` depth of the attribute being read (0: none)
    attr_depth: u32,
    attr_outer: bool,
    attr_name_next: bool,
    /// the item's body stays tokens: a non-inert outer attribute, `const` or `async`, or `impl`
    /// after the return arrow (cache/items.rs reads such bodies as interface text)
    blocked: bool,
    prev: T,
    prev2: T,
    /// tokens emitted so far
    n: u32,
    meta: Option<&'m mut Vec<LazyBodyTok>>,
}

impl<'m> SkeletonState<'m> {
    fn new(meta: Option<&'m mut Vec<LazyBodyTok>>) -> Self {
        let mut ctx = [ContainerCtx::Opaque; 64];
        ctx[0] = ContainerCtx::ItemScope;
        Self {
            ctx, ctx_len: 1, overflow: 0, fn_state: FnHeaderState::Idle, pending_container: false, pending_extern: false,
            header_paren: 0, header_bracket: 0, header_angle: 0, inner_brace: 0, attr_depth: 0, attr_outer: false,
            attr_name_next: false, blocked: false, prev: T::Eof, prev2: T::Eof, n: 0, meta,
        }
    }

    #[inline]
    fn top(&self) -> ContainerCtx {
        if self.overflow > 0 { ContainerCtx::Opaque } else { self.ctx[self.ctx_len - 1] }
    }

    fn push(&mut self, c: ContainerCtx) {
        if self.overflow > 0 || self.ctx_len == self.ctx.len() {
            self.overflow += 1;
        } else {
            self.ctx[self.ctx_len] = c;
            self.ctx_len += 1;
        }
    }

    fn reset_header(&mut self) {
        self.fn_state = FnHeaderState::Idle;
        self.pending_container = false;
        self.pending_extern = false;
        self.header_paren = 0;
        self.header_bracket = 0;
        self.header_angle = 0;
        self.blocked = false;
    }

    fn close_brace(&mut self) {
        if self.overflow > 0 {
            self.overflow -= 1;
        } else if self.ctx_len > 1 {
            self.ctx_len -= 1;
        } else {
            return;
        }
        if self.top() == ContainerCtx::ItemScope {
            if self.inner_brace > 0 { self.inner_brace -= 1; } else { self.reset_header(); }
        }
    }

    /// A `{` at item scope: an item body (a lazily kept fn body, an item scope, an opaque
    /// body) or a brace inside the header.
    fn open_brace<S: TokenSink>(&mut self, src: &[u8], edition: u16, lo: usize, out: &mut S) -> Option<usize> {
        // `name! {`: a macro's braces (`-> ! {` is a never-returning fn's body)
        let bang = self.prev == T::Not && matches!(self.prev2, T::Ident | T::RawIdent);
        if self.attr_depth > 0 {
            self.push(ContainerCtx::Opaque);
            self.inner_brace += 1;
            return None;
        }
        match self.fn_state {
            FnHeaderState::AfterParams { paren: 0, bracket: 0, angle: 0, .. } if !bang => {
                let blocked = self.blocked;
                self.reset_header();
                let body = (!blocked).then(|| crate::skip_body::simd_skip_body(src, lo, edition)).flatten()
                    .filter(|m| m.flags & crate::skip_body::SKELETON_REJECT_MASK == 0
                        && (m.byte_hi - m.byte_lo) as usize <= crate::skip_body::LAZY_BODY_MAX_BYTES);
                match body {
                    Some(m) => {
                        if let Some(meta) = self.meta.as_deref_mut() {
                            meta.push(LazyBodyTok { tok_idx: self.n, flags: m.flags });
                        }
                        out.push(T::LazyBody, m.byte_lo, m.byte_hi);
                        out.push(T::CloseBrace, m.byte_hi, m.byte_hi + 1);
                        self.n += 2;
                        self.prev2 = T::LazyBody;
                        self.prev = T::CloseBrace;
                        return Some(m.byte_hi as usize + 1);
                    }
                    // the body is lexed as tokens
                    None => self.push(ContainerCtx::Opaque),
                }
            }
            FnHeaderState::Idle if self.header_paren == 0 && self.header_bracket == 0 && self.header_angle == 0 => {
                let c = if bang {
                    ContainerCtx::Opaque
                } else if self.pending_container && !self.blocked {
                    ContainerCtx::ItemScope
                } else if self.pending_extern {
                    ContainerCtx::ForeignMod
                } else {
                    ContainerCtx::Opaque
                };
                self.reset_header();
                self.push(c);
            }
            _ => {
                self.push(ContainerCtx::Opaque);
                self.inner_brace += 1;
            }
        }
        None
    }

    /// A token other than a brace at item scope, outside attributes.
    fn header_token(&mut self, src: &[u8], kind: T, lo: usize, hi: usize) {
        let zero = self.header_paren == 0 && self.header_bracket == 0;
        match self.fn_state {
            FnHeaderState::Idle => {}
            FnHeaderState::SeenFn => {
                if matches!(kind, T::Ident | T::RawIdent) {
                    self.fn_state = FnHeaderState::SeenName { angle: 0 };
                    self.pending_container = false;
                    self.pending_extern = false;
                    return;
                }
                // `fn(..)`: a type; read on as the header
                self.fn_state = FnHeaderState::Idle;
            }
            FnHeaderState::SeenName { angle } => {
                self.fn_state = match kind {
                    T::Lt => FnHeaderState::SeenName { angle: angle + 1 },
                    T::Gt => FnHeaderState::SeenName { angle: angle.saturating_sub(1) },
                    T::Shr => FnHeaderState::SeenName { angle: angle.saturating_sub(2) },
                    T::OpenParen if angle == 0 => FnHeaderState::InParams(1),
                    T::Semi | T::Not | T::Eq if angle == 0 => { self.reset_header(); return; }
                    _ => FnHeaderState::SeenName { angle },
                };
                return;
            }
            FnHeaderState::InParams(d) => {
                self.fn_state = match kind {
                    T::OpenParen => FnHeaderState::InParams(d + 1),
                    T::CloseParen if d == 1 => FnHeaderState::AfterParams { paren: 0, bracket: 0, angle: 0, arrow: false },
                    T::CloseParen => FnHeaderState::InParams(d - 1),
                    _ => FnHeaderState::InParams(d),
                };
                return;
            }
            FnHeaderState::AfterParams { mut paren, mut bracket, mut angle, mut arrow } => {
                match kind {
                    T::OpenParen => paren += 1,
                    T::CloseParen => paren = paren.saturating_sub(1),
                    T::OpenBracket => bracket += 1,
                    T::CloseBracket => bracket = bracket.saturating_sub(1),
                    T::Lt if paren == 0 && bracket == 0 => angle += 1,
                    T::Gt if paren == 0 && bracket == 0 => angle = angle.saturating_sub(1),
                    T::Shr if paren == 0 && bracket == 0 => angle = angle.saturating_sub(2),
                    T::RArrow if paren == 0 && bracket == 0 => arrow = true,
                    T::KwImpl if arrow => self.blocked = true,
                    // a macro in the return type or where clause (`-> !` is the never type)
                    T::Not if matches!(self.prev, T::Ident | T::RawIdent) => { self.reset_header(); return; }
                    T::Semi | T::Eq if paren == 0 && bracket == 0 && angle == 0 => { self.reset_header(); return; }
                    _ => {}
                }
                self.fn_state = FnHeaderState::AfterParams { paren, bracket, angle, arrow };
                return;
            }
        }
        // Idle: the header of some item
        match kind {
            // an item macro (`impl !Send` keeps its scope)
            T::Not if matches!(self.prev, T::Ident | T::RawIdent) => {
                self.pending_container = false;
                self.pending_extern = false;
            }
            T::OpenParen => self.header_paren += 1,
            T::CloseParen => self.header_paren = self.header_paren.saturating_sub(1),
            T::OpenBracket => self.header_bracket += 1,
            T::CloseBracket => self.header_bracket = self.header_bracket.saturating_sub(1),
            T::Lt if zero => self.header_angle += 1,
            T::Gt if zero => self.header_angle = self.header_angle.saturating_sub(1),
            T::Shr if zero => self.header_angle = self.header_angle.saturating_sub(2),
            T::Semi if zero => self.reset_header(),
            T::KwMod | T::KwImpl | T::KwTrait if zero && self.header_angle == 0 => self.pending_container = true,
            T::KwStruct | T::KwEnum | T::KwUse => self.pending_container = false,
            T::KwExtern if zero => self.pending_extern = true,
            T::KwConst | T::KwAsync if zero && self.header_angle == 0 => self.blocked = true,
            T::KwFn if zero && self.header_angle == 0 && !matches!(self.prev, T::PathSep | T::Dot) => self.fn_state = FnHeaderState::SeenFn,
            T::Ident if &src[lo..hi] == b"union" => self.pending_container = false,
            _ => {}
        }
    }
}

impl ScanHook for SkeletonState<'_> {
    fn token<S: TokenSink>(&mut self, src: &[u8], edition: u16, kind: T, lo: usize, hi: usize, out: &mut S) -> Option<usize> {
        self.n += 1;
        let mut skip = None;
        match kind {
            T::OpenBrace if self.top() == ContainerCtx::ItemScope => skip = self.open_brace(src, edition, lo, out),
            T::OpenBrace => self.push(ContainerCtx::Opaque),
            T::CloseBrace => self.close_brace(),
            _ if self.top() != ContainerCtx::ItemScope => {}
            _ if self.attr_depth > 0 => {
                if self.attr_name_next {
                    self.attr_name_next = false;
                    let inert = matches!(kind, T::Ident) && inert_attr(&src[lo..hi]);
                    if self.attr_outer && self.fn_state == FnHeaderState::Idle && !inert { self.blocked = true; }
                }
                match kind {
                    T::OpenBracket => self.attr_depth += 1,
                    T::CloseBracket => self.attr_depth -= 1,
                    _ => {}
                }
            }
            T::OpenBracket if self.prev == T::Pound || (self.prev == T::Not && self.prev2 == T::Pound) => {
                self.attr_depth = 1;
                self.attr_outer = self.prev == T::Pound;
                self.attr_name_next = true;
            }
            T::Pound => {}
            T::Not if self.prev == T::Pound => {}
            _ => self.header_token(src, kind, lo, hi),
        }
        if skip.is_none() {
            self.prev2 = self.prev;
            self.prev = kind;
        }
        skip
    }
}

/// A skeleton lex (W2.3a): `lex_into`'s tokens, except that the body of a fn item at item
/// scope (the file, inline `mod`, `impl`, `trait`) whose `skip_body` flags allow a later parse
/// of it alone stays one `T::LazyBody` token (`{`, `LazyBody` over the bytes between the
/// braces, `}`). The answer is a function of `(src, edition)` alone: a compact token image
/// re-lexes it (compact_toks.rs `FLAG_SKELETON_LEX`). `lazy_meta` receives each LazyBody's index
/// and flags.
pub fn lex_skeleton_into<S: TokenSink>(src: &[u8], edition: u16, sink: &mut S, lazy_meta: Option<&mut Vec<LazyBodyTok>>) -> Result<(), LexError> {
    let mut state = SkeletonState::new(lazy_meta);
    scan_hooked::<false, S, _>(src, edition, sink, true, true, &mut state)
}

/// `lex_skeleton_into` into columns, with `lazy_meta`.
pub fn lex_skeleton_soa(src: &[u8], edition: u16) -> Result<LexToks, LexError> {
    let mut toks = LexToks::with_capacity(src.len() / 6);
    let mut meta = Vec::new();
    lex_skeleton_into(src, edition, &mut toks, Some(&mut meta))?;
    toks.lazy_meta = meta;
    Ok(toks)
}

fn scan_hooked<const TRIVIA: bool, S: TokenSink, H: ScanHook>(src: &[u8], edition: u16, out: &mut S, strip_shebang: bool, strip_bom: bool, hook: &mut H) -> Result<(), LexError> {
    let n = src.len();
    let mut i = 0usize;
    // BOM (a file's start only: a slice lexed alone keeps it)
    if strip_bom && n >= 3 && &src[0..3] == b"\xEF\xBB\xBF" {
        i = 3;
    }
    // shebang (rustc_lexer::strip_shebang: `#!` unless the next token past whitespace and plain
    // comments is `[`)
    if strip_shebang && n >= i + 2 && src[i] == b'#' && src[i + 1] == b'!' {
        let mut j = i + 2;
        while j < n && (src[j] == b' ' || src[j] == b'\t') {
            j += 1;
        }
        // rustc strip_shebang: `#!` starts an inner attribute when the next token after
        // whitespace and plain comments is `[`
        loop {
            while j < n && matches!(src[j], b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c) { j += 1; }
            if src[j..].starts_with(b"//") && !((src[j..].starts_with(b"///") && !src[j..].starts_with(b"////")) || src[j..].starts_with(b"//!")) {
                while j < n && src[j] != b'\n' { j += 1; }
            } else if src[j..].starts_with(b"/*") && !((src[j..].starts_with(b"/**") && !src[j..].starts_with(b"/***") && !src[j..].starts_with(b"/**/")) || src[j..].starts_with(b"/*!")) {
                let mut depth = 0usize;
                while j < n {
                    if src[j..].starts_with(b"/*") { depth += 1; j += 2; } else if src[j..].starts_with(b"*/") { depth -= 1; j += 2; if depth == 0 { break; } } else { j += 1; }
                }
            } else {
                break;
            }
        }
        if j >= n || src[j] != b'[' {
            let lo = i;
            while i < n && src[i] != b'\n' {
                i += 1;
            }
            if TRIVIA {
                out.push(T::Comment, lo as u32, i as u32);
            }
        }
    }
    let err = |pos: usize, msg: &'static str| LexError { pos: pos as u32, msg: msg.into() };
    while i < n {
        let c = src[i];
        let lo = i;
        let kind = match c {
            _ if c >= 0x80 && pattern_whitespace_len(src, i) > 0 => {
                i += pattern_whitespace_len(src, i);
                continue;
            }
            b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c => {
                i += 1;
                // Indentation and other whitespace runs need no token dispatch
                // per byte.
                loop {
                    i = skip_spaces(src, i);
                    if i < n && matches!(src[i], b'\t' | b'\n' | b'\r' | 0x0b | 0x0c) {
                        i += 1;
                    } else {
                        break;
                    }
                }
                continue;
            }
            b'/' => {
                if i + 1 < n && src[i + 1] == b'/' {
                    i = find_byte(src, i, b'\n');
                    if !TRIVIA {
                        continue;
                    }
                    comment_kind(&src[lo..i])
                } else if i + 1 < n && src[i + 1] == b'*' {
                    let mut depth = 1;
                    i += 2;
                    while depth > 0 {
                        // only a `/` or `*` can begin a delimiter
                        i = find_byte2(src, i, b'/', b'*');
                        if i + 1 >= n {
                            return Err(err(lo, "unterminated block comment"));
                        }
                        if src[i] == b'/' && src[i + 1] == b'*' {
                            depth += 1;
                            i += 2;
                        } else if src[i] == b'*' && src[i + 1] == b'/' {
                            depth -= 1;
                            i += 2;
                        } else {
                            i += 1;
                        }
                    }
                    if !TRIVIA {
                        continue;
                    }
                    comment_kind(&src[lo..i])
                } else if i + 1 < n && src[i + 1] == b'=' {
                    i += 2;
                    T::SlashEq
                } else {
                    i += 1;
                    T::Slash
                }
            }
            b'"' => {
                i = lex_quoted(src, i + 1, b'"').ok_or_else(|| err(lo, "unterminated string"))?;
                i = lex_suffix(src, i);
                T::Str
            }
            b'\'' => {
                // char literal or lifetime
                if i + 1 < n && src[i + 1] == b'\\' {
                    i = lex_quoted(src, i + 1, b'\'').ok_or_else(|| err(lo, "bad char"))?;
                    i = lex_suffix(src, i);
                    T::Char
                } else {
                    // one utf8 char
                    let mut j = i + 1;
                    if j >= n {
                        return Err(err(lo, "bad quote"));
                    }
                    j += utf8_len(src[j]);
                    if j < n && src[j] == b'\'' {
                        i = lex_suffix(src, j + 1);
                        T::Char
                    } else if is_ident_start(src[i + 1]) {
                        let mut j = i + 1;
                        // raw lifetime 'r#a
                        let mut raw_from = None;
                        if j + 2 < n && src[j] == b'r' && src[j + 1] == b'#' && is_ident_start(src[j + 2]) {
                            j += 2;
                            raw_from = Some(j);
                        }
                        j = ident_run_end(src, j);
                        // rustc_parse lexer: the name of a raw lifetime is a valid raw identifier
                        if let Some(from) = raw_from {
                            match &src[from..j] {
                                b"_" => return Err(err(lo, "`_` cannot be a raw lifetime")),
                                b"self" => return Err(err(lo, "`self` cannot be a raw lifetime")),
                                b"super" => return Err(err(lo, "`super` cannot be a raw lifetime")),
                                b"Self" => return Err(err(lo, "`Self` cannot be a raw lifetime")),
                                b"crate" => return Err(err(lo, "`crate` cannot be a raw lifetime")),
                                _ => {}
                            }
                        }
                        // rustc_lexer `UnknownPrefixLifetime`: `'foo#` (an error from edition 2021)
                        if edition >= 2021 && j < n && src[j] == b'#' {
                            return Err(err(lo, "prefix is unknown"));
                        }
                        i = j;
                        T::Lifetime
                    } else {
                        return Err(err(lo, "bad char literal"));
                    }
                }
            }
            b'0'..=b'9' => {
                let (j, k) = lex_number(src, i);
                i = j;
                k
            }
            b'(' => {
                i += 1;
                T::OpenParen
            }
            b')' => {
                i += 1;
                T::CloseParen
            }
            b'[' => {
                i += 1;
                T::OpenBracket
            }
            b']' => {
                i += 1;
                T::CloseBracket
            }
            b'{' => {
                i += 1;
                T::OpenBrace
            }
            b'}' => {
                i += 1;
                T::CloseBrace
            }
            b';' => {
                i += 1;
                T::Semi
            }
            b',' => {
                i += 1;
                T::Comma
            }
            b'.' => {
                if i + 1 < n && src[i + 1] == b'.' {
                    if i + 2 < n && src[i + 2] == b'.' {
                        i += 3;
                        T::DotDotDot
                    } else if i + 2 < n && src[i + 2] == b'=' {
                        i += 3;
                        T::DotDotEq
                    } else {
                        i += 2;
                        T::DotDot
                    }
                } else {
                    i += 1;
                    T::Dot
                }
            }
            b':' => {
                if i + 1 < n && src[i + 1] == b':' {
                    i += 2;
                    T::PathSep
                } else {
                    i += 1;
                    T::Colon
                }
            }
            b'#' => {
                i += 1;
                T::Pound
            }
            b'$' => {
                i += 1;
                T::Dollar
            }
            b'?' => {
                i += 1;
                T::Question
            }
            b'@' => {
                i += 1;
                T::At
            }
            b'~' => {
                i += 1;
                T::Tilde
            }
            b'=' => {
                if i + 1 < n && src[i + 1] == b'=' {
                    i += 2;
                    T::EqEq
                } else if i + 1 < n && src[i + 1] == b'>' {
                    i += 2;
                    T::FatArrow
                } else {
                    i += 1;
                    T::Eq
                }
            }
            b'!' => {
                if i + 1 < n && src[i + 1] == b'=' {
                    i += 2;
                    T::Ne
                } else {
                    i += 1;
                    T::Not
                }
            }
            b'<' => {
                if i + 1 < n && src[i + 1] == b'<' {
                    if i + 2 < n && src[i + 2] == b'=' {
                        i += 3;
                        T::ShlEq
                    } else {
                        i += 2;
                        T::Shl
                    }
                } else if i + 1 < n && src[i + 1] == b'=' {
                    i += 2;
                    T::Le
                } else if i + 1 < n && src[i + 1] == b'-' {
                    i += 2;
                    T::LArrow
                } else {
                    i += 1;
                    T::Lt
                }
            }
            b'>' => {
                if i + 1 < n && src[i + 1] == b'>' {
                    if i + 2 < n && src[i + 2] == b'=' {
                        i += 3;
                        T::ShrEq
                    } else {
                        i += 2;
                        T::Shr
                    }
                } else if i + 1 < n && src[i + 1] == b'=' {
                    i += 2;
                    T::Ge
                } else {
                    i += 1;
                    T::Gt
                }
            }
            b'-' => {
                if i + 1 < n && src[i + 1] == b'>' {
                    i += 2;
                    T::RArrow
                } else if i + 1 < n && src[i + 1] == b'=' {
                    i += 2;
                    T::MinusEq
                } else {
                    i += 1;
                    T::Minus
                }
            }
            b'+' => op2(src, &mut i, T::Plus, T::PlusEq),
            b'*' => op2(src, &mut i, T::Star, T::StarEq),
            b'%' => op2(src, &mut i, T::Percent, T::PercentEq),
            b'^' => op2(src, &mut i, T::Caret, T::CaretEq),
            b'&' => {
                if i + 1 < n && src[i + 1] == b'&' {
                    i += 2;
                    T::AndAnd
                } else {
                    op2(src, &mut i, T::And, T::AndEq)
                }
            }
            b'|' => {
                if i + 1 < n && src[i + 1] == b'|' {
                    i += 2;
                    T::OrOr
                } else {
                    op2(src, &mut i, T::Or, T::OrEq)
                }
            }
            _ if is_ident_start(c) => {
                // prefixed literals
                if c == b'b' && i + 1 < n && src[i + 1] == b'\'' {
                    i = lex_quoted(src, i + 2, b'\'').ok_or_else(|| err(lo, "bad byte"))?;
                    i = lex_suffix(src, i);
                    T::Byte
                } else if (c == b'b' || (c == b'c' && edition >= 2021)) && i + 1 < n && src[i + 1] == b'"' {
                    i = lex_quoted(src, i + 2, b'"').ok_or_else(|| err(lo, "bad string"))?;
                    i = lex_suffix(src, i);
                    if c == b'b' {
                        T::ByteStr
                    } else {
                        T::CStr
                    }
                } else if let Some(j) = raw_string_start(src, i).filter(|_| c != b'c' || edition >= 2021) {
                    i = lex_raw_string(src, j).ok_or_else(|| err(lo, "unterminated raw string"))?;
                    i = lex_suffix(src, i);
                    // br".." is a raw byte string, cr".." a raw C string
                    match c {
                        b'b' => T::ByteStr,
                        b'c' => T::CStr,
                        _ => T::RawStr,
                    }
                } else if c == b'r' && i + 2 < n && src[i + 1] == b'#' && is_ident_start(src[i + 2]) {
                    let j = ident_run_end(src, i + 2);
                    i = j;
                    T::RawIdent
                } else {
                    let j = ident_run_end(src, i + 1);
                    let k = keyword(&src[i..j], edition).unwrap_or(T::Ident);
                    // rustc_lexer `ident_or_unknown_prefix`: an identifier right before `#`, `"` or
                    // `'` is a reserved prefix, an error from edition 2021 (the known prefixes
                    // `b`, `br`, `c`, `cr`, `r` were taken above)
                    if edition >= 2021 && j < n && matches!(src[j], b'#' | b'"' | b'\'') {
                        return Err(err(i, "prefix is unknown"));
                    }
                    if k == T::Ident && is_raw_body(&src[i..j]) {
                        // `name! {` of a registered raw-body macro: hand the body over untokenised
                        let mut m = j;
                        while m < n && (src[m] == b' ' || src[m] == b'\t' || src[m] == b'\n' || src[m] == b'\r') {
                            m += 1;
                        }
                        if m < n && src[m] == b'!' {
                            let mut q = m + 1;
                            while q < n && (src[q] == b' ' || src[q] == b'\t' || src[q] == b'\n' || src[q] == b'\r') {
                                q += 1;
                            }
                            if q < n && src[q] == b'{' {
                                let end = skip_braced(src, q).ok_or_else(|| err(q, "unterminated macro body"))?;
                                for (k, a, b) in [(T::Ident, i, j), (T::Not, m, m + 1), (T::OpenBrace, q, q + 1), (T::RawBody, q + 1, end), (T::CloseBrace, end, end + 1)] {
                                    out.push(k, a as u32, b as u32);
                                    // (a brace after `!` never starts a lazily kept body)
                                    let _ = hook.token(src, edition, k, a, b, out);
                                }
                                i = end + 1;
                                continue;
                            }
                        }
                    }
                    i = j;
                    k
                }
            }
            _ => return Err(err(lo, "unexpected character")),
        };
        out.push(kind, lo as u32, i as u32);
        if let Some(next) = hook.token(src, edition, kind, lo, i, out) {
            i = next;
        }
    }
    out.push(T::Eof, n as u32, n as u32);
    Ok(())
}

#[inline]
fn op2(src: &[u8], i: &mut usize, a: T, b: T) -> T {
    if *i + 1 < src.len() && src[*i + 1] == b'=' {
        *i += 2;
        b
    } else {
        *i += 1;
        a
    }
}

fn utf8_len(c: u8) -> usize {
    if c < 0x80 {
        1
    } else if c >> 5 == 0b110 {
        2
    } else if c >> 4 == 0b1110 {
        3
    } else {
        4
    }
}

/// From just after the opening quote; returns index after the closing quote.
fn lex_quoted(src: &[u8], mut i: usize, q: u8) -> Option<usize> {
    let n = src.len();
    loop {
        // the body up to the next quote or escape
        i = find_byte2(src, i, q, b'\\');
        if i >= n {
            return None;
        }
        if src[i] == b'\\' {
            i += 2;
        } else {
            return Some(i + 1);
        }
    }
}

fn lex_suffix(src: &[u8], i: usize) -> usize {
    if i < src.len() && is_ident_start(src[i]) && (src[i] < 0x80 || pattern_whitespace_len(src, i) == 0) {
        return ident_run_end(src, i);
    }
    i
}

/// r"..", r#".."#, br"..", cr"..": returns the index of the first `#` or `"` after the prefix.
fn raw_string_start(src: &[u8], i: usize) -> Option<usize> {
    let n = src.len();
    let j = if src[i] == b'r' {
        i + 1
    } else if (src[i] == b'b' || src[i] == b'c') && i + 1 < n && src[i + 1] == b'r' {
        i + 2
    } else {
        return None;
    };
    let mut k = j;
    while k < n && src[k] == b'#' {
        k += 1;
    }
    if k < n && src[k] == b'"' {
        Some(j)
    } else {
        None
    }
}

fn lex_raw_string(src: &[u8], mut i: usize) -> Option<usize> {
    let n = src.len();
    let mut hashes = 0;
    while src[i] == b'#' {
        hashes += 1;
        i += 1;
    }
    i += 1; // quote
    while i < n {
        if src[i] == b'"' {
            let mut k = 0;
            while k < hashes && i + 1 + k < n && src[i + 1 + k] == b'#' {
                k += 1;
            }
            if k == hashes {
                return Some(i + 1 + hashes);
            }
        }
        i += 1;
    }
    None
}

// Keep this in the Rust loop even with both trivia specializations: otherwise
// LLVM can outline a helper that Relax's single entry used to inline.
#[inline(always)]
fn lex_number(src: &[u8], mut i: usize) -> (usize, T) {
    let n = src.len();
    let mut float = false;
    if src[i] == b'0' && i + 1 < n && matches!(src[i + 1], b'x' | b'o' | b'b') {
        let hex = src[i + 1] == b'x';
        i += 2;
        while i < n && (src[i].is_ascii_digit() || src[i] == b'_' || (hex && src[i].is_ascii_hexdigit())) {
            i += 1;
        }
        return (lex_suffix(src, i), T::Int);
    }
    while i < n && (src[i].is_ascii_digit() || src[i] == b'_') {
        i += 1;
    }
    if i < n && src[i] == b'.' {
        let next = if i + 1 < n { src[i + 1] } else { 0 };
        if next.is_ascii_digit() {
            float = true;
            i += 1;
            while i < n && (src[i].is_ascii_digit() || src[i] == b'_') {
                i += 1;
            }
        } else if next != b'.' && !is_ident_start(next) {
            // `1.` is a float
            return (i + 1, T::Float);
        }
    }
    if i < n && (src[i] == b'e' || src[i] == b'E') {
        let mut j = i + 1;
        if j < n && (src[j] == b'+' || src[j] == b'-') {
            j += 1;
        }
        while j < n && src[j] == b'_' {
            j += 1;
        }
        if j < n && src[j].is_ascii_digit() {
            float = true;
            i = j;
            while i < n && (src[i].is_ascii_digit() || src[i] == b'_') {
                i += 1;
            }
        }
    }
    let s = i;
    let i = lex_suffix(src, i);
    if i > s && src[s] == b'f' {
        float = true;
    }
    (i, if float { T::Float } else { T::Int })
}

fn comment_kind(text: &[u8]) -> T {
    if (text.starts_with(b"///") && !text.starts_with(b"////"))
        || (text.starts_with(b"/**") && !text.starts_with(b"/***"))
        || text.starts_with(b"//!")
        || text.starts_with(b"/*!")
    {
        T::DocComment
    } else {
        T::Comment
    }
}

/// 1-based line and column of a byte position.
/// Byte offsets where each line of `src` starts (0 first): with line_col_at, line_col without
/// scanning the source for every position (a file's macro sites asked it of the whole prefix each:
/// quadratic in a 1.7 MB file).
pub fn line_starts(src: &[u8]) -> Vec<u32> {
    let mut v = vec![0u32];
    for (i, &c) in src.iter().enumerate() {
        if c == b'\n' {
            v.push(i as u32 + 1);
        }
    }
    v
}

/// line_col(src, pos) from `src`'s line_starts (`len` = src.len()): the same 1-based line and
/// byte column.
pub fn line_col_at(lines: &[u32], len: usize, pos: u32) -> (usize, usize) {
    let pos = pos.min(len as u32);
    let line = lines.partition_point(|&start| start <= pos);
    (line, (pos - lines[line - 1]) as usize + 1)
}

pub fn line_col(src: &[u8], pos: u32) -> (usize, usize) {
    let pos = (pos as usize).min(src.len());
    let mut line = 1;
    let mut col = 1;
    for &c in &src[..pos] {
        if c == b'\n' {
            line += 1;
            col = 1;
        } else {
            col += 1;
        }
    }
    (line, col)
}

/// From an opening `{`, returns the index of its matching `}`. Strings, raw strings,
/// chars/lifetimes and comments follow the Rust lexer's rules (raw bodies are
/// Rust-lexable today, so the boundaries are exactly rustc's).
pub fn skip_braced(src: &[u8], open: usize) -> Option<usize> {
    let n = src.len();
    let mut depth = 0i32;
    let mut i = open;
    while i < n {
        let c = src[i];
        match c {
            b'{' | b'(' | b'[' => {
                depth += 1;
                i += 1;
            }
            b'}' | b')' | b']' => {
                depth -= 1;
                if depth == 0 {
                    return if c == b'}' { Some(i) } else { None };
                }
                i += 1;
            }
            b'/' if i + 1 < n && src[i + 1] == b'/' => {
                while i < n && src[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if i + 1 < n && src[i + 1] == b'*' => {
                let mut d = 1;
                i += 2;
                while d > 0 && i + 1 < n {
                    if src[i] == b'/' && src[i + 1] == b'*' {
                        d += 1;
                        i += 2;
                    } else if src[i] == b'*' && src[i + 1] == b'/' {
                        d -= 1;
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
            }
            b'"' => i = lex_quoted(src, i + 1, b'"')?,
            b'\'' => {
                if i + 1 < n && src[i + 1] == b'\\' {
                    i = lex_quoted(src, i + 1, b'\'')?;
                } else if i + 2 < n && src[i + 1 + utf8_len(src[i + 1]).min(n - i - 2)] == b'\'' {
                    i += 1 + utf8_len(src[i + 1]) + 1;
                } else {
                    // lifetime-like: skip the quote only
                    i += 1;
                }
            }
            b'r' | b'b' | b'c' => {
                if (i == 0 || !is_ident_cont(src[i - 1])) && raw_string_start(src, i).is_some() {
                    let j = raw_string_start(src, i)?;
                    i = lex_raw_string(src, j)?;
                } else if (c == b'b' || c == b'c') && (i == 0 || !is_ident_cont(src[i - 1])) && i + 1 < n && src[i + 1] == b'"' {
                    i = lex_quoted(src, i + 2, b'"')?;
                } else {
                    // identifier
                    while i < n && is_ident_cont(src[i]) {
                        i += 1;
                    }
                }
            }
            _ if is_ident_start(c) => {
                while i < n && is_ident_cont(src[i]) {
                    i += 1;
                }
            }
            _ => i += 1,
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tokens::{from_toks, from_toks_no_docs, from_toks_no_docs_soa, from_toks_soa, Span};

    fn check_delimiters(kinds: &[T]) {
        let mut next = kinds.len();
        for start in (0..=kinds.len()).rev() {
            if matches!(kinds.get(start), Some(T::Eof | T::OpenParen | T::CloseParen |
                T::OpenBracket | T::CloseBracket | T::OpenBrace | T::CloseBrace)) {
                next = start;
            }
            assert_eq!(next_delim_or_eof(kinds, start), next, "native at {start}");
            assert_eq!(delim_swar(&kinds[start..]) + start, next, "SWAR at {start}");
            #[cfg(target_arch = "x86_64")]
            assert_eq!(unsafe { delim_x86::sse2(&kinds[start..]) } + start, next, "SSE2 at {start}");
        }
        assert_eq!(next_delim_or_eof(kinds, usize::MAX), kinds.len());
    }

    /// The full lex of `src` rebuilt from its skeleton lex: each `T::LazyBody` lexed alone.
    fn expand_skeleton(src: &[u8], edition: u16, sk: &LexToks) -> Vec<Tok> {
        let mut out = Vec::new();
        let mut m = 0;
        for i in 0..sk.len() {
            let t = sk.at(i);
            if t.kind != T::LazyBody {
                out.push(t);
                continue;
            }
            assert_eq!(sk.lazy_meta[m].tok_idx as usize, i, "lazy_meta out of step");
            m += 1;
            assert_eq!((sk.kind_at(i - 1), sk.kind_at(i + 1)), (T::OpenBrace, T::CloseBrace));
            assert_eq!((sk.span_at(i - 1).hi, sk.span_at(i + 1).lo), (t.lo, t.hi));
            let mut body = Vec::new();
            lex(&src[t.lo as usize..t.hi as usize], edition, &mut body).expect("a lazy body lexes alone");
            body.pop();
            out.extend(body.into_iter().map(|b| Tok { kind: b.kind, lo: b.lo + t.lo, hi: b.hi + t.lo }));
        }
        assert_eq!(m, sk.lazy_meta.len());
        out
    }

    /// Which fn bodies of `src` the skeleton lex keeps (their text, trimmed).
    fn lazy_bodies(src: &str) -> Vec<String> {
        let sk = lex_skeleton_soa(src.as_bytes(), 2021).unwrap();
        assert_eq!(expand_skeleton(src.as_bytes(), 2021, &sk), { let mut v = Vec::new(); lex(src.as_bytes(), 2021, &mut v).unwrap(); v }, "{src}");
        (0..sk.len()).filter(|&i| sk.kind_at(i) == T::LazyBody)
            .map(|i| src[sk.span_at(i).lo as usize..sk.span_at(i).hi as usize].trim().to_string()).collect()
    }

    /// W2.3a: exactly the fn item bodies become `T::LazyBody`, never a brace of a header, a
    /// container or a macro.
    #[test]
    fn skeleton_lexer_complex_headers_and_const_generic_braces() {
        let src = "fn f<const N: usize>() -> Foo<{ N + 1 }> where [(); { 1 + 1 }]: { body_f }
impl<const N: usize> T<{ N }> { fn m(&self) { body_m } fn d(&self); }
fn g() -> my_ty_mac! { i32 } { eager_g }
fn empty() {}
extern \"C\" { fn ext(); }
extern \"C\" fn cb() { body_cb }
struct S { f: fn() -> u32 }
macro_rules! m { () => { fn x() { 1 } }; }
mod inner { pub(crate) fn p(x: [u8; { 4 }], S { a }: S) -> Vec<Vec<u8>> { body_p } }
trait Tr { fn dflt(&self) -> u8 { body_dflt } fn req(&self); }
impl From<fn() -> u8> for S { fn from(_: fn() -> u8) -> S { body_from } }
fn never() -> ! { loop {} }
const fn kept_c() -> u8 { eager_const }
async fn kept_a() { eager_async }
fn ret_impl() -> impl Iterator<Item = u8> { eager_impl }
#[inline] #[cfg(all())] fn inert() { body_inert }
#[my_attr] fn attributed() { eager_attr }
#[async_trait] impl A for S { fn inside() { eager_inside_attr } }
fn outer() { fn nested() { eager_nested } }
fn with_item() { struct L; }
fn with_macro() { my_mac!(); }
fn with_vec() { let v = vec![1]; }
const C: [u8; { fn c() {} 1 }] = [0];
impl !Send for S {}
foo! { fn in_macro() { eager_macro } }
";
        assert_eq!(lazy_bodies(src), ["body_f", "body_m", "", "body_cb", "body_p", "body_dflt", "body_from", "loop {}",
            "body_inert", "let v = vec![1];"]);
        // the flags recorded for each body, and an oversized body kept as tokens
        let sk = lex_skeleton_soa(b"fn a() { let x = vec![1]; } fn b() {}", 2021).unwrap();
        assert_eq!(sk.lazy_meta.len(), 2);
        assert_eq!(sk.lazy_flags(sk.lazy_meta[0].tok_idx as usize).unwrap() & crate::skip_body::SB_HAS_ANY_MAC, crate::skip_body::SB_HAS_ANY_MAC);
        assert_eq!(sk.lazy_flags(sk.lazy_meta[1].tok_idx as usize), Some(0));
        let big = format!("fn big() {{ {} }}", "x; ".repeat(crate::skip_body::LAZY_BODY_MAX_BYTES / 3 + 1));
        assert!(lazy_bodies(&big).is_empty());
        // a lex error ahead of or after the bodies is the full lex's
        assert_eq!(lex_skeleton_soa(b"fn a() {} `", 2021).unwrap_err().pos, { let mut v = Vec::new(); lex(b"fn a() {} `", 2021, &mut v).unwrap_err().pos });
    }

    /// A lazy body that starts with U+FEFF: the full lex's validation reports it, and so does
    /// the body's, lexed alone (a BOM is stripped only at a file's start, never at a slice's).
    #[test]
    fn skeleton_body_bom_reports_like_full_lex() {
        let src = "fn f() {\u{FEFF}1}".as_bytes();
        let mut toks = LexToks::default();
        lex_soa(src, 2021, &mut toks).unwrap();
        let full = validate_file_soa(src, &toks, 2021).unwrap_err();
        assert!(full.msg.contains("feff"), "{full:?}");
        let sk = lex_skeleton_soa(src, 2021).unwrap();
        let body = sk.span_at(sk.lazy_meta.first().expect("the body stays lazy").tok_idx as usize);
        let text = &src[body.lo as usize..body.hi as usize];
        let mut alone = LexToks::default();
        lex_soa_keep_shebang(text, 2021, &mut alone).unwrap();
        assert_eq!(alone.span_at(0).lo, 0, "the body's U+FEFF starts its first token, as in the file's lex");
        let (err, _) = validate_body_soa(text, &alone, 2021, body.lo);
        assert_eq!(err.map(|e| (e.pos, e.msg)), Some((full.pos, full.msg.clone())));
        assert_eq!(validate_lazy_slice(src, body.lo, body.hi, 2021).map(|e| (e.pos, e.msg)), Some((full.pos, full.msg)));
        // a file's own BOM is still stripped, `include!`d files' too
        assert!(lex(b"\xEF\xBB\xBFfn f() {}", 2021, &mut Vec::new()).is_ok());
        assert!(lex_keep_shebang(b"\xEF\xBB\xBF1", 2021, &mut Vec::new()).is_ok());
    }

    /// Every Relax source: the skeleton lex with each lazy body lexed alone is the full lex.
    #[test]
    fn skeleton_lex_expands_to_full_lex_on_all_relax_sources() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let (mut files, mut lazy) = (0, 0);
        let mut dirs = vec![root.to_owned()];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                if entry.file_type().unwrap().is_dir() {
                    if entry.file_name() != "target" { dirs.push(path); }
                } else if path.extension().is_some_and(|s| s == "rs") {
                    let src = std::fs::read(&path).unwrap();
                    let mut full = Vec::new();
                    if lex(&src, 2021, &mut full).is_err() { continue; }
                    let sk = lex_skeleton_soa(&src, 2021).unwrap_or_else(|e| panic!("{}: {e:?}", path.display()));
                    assert_eq!(expand_skeleton(&src, 2021, &sk), full, "{}", path.display());
                    files += 1;
                    lazy += sk.lazy_meta.len();
                }
            }
        }
        assert!(files > 100 && lazy > 1000, "{files} files, {lazy} lazy bodies");
    }

    #[test]
    fn soa_lex_toks_roundtrip_all_relax_sources() {
        assert_eq!((size_of::<T>(), size_of::<Span32>(), align_of::<Span32>()), (1, 8, 4));
        let mut checked_parser = false;
        crate::for_each_relax_source(|path, src| {
            let mut aos = Vec::new();
            let mut soa = LexToks::default();
            assert_eq!(lex(src, 2021, &mut aos), lex_soa(src, 2021, &mut soa), "lex {path:?}");
            assert_eq!(aos, soa.to_aos(), "token columns {path:?}");
            assert_eq!(validate_file(src, &aos, 2021), validate_file_soa(src, &soa, 2021), "validate {path:?}");
            if path.ends_with("front/src/parser.rs") {
                check_delimiters(&soa.kinds);
                checked_parser = true;
            }
        });
        assert!(checked_parser, "missing parser corpus");
        // Force long runs, unaligned loads, absent hits and EOF in the middle.
        let mut kinds = [T::KwTry; 99];
        for i in [31, 32, 63, 64, 98] {
            for k in [T::OpenParen, T::CloseBrace, T::Eof, T::Semi] {
                kinds[i] = k;
                check_delimiters(&kinds);
            }
            kinds[i] = T::KwTry;
        }
        for src in [b"#! /bin/tool\n{ /// doc\n x::y }".as_slice(), b"(]"] {
            let mut aos = Vec::new();
            let mut soa = LexToks::default();
            assert_eq!(lex_keep_shebang(src, 2018, &mut aos), lex_soa_keep_shebang(src, 2018, &mut soa));
            assert_eq!(soa, LexToks::from_aos(&aos));
            let span = |lo, hi| Span { lo, hi, ..Span::DUMMY };
            assert_eq!(from_toks(src, &aos, &span).map(|s| s.to_string()),
                       from_toks_soa(src, &soa, &span).map(|s| s.to_string()));
            assert_eq!(from_toks_no_docs(src, &aos, &span).map(|s| s.to_string()),
                       from_toks_no_docs_soa(src, &soa, &span).map(|s| s.to_string()));
        }
    }
}
