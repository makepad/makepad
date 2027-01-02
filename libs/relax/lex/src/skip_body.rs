//! Byte ranges for incremental source edits. Only the delimiters and lexical forms
//! that can hide them need decoding; the rest of a function has no token storage.
//! The skeleton lexer (lexer.rs `lex_skeleton_into`) keeps a fn body as one `T::LazyBody`
//! token when this scan's flags show that a later parse of it alone parses it as the file's
//! parse would (no items, no macro but a pure built-in expression macro, no inner attribute).
use crate::lexer::{find_byte, find_byte2, ident_run_end, lex_quoted, lex_raw_string, scan_bytes::Lanes};

pub const SB_HAS_IMPL: u16 = 1 << 0;
/// an `ident!` call whose name is not in `PURE_EXPR_BUILTINS` (or written as a path or raw name)
pub const SB_HAS_NON_BUILTIN_MAC: u16 = 1 << 1;
pub const SB_HAS_LINK_ATTR: u16 = 1 << 2;
pub const SB_HAS_INNER_ATTR: u16 = 1 << 3;
pub const SB_HAS_NON_ASCII: u16 = 1 << 4;
pub const SB_HAS_BARE_CR: u16 = 1 << 5;
/// reserved: a mismatched delimiter or unclosed literal or comment makes the scan answer None
pub const SB_HAS_MISMATCH: u16 = 1 << 6;
/// `use`, `mod`, `extern`, `macro_rules` or `include` at a word boundary
pub const SB_HAS_USE_MOD_EXTERN: u16 = 1 << 7;
/// any `ident!` call, pure built-ins included
pub const SB_HAS_ANY_MAC: u16 = 1 << 8;
/// a body-local item keyword: `fn` (not `fn(`), `struct`, `enum`, `trait`, `static`, `type`,
/// `pub`, `union` before a name, `macro`, `const` (not `*const`, not `const {`)
pub const SB_HAS_ITEM_KW: u16 = 1 << 9;
/// `line!`, `column!`, `file!`, `module_path!` or the word `caller` (Location::caller)
pub const SB_HAS_POS_MACRO: u16 = 1 << 10;
/// `///`, `//!`, `/**`, `/*!` inside the body
pub const SB_HAS_DOC_COMMENT: u16 = 1 << 11;
/// a `#` outside literals and comments (an attribute, or a raw literal's or name's `r#`)
pub const SB_HAS_ATTR: u16 = 1 << 12;
/// a `'`, `"` or `r#` (literals whose escapes and suffixes the file validation checks)
pub const SB_HAS_QUOTE_OR_ESC: u16 = 1 << 13;

/// Bodies with any of these flags are lexed token by token by the skeleton lexer.
pub const SKELETON_REJECT_MASK: u16 = SB_HAS_IMPL
    | SB_HAS_NON_BUILTIN_MAC
    | SB_HAS_LINK_ATTR
    | SB_HAS_INNER_ATTR
    | SB_HAS_BARE_CR
    | SB_HAS_MISMATCH
    | SB_HAS_USE_MOD_EXTERN
    | SB_HAS_ITEM_KW
    | SB_HAS_DOC_COMMENT;

/// The longest body (bytes between its braces) the skeleton lexer keeps as one token: a giant
/// generated table is lexed as tokens.
pub const LAZY_BODY_MAX_BYTES: usize = 64 * 1024;

/// Built-in expression macros a body may call and still be parsed alone later: the parser
/// expands them in place (parser.rs `body_outline` accepts them unless a definition or an
/// import shadows the name, `MacroScope::shadows_pure_builtins`). `include*`, `env`,
/// `option_env` (late inputs a cold boot's CodeDB recipe states only if its load reads them),
/// `compile_error`, `thread_local`, `asm` and friends, `macro_rules`, `cfg_select`, `dbg` (a std
/// macro the load expands: not in `program::BUILTIN_MACROS`) and every other name are not.
pub const PURE_EXPR_BUILTINS: &[&str] = &[
    "format_args", "format", "print", "println", "eprint", "eprintln", "write", "writeln", "vec",
    "panic", "todo", "unimplemented", "unreachable", "assert", "assert_eq", "assert_ne", "debug_assert",
    "debug_assert_eq", "debug_assert_ne", "matches", "concat", "stringify", "line", "column", "file",
    "module_path", "cfg",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SkippedBodyMeta {
    /// the first byte after `{`
    pub byte_lo: u32,
    /// the closing `}`
    pub byte_hi: u32,
    pub flags: u16,
    /// line feeds between the braces
    pub newlines: u32,
}

/// The open delimiters of a scan: inline up to 64 deep, spilled to the heap beyond.
struct SmallDelimStack {
    inline: [u8; 64],
    len: usize,
    spill: Vec<u8>,
}

impl SmallDelimStack {
    fn new() -> Self { Self { inline: [0; 64], len: 0, spill: Vec::new() } }
    #[inline]
    fn push(&mut self, close: u8) {
        if self.len < self.inline.len() { self.inline[self.len] = close; } else { self.spill.push(close); }
        self.len += 1;
    }
    #[inline]
    fn pop(&mut self) -> Option<u8> {
        if self.len == 0 { return None; }
        self.len -= 1;
        if self.len < self.inline.len() { Some(self.inline[self.len]) } else { self.spill.pop() }
    }
}

// `candidates` marks the bytes the scan has to look at: delimiters, quotes, `/`, `!`, `#`, line
// ends, non-ASCII bytes and the first letter of a word that may be an item keyword. It may mark
// any other byte too (the scan decides on the source); it may not miss one.

/// `candidates` by table lookups.
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
mod lookup {
    use crate::lexer::scan_bytes::Lanes;

    /// Two nibble tables: a byte's classes are `low[b & 15] & high[b >> 4]`, a bit each.
    pub(super) struct Classes {
        pub low: [u8; 16],
        pub high: [u8; 16],
    }

    impl Classes {
        /// Class `k` is every byte that pairs a low and a high nibble of `sets[k]`; an empty set is
        /// every byte.
        const fn new(sets: [&[u8]; 8]) -> Self {
            let mut t = Self { low: [0; 16], high: [0; 16] };
            let mut k = 0;
            while k < 8 {
                let mut i = 0;
                while i < sets[k].len() {
                    let b = sets[k][i] as usize;
                    t.low[b & 15] |= 1 << k;
                    t.high[b >> 4] |= 1 << k;
                    i += 1;
                }
                while sets[k].is_empty() && i < 16 {
                    t.low[i] |= 1 << k;
                    t.high[i] |= 1 << k;
                    i += 1;
                }
                k += 1;
            }
            t
        }
    }

    const NON_ASCII: &[u8] = b"\x80\x91\xa2\xb3\xc4\xd5\xe6\xf7\x88\x99\xaa\xbb\xcc\xdd\xee\xff";
    /// Bits 0..4: the bytes that are candidates by themselves. Bits 4..8: the rest of ASCII
    /// identifiers' bytes. Exact, by the nibbles each set spans.
    pub(super) static BYTES: Classes = Classes::new([b"\n\r", b"!\"#'()/", b"[]{}", NON_ASCII,
        b"0123456789", b"ABCDEFGHIJKLMNOabcdefghijklmno", b"PQRSTUVWXYZpqrstuvwxyz", b"_"]);
    pub(super) const SYNTAX_BITS: u8 = 0x0f;
    pub(super) const WORD_BITS: u8 = 0xf0;

    /// The first three letters of impl, include; mod, macro, macro_rules; enum, union; fn; use,
    /// extern; const, caller; struct, static, trait, type; pub: a class for each family. A word of
    /// a family's letters in another mix passes too.
    pub(super) static FIRST: Classes = Classes::new([b"i", b"m", b"eu", b"f", b"eu", b"c", b"st", b"p"]);
    pub(super) static SECOND: Classes = Classes::new([b"mn", b"ao", b"n", b"n", b"sx", b"ao", b"try", b"u"]);
    pub(super) static THIRD: Classes = Classes::new([b"cp", b"cd", b"iu", b"", b"et", b"ln", b"apr", b"b"]);

    /// A vector with a table lookup per nibble.
    ///
    /// # Safety
    /// Every method needs the CPU feature of the lookup: NEON, SSSE3 or AVX2.
    pub(super) trait Lookup: Lanes {
        /// the classes of each byte
        unsafe fn classes(self, t: &Classes) -> Self;
        unsafe fn and(self, other: Self) -> Self;
    }

    /// The lanes with any of `bits`. A function, for a closure could not promise to inline into
    /// its caller's CPU features.
    ///
    /// # Safety
    /// `V`'s CPU feature
    #[inline(always)]
    unsafe fn any_of<V: Lookup>(v: V, bits: u8) -> u64 { v.and(V::splat(bits)).eq(V::splat(0)).not().mask() }

    /// # Safety
    /// `V`'s CPU feature, and `V::WIDTH + 2` readable bytes at `p`
    #[inline(always)]
    pub(super) unsafe fn candidates<V: Lookup>(p: *const u8) -> u64 {
        let v = V::load(p);
        let bytes = v.classes(&BYTES);
        // SAFETY: the caller's two bytes past the vector
        let (second, third) = (V::load(p.add(1)), V::load(p.add(2)));
        let prefix = v.classes(&FIRST).and(second.classes(&SECOND)).and(third.classes(&THIRD));
        // a word starts after no identifier byte; what is before lane 0 is not known here
        let inside = any_of(bytes, WORD_BITS) << (1 << V::LANE_SHIFT);
        any_of(bytes, SYNTAX_BITS) | any_of(prefix, 0xff) & !inside
    }
}

/// # Safety
/// `V`'s CPU feature, and `V::WIDTH` readable bytes at `a` and at `b`
#[inline(always)]
unsafe fn equal_lanes<V: Lanes>(a: *const u8, b: *const u8) -> u64 { V::load(a).eq(V::load(b)).mask() }

// The same for CPUs without a table lookup, each bit a source byte. Check keyword prefixes in
// parallel; the last three lanes may complete a word in the next vector and are checked
// individually.
// Prefixes: impl, inc(lude), mod, mac(ro), ext(ern), use, fn, st(ruct|atic), en(um),
// tr(ait), ty(pe), pu(b), un(ion), co(nst), ca(ller).
#[cfg(any(test, not(target_arch = "aarch64")))]
macro_rules! candidates {
    ($eq:ident, $high:expr, $width:expr) => {{
        let m = $eq(b'm');
        let i = $eq(b'i');
        let e = $eq(b'e');
        let u = $eq(b'u');
        let f = $eq(b'f');
        let s = $eq(b's');
        let t = $eq(b't');
        let p = $eq(b'p');
        let c = $eq(b'c');
        let n1 = $eq(b'n') >> 1;
        let keywords = i & (m >> 1) & (p >> 2) & ($eq(b'l') >> 3)
            | i & n1 & (c >> 2)
            | m & (($eq(b'o') >> 1) & ($eq(b'd') >> 2) | ($eq(b'a') >> 1) & (c >> 2))
            | e & ($eq(b'x') >> 1) & (t >> 2)
            | u & (s >> 1) & (e >> 2)
            | (f | e | u) & n1
            | s & (t >> 1)
            | t & (($eq(b'r') >> 1) | ($eq(b'y') >> 1))
            | p & (u >> 1)
            | c & (($eq(b'o') >> 1) | ($eq(b'a') >> 1))
            | (i | m | e | u | f | s | t | p | c) & (7u32 << ($width - 3));
        (keywords | $high | $eq(b'{') | $eq(b'}') | $eq(b'(') | $eq(b')')
            | $eq(b'[') | $eq(b']') | $eq(b'"') | $eq(b'\'') | $eq(b'/') | $eq(b'!')
            | $eq(b'#') | $eq(b'\r') | $eq(b'\n')) as u64
    }};
}

#[derive(Clone, Copy)]
struct Chunks {
    width: usize,
    /// the bytes `candidates` reads at its pointer: `width`, or more to see a word's next letters
    reads: usize,
    /// log2 of the bits a mask gives each byte
    lane_shift: u32,
    candidates: unsafe fn(*const u8) -> u64,
    /// reads `width` bytes at each pointer
    equal: unsafe fn(*const u8, *const u8) -> u64,
}

impl Chunks {
    fn native() -> Self {
        #[cfg(target_arch = "aarch64")]
        { neon::CHUNKS }
        #[cfg(target_arch = "x86_64")]
        {
            #[cfg(not(makepad_os))]
            if std::is_x86_feature_detected!("avx2") { return x86::AVX2; }
            if std::is_x86_feature_detected!("ssse3") { x86::SSSE3 } else { x86::SSE2 }
        }
        #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
        { swar::CHUNKS }
    }

    /// the mask of the first `n` lanes, 1 to `width`
    fn lanes(self, n: usize) -> u64 { u64::MAX >> (u64::BITS as usize - (n << self.lane_shift)) }
}

#[cfg(any(test, not(any(target_arch = "aarch64", target_arch = "x86_64"))))]
mod swar {
    use super::Lanes;
    /// a bit per lane
    unsafe fn pack(mask: u64) -> u32 { ((mask >> 7).wrapping_mul(0x0102_0408_1020_4080) >> 56) as u32 }
    unsafe fn mask(p: *const u8) -> u64 {
        let v = u64::load(p);
        let eq = |b| pack(v.eq(u64::splat(b)));
        candidates!(eq, pack(v.mask()), 8)
    }
    unsafe fn equal(a: *const u8, b: *const u8) -> u64 { pack(super::equal_lanes::<u64>(a, b)) as u64 }
    pub(super) const CHUNKS: super::Chunks = super::Chunks { width: 8, reads: 8, lane_shift: 0, candidates: mask, equal };
}

#[cfg(target_arch = "aarch64")]
mod neon {
    use super::{equal_lanes, lookup::{self, Classes, Lookup}, Chunks, Lanes};
    use core::arch::aarch64::*;

    impl Lookup for uint8x16_t {
        #[inline(always)]
        unsafe fn classes(self, t: &Classes) -> Self {
            // SAFETY: both tables are 16 bytes.
            let (low, high) = (vld1q_u8(t.low.as_ptr()), vld1q_u8(t.high.as_ptr()));
            vandq_u8(vqtbl1q_u8(low, vandq_u8(self, vdupq_n_u8(15))), vqtbl1q_u8(high, vshrq_n_u8::<4>(self)))
        }
        #[inline(always)]
        unsafe fn and(self, other: Self) -> Self { vandq_u8(self, other) }
    }

    pub(super) const CHUNKS: Chunks = Chunks {
        width: 16,
        reads: 18,
        lane_shift: uint8x16_t::LANE_SHIFT,
        candidates: lookup::candidates::<uint8x16_t>,
        equal: equal_lanes::<uint8x16_t>,
    };
}

#[cfg(target_arch = "x86_64")]
mod x86 {
    use super::{equal_lanes, lookup::{self, Classes, Lookup}, Chunks, Lanes};
    use core::arch::x86_64::*;

    impl Lookup for __m128i {
        #[inline]
        #[target_feature(enable = "ssse3")]
        unsafe fn classes(self, t: &Classes) -> Self {
            // SAFETY: both tables are 16 bytes.
            let (low, high) = (_mm_loadu_si128(t.low.as_ptr().cast()), _mm_loadu_si128(t.high.as_ptr().cast()));
            let nibble = _mm_set1_epi8(15);
            _mm_and_si128(_mm_shuffle_epi8(low, _mm_and_si128(self, nibble)), _mm_shuffle_epi8(high, _mm_and_si128(_mm_srli_epi16::<4>(self), nibble)))
        }
        #[inline(always)]
        unsafe fn and(self, other: Self) -> Self { _mm_and_si128(self, other) }
    }

    #[cfg(not(makepad_os))]
    impl Lookup for __m256i {
        #[inline]
        #[target_feature(enable = "avx2")]
        unsafe fn classes(self, t: &Classes) -> Self {
            // SAFETY: both tables are 16 bytes. The shuffle looks up in each half's own copy.
            let low = _mm256_broadcastsi128_si256(_mm_loadu_si128(t.low.as_ptr().cast()));
            let high = _mm256_broadcastsi128_si256(_mm_loadu_si128(t.high.as_ptr().cast()));
            let nibble = _mm256_set1_epi8(15);
            _mm256_and_si256(_mm256_shuffle_epi8(low, _mm256_and_si256(self, nibble)), _mm256_shuffle_epi8(high, _mm256_and_si256(_mm256_srli_epi16::<4>(self), nibble)))
        }
        #[inline]
        #[target_feature(enable = "avx2")]
        unsafe fn and(self, other: Self) -> Self { _mm256_and_si256(self, other) }
    }

    unsafe fn sse2_candidates(p: *const u8) -> u64 {
        let v = __m128i::load(p);
        let eq = |b| v.eq(__m128i::splat(b)).mask() as u32;
        candidates!(eq, v.mask() as u32, 16)
    }
    #[target_feature(enable = "ssse3")]
    unsafe fn ssse3_candidates(p: *const u8) -> u64 { lookup::candidates::<__m128i>(p) }
    #[cfg(not(makepad_os))]
    #[target_feature(enable = "avx2")]
    unsafe fn avx2_candidates(p: *const u8) -> u64 { lookup::candidates::<__m256i>(p) }
    #[cfg(not(makepad_os))]
    #[target_feature(enable = "avx2")]
    unsafe fn avx2_equal(a: *const u8, b: *const u8) -> u64 { equal_lanes::<__m256i>(a, b) }

    pub(super) const SSE2: Chunks = Chunks { width: 16, reads: 16, lane_shift: 0, candidates: sse2_candidates, equal: equal_lanes::<__m128i> };
    pub(super) const SSSE3: Chunks = Chunks { reads: 18, candidates: ssse3_candidates, ..SSE2 };
    #[cfg(not(makepad_os))]
    pub(super) const AVX2: Chunks = Chunks { width: 32, reads: 34, lane_shift: 0, candidates: avx2_candidates, equal: avx2_equal };
}

/// Common prefix length and exclusive old/new ends of the changed range.
pub fn simd_diff_range(old: &[u8], new: &[u8]) -> (usize, usize, usize) {
    diff(old, new, Chunks::native())
}

fn diff(old: &[u8], new: &[u8], chunks: Chunks) -> (usize, usize, usize) {
    let n = old.len().min(new.len());
    let width = chunks.width;
    let lanes = chunks.lanes(width);
    let mut prefix = 0;
    while n - prefix >= width {
        // SAFETY: both chunks fit within the common length; `Chunks` are of this CPU.
        let mask = unsafe { (chunks.equal)(old[prefix..].as_ptr(), new[prefix..].as_ptr()) };
        if mask != lanes { prefix += ((!mask).trailing_zeros() >> chunks.lane_shift) as usize; break; }
        prefix += width;
    }
    while prefix < n && old[prefix] == new[prefix] { prefix += 1; }
    let mut tail = 0;
    while n - prefix - tail >= width {
        let a = old.len() - tail - width;
        let b = new.len() - tail - width;
        // SAFETY: each chunk ends `tail` bytes before its text's end; `Chunks` are of this CPU.
        let mask = unsafe { (chunks.equal)(old[a..].as_ptr(), new[b..].as_ptr()) };
        let different = !mask & lanes;
        if different != 0 { tail += width - 1 - (different.ilog2() >> chunks.lane_shift) as usize; break; }
        tail += width;
    }
    while tail < n - prefix && old[old.len()-1-tail] == new[new.len()-1-tail] { tail += 1; }
    (prefix, old.len()-tail, new.len()-tail)
}

fn ident(b: u8) -> bool { b.is_ascii_alphanumeric() || b == b'_' || b >= 128 }

fn ascii_space(b: u8) -> bool { b == b' ' || (b'\t'..=b'\r').contains(&b) }

fn unicode_space(s: &[u8]) -> usize {
    if s.starts_with(&[0xc2, 0x85]) { 2 }
    else if matches!(s, [0xe2, 0x80, 0x8e | 0x8f | 0xa8 | 0xa9, ..]) { 3 }
    else { 0 }
}

fn boundary(s: &[u8], i: usize) -> bool {
    i == 0 || !ident(s[i - 1]) || (s[i - 1] >= 128 &&
        (s[..i].ends_with(&[0xc2, 0x85]) || i >= 3 && unicode_space(&s[i-3..i]) == 3))
}

fn literal_prefix(s: &[u8], start: usize, floor: usize) -> bool {
    let raw_ident = start - floor >= 2 && &s[start-2..start] == b"r#" && boundary(s, start - 2);
    !raw_ident && (start == floor || boundary(s, start))
}

// Identify a raw literal at its opening quote. Raw prefixes must start a token;
// e.g. the spelling 'cr' in edition 2018 is an identifier.
fn raw_hashes(s: &[u8], quote: usize, edition: u16, floor: usize) -> Option<usize> {
    let mut start = quote;
    while start > floor && s[start - 1] == b'#' { start -= 1; }
    let hashes = quote - start;
    if start == floor || s[start - 1] != b'r' { return None; }
    start -= 1;
    if start > floor && (s[start - 1] == b'b' || (s[start - 1] == b'c' && edition >= 2021)) { start -= 1; }
    literal_prefix(s, start, floor).then_some(hashes)
}

fn block_comment(s: &[u8], mut i: usize) -> Option<usize> {
    let mut depth = 1;
    loop {
        i = find_byte2(s, i, b'/', b'*');
        match s.get(i..)? {
            [b'/', b'*', ..] => { depth += 1; i += 2; }
            [b'*', b'/', ..] => { depth -= 1; i += 2; if depth == 0 { return Some(i); } }
            [_, _, ..] => i += 1,
            _ => return None,
        }
    }
}

fn note_bytes(span: &[u8], after: Option<u8>, meta: &mut SkippedBodyMeta) {
    if !span.is_ascii() { meta.flags |= SB_HAS_NON_ASCII; }
    let mut i = find_byte2(span, 0, b'\n', b'\r');
    while i < span.len() {
        if span[i] == b'\n' { meta.newlines = meta.newlines.saturating_add(1); }
        else if span.get(i + 1).copied().or(after) != Some(b'\n') { meta.flags |= SB_HAS_BARE_CR; }
        i = find_byte2(span, i + 1, b'\n', b'\r');
    }
}

/// The first byte at or after `i` that is no ASCII whitespace.
fn next_solid(s: &[u8], i: usize) -> Option<u8> {
    s.get(i..)?.iter().copied().find(|&b| !ascii_space(b))
}

/// The flags of the `ident!` call whose name ends at `word_hi` (exclusive) in body `floor..`.
fn macro_flags(s: &[u8], floor: usize, word_hi: usize) -> u16 {
    let mut lo = word_hi;
    while lo > floor && (s[lo - 1].is_ascii_alphanumeric() || s[lo - 1] == b'_') { lo -= 1; }
    let name = &s[lo..word_hi];
    // a non-ASCII name, a raw name or a path: not a plain built-in's spelling. A comment
    // before the name (`m::/* c */ vec!`) could hide a path, so it is no plain spelling either.
    let plain = !name.is_empty() && (lo == floor || s[lo - 1] < 128)
        && !(lo >= floor + 2 && &s[lo - 2..lo] == b"r#")
        && !matches!(s[floor..lo].iter().rev().find(|&&b| !ascii_space(b)), Some(&(b':' | b'/' | 128..)));
    let mut flags = SB_HAS_ANY_MAC;
    if !(plain && PURE_EXPR_BUILTINS.iter().any(|b| b.as_bytes() == name)) { flags |= SB_HAS_NON_BUILTIN_MAC; }
    if matches!(name, b"line" | b"column" | b"file" | b"module_path") { flags |= SB_HAS_POS_MACRO; }
    flags
}

/// Scan one braced body with the literal rules of the file's Rust edition.
pub fn simd_skip_body(src: &[u8], open_brace: usize, edition: u16) -> Option<SkippedBodyMeta> {
    scan(src, open_brace, edition, Chunks::native())
}

fn scan(s: &[u8], open: usize, edition: u16, chunks: Chunks) -> Option<SkippedBodyMeta> {
    if s.get(open) != Some(&b'{') { return None; }
    let mut i = open + 1;
    let floor = i;
    let mut meta = SkippedBodyMeta { byte_lo: i.try_into().ok()?, byte_hi: 0, flags: 0, newlines: 0 };
    let mut delimiters = SmallDelimStack::new();
    let mut base = i;
    let mut bits = 0u64;
    let mut next = i;
    let mut literal_floor = i;
    // the last byte of the previous significant token (through trivia), and where it is
    let mut previous = b'{';
    let mut previous_at = open;
    while i < s.len() {
        if i >= next {
            base = i;
            let mut width = chunks.width;
            bits = if s.len() - i >= chunks.reads {
                // SAFETY: the `reads` bytes at `i` are in `s`; `Chunks` are of this CPU.
                unsafe { (chunks.candidates)(s[i..].as_ptr()) }
            } else {
                // near the end of the text every byte is looked at
                width = width.min(s.len() - i);
                chunks.lanes(width)
            };
            next = i + width;
        }
        let active = bits & (u64::MAX << ((i - base) << chunks.lane_shift));
        let at = if active == 0 { next } else { base + (active.trailing_zeros() >> chunks.lane_shift) as usize };
        if let Some(k) = s[i..at].iter().rposition(|&b| !ascii_space(b)) {
            previous = s[i + k];
            previous_at = i + k;
        }
        i = at;
        if i == next { continue; }
        let b = s[i];
        let mut end = i + 1;
        let mut trivia = false;
        match b {
            b'(' | b'[' | b'{' => delimiters.push(match b { b'(' => b')', b'[' => b']', _ => b'}' }),
            b')' | b']' | b'}' => match delimiters.pop() {
                Some(close) if close == b => {}
                None if b == b'}' => { meta.byte_hi = i.try_into().ok()?; return Some(meta); }
                _ => return None,
            },
            b'/' if s.get(end) == Some(&b'/') => {
                let rest = &s[i..];
                if (rest.starts_with(b"///") && !rest.starts_with(b"////")) || rest.starts_with(b"//!") {
                    meta.flags |= SB_HAS_DOC_COMMENT;
                }
                end = find_byte(s, end, b'\n');
                trivia = true;
            }
            b'/' if s.get(end) == Some(&b'*') => {
                let rest = &s[i..];
                if (rest.starts_with(b"/**") && !rest.starts_with(b"/***") && !rest.starts_with(b"/**/")) || rest.starts_with(b"/*!") {
                    meta.flags |= SB_HAS_DOC_COMMENT;
                }
                end = block_comment(s, end + 1)?;
                trivia = true;
            }
            b'"' => {
                meta.flags |= SB_HAS_QUOTE_OR_ESC;
                end = if let Some(hashes) = raw_hashes(s, i, edition, literal_floor) {
                    lex_raw_string(s, i - hashes)?
                } else { lex_quoted(s, end, b'"')? };
                end = ident_run_end(s, end);
                literal_floor = end;
            }
            b'\'' => {
                meta.flags |= SB_HAS_QUOTE_OR_ESC;
                let ch = *s.get(end)?;
                let width = match ch { 0..=0x7f => 1, 0x80..=0xdf => 2, 0xe0..=0xef => 3, _ => 4 };
                if ch == b'\\' || (i > literal_floor && s[i - 1] == b'b' && literal_prefix(s, i - 1, literal_floor)) {
                    end = lex_quoted(s, end, b'\'')?;
                } else if s.get(end + width) == Some(&b'\'') {
                    end += width + 1;
                } else if ident(ch) && !ch.is_ascii_digit() {
                    if s[end..].starts_with(b"r#") && s.get(end + 2).is_some_and(|&b| ident(b) && !b.is_ascii_digit()) { end += 2; }
                } else { return None; }
                end = ident_run_end(s, end);
                literal_floor = end;
            }
            b'#' => {
                meta.flags |= SB_HAS_ATTR;
                if i > floor && s[i - 1] == b'r' { meta.flags |= SB_HAS_QUOTE_OR_ESC; }
                // Outer linkage attributes affect body classification. A raw string's
                // hashes do not introduce attributes.
                let at = s[end..].iter().position(|&b| !ascii_space(b)).map(|n| end + n);
                if at.is_some_and(|j| s[j] == b'[') {
                    let j = at.unwrap() + 1;
                    let j = j + s[j..].iter().take_while(|&&b| ascii_space(b)).count();
                    let name = &s[j..ident_run_end(s, j)];
                    if matches!(name, b"link" | b"link_name" | b"link_section" | b"no_mangle" | b"export_name" | b"unsafe"
                        | b"used" | b"lang" | b"global_allocator" | b"panic_handler") || name.starts_with(b"proc_macro") {
                        meta.flags |= SB_HAS_LINK_ATTR;
                    }
                }
            }
            b'!' if s.get(end) != Some(&b'=') => {
                if previous == b'#' { meta.flags |= SB_HAS_INNER_ATTR; }
                // A builtin spelling can be shadowed (the parser checks its scope). The previous
                // significant byte is kept through trivia so that foo /* comment */ !() counts too.
                if ident(previous) { meta.flags |= macro_flags(s, floor, previous_at + 1); }
            }
            b'i' | b'e' | b'm' | b'u' | b'f' | b's' | b't' | b'p' | b'c' if boundary(s, i) => {
                end = ident_run_end(s, i);
                // `r#type` is a name, `x.r#fn` a field
                let raw = i >= floor + 2 && &s[i - 2..i] == b"r#" && boundary(s, i - 2);
                if !raw && previous != b'.' {
                    match &s[i..end] {
                        b"impl" => meta.flags |= SB_HAS_IMPL,
                        b"use" | b"mod" | b"extern" | b"macro_rules" | b"include" => meta.flags |= SB_HAS_USE_MOD_EXTERN,
                        b"fn" if next_solid(s, end) != Some(b'(') => meta.flags |= SB_HAS_ITEM_KW,
                        b"const" if previous != b'*' && next_solid(s, end) != Some(b'{') => meta.flags |= SB_HAS_ITEM_KW,
                        b"union" => {
                            let j = end + s[end..].iter().take_while(|&&b| ascii_space(b)).count();
                            // a name (non-ASCII too) or a comment before one: `union /* c */ U {}`
                            if s.get(j).is_some_and(|&b| b.is_ascii_alphabetic() || b == b'_' || b >= 128 || b == b'/') { meta.flags |= SB_HAS_ITEM_KW; }
                        }
                        b"struct" | b"enum" | b"trait" | b"static" | b"type" | b"pub" | b"macro" => meta.flags |= SB_HAS_ITEM_KW,
                        b"caller" => meta.flags |= SB_HAS_POS_MACRO,
                        _ => {}
                    }
                }
            }
            128.. if unicode_space(&s[i..]) != 0 => { end = i + unicode_space(&s[i..]); trivia = true; }
            _ => trivia = ascii_space(b),
        }
        if !trivia { previous = s[end - 1]; previous_at = end - 1; }
        if end > i + 1 || matches!(b, b'\n' | b'\r' | 128..) { note_bytes(&s[i..end], s.get(end).copied(), &mut meta); }
        i = end;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lexer::{lex, T};

    /// The oracle: every byte a candidate, and equality byte by byte.
    const BYTEWISE: Chunks = {
        unsafe fn every(_: *const u8) -> u64 { 0xff }
        /// # Safety
        /// 8 readable bytes at `a` and at `b`
        unsafe fn equal(a: *const u8, b: *const u8) -> u64 {
            (0..8).fold(0, |m, i| m | ((*a.add(i) == *b.add(i)) as u64) << i)
        }
        Chunks { width: 8, reads: 8, lane_shift: 0, candidates: every, equal }
    };

    fn backends() -> Vec<Chunks> {
        let all = [Chunks::native(), swar::CHUNKS];
        #[cfg(target_arch = "x86_64")]
        let all = all.into_iter().chain([x86::SSE2]).chain(std::is_x86_feature_detected!("ssse3").then_some(x86::SSSE3));
        all.into_iter().collect()
    }

    /// The body at `open` by every backend, which must be the oracle's.
    fn skip(s: &[u8], open: usize, edition: u16) -> Option<SkippedBodyMeta> {
        let want = scan(s, open, edition, BYTEWISE);
        for b in backends() {
            assert_eq!(scan(s, open, edition, b), want, "{} byte chunks at {open}: {:?}", b.width, String::from_utf8_lossy(s));
        }
        want
    }

    fn check_bodies(src: &[u8], edition: u16, nested: bool, path: &std::path::Path) -> usize {
        let mut tokens = Vec::new();
        // Negative fixtures can end in a lex error. Their already lexed, complete groups
        // still give the same independent delimiter oracle.
        let _ = lex(src, edition, &mut tokens);
        let mut stack = Vec::new();
        let mut braces = 0;
        let mut checked = 0;
        for t in tokens {
            let close = match t.kind {
                T::OpenParen => T::CloseParen,
                T::OpenBracket => T::CloseBracket,
                T::OpenBrace => T::CloseBrace,
                T::CloseParen | T::CloseBracket | T::CloseBrace => {
                    let Some((kind, lo)) = stack.pop() else { continue };
                    if kind != t.kind { stack.clear(); braces = 0; continue; }
                    if kind == T::CloseBrace {
                        braces -= 1;
                        if nested || braces == 0 {
                            let got = skip(src, lo, edition);
                            assert_eq!(got.map(|m| m.byte_hi), Some(t.lo), "{}:{lo} edition {edition}", path.display());
                            checked += 1;
                        }
                    }
                    continue;
                }
                _ => continue,
            };
            if close == T::CloseBrace { braces += 1; }
            stack.push((close, t.lo as usize));
        }
        checked
    }

    #[test]
    fn simd_skip_body_matches_lexer_on_edge_cases() {
        let input = br####"{ r###") }"## ["###; br#"}"#; cr#"}"#; b'}'; '{'; '\''; 'a: loop { break 'a; }
            // } "
            /* } /* " */ ] */ #[no_mangle] impl S {} vec![]; foo!(); #![attr] use a; }"####;
        let check = |s: &[u8], edition| {
            assert!(check_bodies(s, edition, true, "fixture.rs".as_ref()) > 0);
            let meta = simd_skip_body(s, 0, edition).unwrap();
            assert_eq!(Some(meta), skip(s, 0, edition));
            meta
        };
        let m = check(input, 2021);
        assert_eq!(m.flags, SB_HAS_IMPL | SB_HAS_LINK_ATTR | SB_HAS_NON_BUILTIN_MAC | SB_HAS_INNER_ATTR | SB_HAS_USE_MOD_EXTERN
            | SB_HAS_ANY_MAC | SB_HAS_ATTR | SB_HAS_QUOTE_OR_ESC);
        assert_eq!((m.byte_lo, m.newlines), (1, 2));
        let m = check("{ simple; impl_foo; '界'; /* \r */ // é\r\n }".as_bytes(), 2021);
        assert_eq!((m.flags, m.newlines), (SB_HAS_BARE_CR | SB_HAS_NON_ASCII | SB_HAS_QUOTE_OR_ESC, 1));
        for src in [b"{(".as_slice(), b"{ [) }", b"{ \"oops }", b"{ /* unterminated }", b" { }"] {
            assert!(simd_skip_body(src, 0, 2021).is_none());
        }
        let editions = br###"fn f() { let _ = stringify!{ cr#"a" }; } /* "# }; } // */"###;
        for (edition, close) in [(2018, 39), (2021, 50)] {
            assert_eq!(simd_skip_body(editions, 7, edition).unwrap().byte_hi, close);
            assert!(check_bodies(editions, edition, true, "edition.rs".as_ref()) > 0);
        }
        check(b"{ stringify!{ r#b'a } }", 2018);
        for body in ["{ r#foo /* gap */ !(); }", "{ foo\u{200e}!(); }", "{ r#vec![]; }", "{ std::vec![]; }"] {
            assert_ne!(check(body.as_bytes(), 2021).flags & SB_HAS_NON_BUILTIN_MAC, 0, "{body}");
        }
        for body in ["{ vec![]; }", "{ vec\x0b![]; }", "{ vec /* gap */ ![]; }"] {
            assert_eq!(check(body.as_bytes(), 2021).flags & (SB_HAS_NON_BUILTIN_MAC | SB_HAS_ANY_MAC), SB_HAS_ANY_MAC, "{body}");
        }
        assert_eq!(check(b"{ let x = !ready; x != y }", 2021).flags, 0);
        let saturated = [b"{".as_slice(), &vec![b'\n'; 65536], b"}"].concat();
        assert_eq!(simd_skip_body(&saturated, 0, 2021).unwrap().newlines, 65536);
    }

    /// The skeleton lexer's reject flags (W2.3a): pure built-in macros versus every other
    /// macro, and item keywords with their word-boundary, raw-name and type-position guards.
    #[test]
    fn skip_body_pure_vs_non_builtin_macros_and_raw_idents() {
        let flags = |body: &str| {
            let src = format!("{{ {body} }}");
            let native = simd_skip_body(src.as_bytes(), 0, 2021).unwrap_or_else(|| panic!("{body}: no body"));
            assert_eq!(Some(native), skip(src.as_bytes(), 0, 2021));
            native.flags
        };
        for body in ["let v = vec![1, 2];", "println!(\"{}\", 1);", "assert_eq!(a, b);", "let _ = format_args!(\"x\");", "cfg!(test);"] {
            assert_eq!(flags(body) & (SB_HAS_ANY_MAC | SB_HAS_NON_BUILTIN_MAC), SB_HAS_ANY_MAC, "pure built-in: {body}");
        }
        for body in ["include!(\"x.rs\");", "thread_local! { static X: u8 = 0; }", "my_mac!();", "my_mod::/* c */ vec![1];", "my_mod:: /* c */ vec!(1);", "include_str!(\"a\");", "compile_error!(\"no\");"] {
            assert_eq!(flags(body) & (SB_HAS_ANY_MAC | SB_HAS_NON_BUILTIN_MAC), SB_HAS_ANY_MAC | SB_HAS_NON_BUILTIN_MAC, "other macro: {body}");
        }
        for body in ["let p: *const u8 = q;", "let x = const { 1 };", "let f: fn(u32) -> u32 = g;", "let r#fn = 1;", "let r#impl = 2;",
            "let union = 1; union += 1;", "let r#type = r#static;", "x.r#const();", "let s: &'static str = \"\";"] {
            assert_eq!(flags(body) & (SB_HAS_ITEM_KW | SB_HAS_IMPL), 0, "no item: {body}");
        }
        for body in ["const X: u8 = 1;", "fn inner() {}", "union U { a: u8 }", "union /* c */ U { a: u8 }", "union Ω { a: u8 }", "struct S;", "static Y: u8 = 0;", "type T = u8;", "enum E {}", "trait Tr {}"] {
            assert_ne!(flags(body) & SB_HAS_ITEM_KW, 0, "item: {body}");
        }
        assert_ne!(flags("impl S {}") & SB_HAS_IMPL, 0);
        assert_eq!(flags("let x = 1; x + 2") & SKELETON_REJECT_MASK, 0);
        assert_eq!(flags("let n = line!(); let c = core::panic::Location::caller();") & SB_HAS_POS_MACRO, SB_HAS_POS_MACRO);
        for body in ["/// doc\nlet a = 1;", "//! inner doc\n", "/** block */ let a = 1;", "/*! inner */"] {
            assert_ne!(flags(body) & SB_HAS_DOC_COMMENT, 0, "doc comment: {body:?}");
        }
        for body in ["//// four\nlet a = 1;", "/**/ let a = 1;", "/*** stars */ let a = 1;"] {
            assert_eq!(flags(body) & SB_HAS_DOC_COMMENT, 0, "plain comment: {body:?}");
        }
        assert_eq!(flags("#[allow(unused)] let a = 1;") & (SB_HAS_ATTR | SB_HAS_LINK_ATTR), SB_HAS_ATTR);
        assert_ne!(flags("let s = \"a\\n\";") & SB_HAS_QUOTE_OR_ESC, 0);
        assert_ne!(flags("let s = r#x;") & SB_HAS_QUOTE_OR_ESC, 0);
        // a body nested deeper than the inline delimiter stack
        let deep = format!("{}x{}", "(".repeat(100), ")".repeat(100));
        assert_eq!(flags(&deep) & SKELETON_REJECT_MASK, 0);
    }

    #[test]
    fn simd_skip_body_matches_lexer_on_all_relax_sources() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let mut files = 0;
        let mut dirs = vec![root.to_owned()];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                if entry.file_type().unwrap().is_dir() {
                    if entry.file_name() != "target" { dirs.push(path); }
                } else if path.extension().is_some_and(|s| s == "rs") {
                    check_bodies(&std::fs::read(&path).unwrap(), 2021, false, &path);
                    files += 1;
                }
            }
        }
        assert!(files > 0, "missing Relax source tree");
    }

    #[test]
    fn simd_skip_body_differential_over_relax_sources() {
        let parser = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../front/src/parser.rs");
        let groups = check_bodies(&std::fs::read(&parser).unwrap(), 2021, true, &parser);
        assert!(groups >= 200, "parser corpus checked {groups} braced groups");
    }

    #[test]
    fn simd_diff_range_matches_scalar_across_chunk_boundaries() {
        let input: Vec<u8> = (0..100).collect();
        for b in backends().into_iter().chain([BYTEWISE]) {
            for n in 0..=input.len() {
                let old = &input[..n];
                assert_eq!(diff(old, old, b), (n, n, n));
                for at in 0..=n {
                    let mut new = old.to_vec();
                    new.insert(at, 255);
                    assert_eq!(diff(old, &new, b), (at, at, at+1));
                    assert_eq!(diff(&new, old, b), (at, at+1, at));
                }
            }
        }
    }

    /// Every item keyword, near miss and candidate byte at every lane, after every kind of byte.
    #[test]
    fn candidates_survive_every_chunk_position() {
        let words = ["impl", "use", "mod", "extern", "macro_rules", "include", "fn", "const", "union", "struct", "enum", "trait",
            "static", "type", "pub", "macro", "caller", "fnx", "import", "r#fn", "vec![]", "foo!()", "\"}\"", "'}'", "// }\n", "/* } */", "#[link]", "\r", "é", "\u{2028}fn"];
        let mut closed = 0;
        for word in words {
            for before in ["", "x", "_", "9", "Z", ".", "é", "\u{85}", "\u{7f}", "r#", "*"] {
                for pad in 0..36 {
                    let src = format!("{{{}{before}{word} U {{ }} }}{}", " ".repeat(pad), " ".repeat(40));
                    closed += skip(src.as_bytes(), 0, 2021).is_some() as u32;
                    // and with the text's end right behind it
                    skip(src.trim_end().as_bytes(), 0, 2021);
                }
            }
        }
        assert!(closed > 10_000, "{closed} bodies closed");
    }

    #[test]
    fn skip_body_matches_the_bytewise_scan_on_syntax_noise() {
        for seed in 0..20000 {
            let mut src = b"{".to_vec();
            src.extend(crate::lexer::tests::noise(seed % 151, seed as u32));
            src.extend_from_slice(b"\n*/ \"# }}");
            skip(&src, 0, if seed % 2 == 0 { 2021 } else { 2018 });
        }
    }

    /// The classes are exact, and no keyword of the scan's list is missed by the prefix tables.
    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    #[test]
    fn byte_classes_are_exact() {
        use super::lookup::*;
        let class = |t: &Classes, b: u8| t.low[b as usize & 15] & t.high[b as usize >> 4];
        for b in 0..=255u8 {
            let c = class(&BYTES, b);
            assert_eq!(c & SYNTAX_BITS != 0, b >= 128 || b"\n\r!\"#'()/[]{}".contains(&b), "{b:#x}");
            assert_eq!(c & WORD_BITS != 0, b.is_ascii_alphanumeric() || b == b'_', "{b:#x}");
        }
        for w in ["impl", "use", "mod", "extern", "macro_rules", "include", "fn ", "fn\n", "const", "union", "struct", "enum", "trait", "static", "type", "pub", "macro", "caller"] {
            let w = w.as_bytes();
            assert_ne!(class(&FIRST, w[0]) & class(&SECOND, w[1]) & class(&THIRD, w[2]), 0, "{w:?}");
        }
    }

    /// On MakepadOS the x86-64 scans stop at 16-byte SSE2 chunks, and either way a source
    /// longer than one AVX2 chunk lexes to the same tokens and delimiters as the scalar scan.
    #[test]
    fn a_source_longer_than_a_vector_lexes_as_the_scalar_scan() {
        #[cfg(all(target_arch = "x86_64", makepad_os))]
        assert_eq!(Chunks::native().width, 16, "MakepadOS picked a 32-byte backend");
        let src = b"fn add(a: u32, b: u32) -> u32 { let s = [a, b]; (s[0] + s[1]) * 2 } // tail";
        assert!(src.len() > 64);
        let mut toks = Vec::new();
        crate::lexer::lex(src, 2021, &mut toks).expect("the source lexes");
        let kinds: Vec<T> = toks.iter().map(|t| t.kind).collect();
        let is_delim = |k: &T| matches!(k, T::Eof | T::OpenParen | T::CloseParen | T::OpenBracket | T::CloseBracket | T::OpenBrace | T::CloseBrace);
        assert!(kinds.len() > 32, "{} tokens", kinds.len());
        for start in 0..kinds.len() {
            let scalar = start + kinds[start..].iter().position(is_delim).unwrap_or(kinds.len() - start);
            assert_eq!(crate::lexer::next_delim_or_eof(&kinds, start), scalar, "delimiter scan from {start}");
        }
        let mut edited = src.to_vec();
        edited[40] = b'9';
        assert_eq!(simd_diff_range(src, &edited), diff(src, &edited, BYTEWISE), "diff range");
    }
}
