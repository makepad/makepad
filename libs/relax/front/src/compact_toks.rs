//! Compact lossless encoding for `PackedToks` in front-end cache images (`S_TOKS_COMPACT` /
//! `P_TOKS_COMPACT`).
//!
//! Layout (aligned `u32` words so the image section maps directly as `&'static [u32]`):
//!   words[0] = total_len (exact original `PackedToks::len()`)
//!   words[1] = authored_n (prefix `[0..authored_n)` reconstructed via `lexer::lex` + patches)
//!   words[2] = edition as u32 | (flags as u32) << 16   (flags bit 0: expansion stream is LZ4-framed;
//!              bit 1: the authored prefix is a skeleton lex, `lexer::lex_skeleton_into`)
//!   words[3] = src_len (authored byte length expected by `lexer::lex`)
//!   words[4] = n_runs (count of uncompressed O(1) retained AST runs)
//!   words[5] = retained_words_len (u32 words of `PackedToks` for the retained tokens)
//!   words[6] = patches_byte_len (varint-encoded edits in `[0..authored_n)`)
//!   words[7] = exp_byte_len (stream-split delta + LZ4 expansion tokens `[authored_n..total_len)`)
//!   words[8] = n_attr_heads (count of sorted attribute leading-token text entries)
//!   words[9] = attr_str_byte_len (byte length of deduplicated attribute-head string table)
//!   words[10 .. + n_runs]                          = run_starts: [u32; n_runs] (sorted)
//!   words[.. + 2 * n_runs]                         = run_meta: [(run_len, retained_off); n_runs]
//!   words[.. + retained_words_len]                 = retained PackedToks words
//!   words[.. + n_attr_heads]                       = attr_toks: [u32; n_attr_heads] (strictly ascending)
//!   tail bytes (zero-padded to 4-byte boundary):
//!     patches[patches_byte_len]
//!     exp[exp_byte_len]
//!     attr_ids[n_attr_heads]
//!     attr_strs[attr_str_byte_len]                 = [n_strs: u8, offs: (n_strs+1)*u16 LE, utf8 pool]
//!
//! Retained AST runs (`Attr` with `lo-3..hi` for `attr_pos`, `MacCall`, `MacroRules`,
//! `FnSig::lazy_body` with `lo-1..hi+1`, token 0, final `Eof`) are answered directly from the
//! mmap in O(log runs) with zero heap allocation and zero re-lexing. Attribute head names
//! (`#[inline]`, `#[track_caller]`, `#![recursion_limit]`, ...) resolve in O(log attrs) via
//! `attr_head_text` without decompressing `FileSrc`. Full-token scans materialize through
//! `CompactTokProvider` into `PackedToks`'s bounded L1/L2 LRU cache.

use crate::ast::{Ast, ItemKind};
use crate::lexer::{Tok, TokenSink, T};
use crate::packed::{PackedToks, PackedToksBuilder, TokProvider};
use crate::parser::FileSrc;
use std::sync::Arc;

const HEADER_WORDS: usize = 10;
const FLAG_EXP_LZ4: u16 = 1;
/// The authored prefix re-lexes with `lexer::lex_skeleton_into` (its fn bodies are `T::LazyBody`
/// tokens): a deterministic function of the authored text and edition, as `lex_into` is.
pub const FLAG_SKELETON_LEX: u16 = 1 << 1;
const GAP_MERGE: u32 = 4;

fn put_varint(mut v: u32, out: &mut Vec<u8>) {
    while v >= 0x80 {
        out.push((v as u8 & 0x7f) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn get_varint(b: &mut &[u8]) -> Option<u32> {
    let mut v = 0u32;
    let mut shift = 0u32;
    for _ in 0..5 {
        let (&byte, rest) = b.split_first()?;
        *b = rest;
        if shift == 28 && byte > 0x0f {
            return None;
        }
        v |= ((byte & 0x7f) as u32) << shift;
        if byte & 0x80 == 0 {
            return Some(v);
        }
        shift += 7;
    }
    None
}

/// Collects and merges every AST-indexed token run `[lo, hi)` (in local indices starting at `tok_base`).
pub fn collect_retained_runs(ast: &Ast, tok_base: u32, total_len: usize) -> Vec<(u32, u32)> {
    let total = total_len as u32;
    if total == 0 {
        return Vec::new();
    }
    let mut runs: Vec<(u32, u32)> = Vec::new();
    let mut push_local = |lo: u32, hi: u32| {
        if hi <= tok_base {
            return;
        }
        let l = lo.saturating_sub(tok_base).min(total);
        let h = hi.saturating_sub(tok_base).min(total);
        if l < h {
            runs.push((l, h));
        }
    };
    // Token 0 (used by cache/items.rs:44) and final Eof token.
    push_local(tok_base, tok_base + 1);
    push_local(tok_base + total - 1, tok_base + total);
    for a in ast.root_attrs.iter().chain(ast.attrs.iter()) {
        if a.toks.hi > a.toks.lo {
            // Keep up to 3 tokens before `a.toks.lo` so `lint_early::attr_pos` finds `#` in O(1).
            push_local(a.toks.lo.saturating_sub(3), a.toks.hi);
        }
    }
    for m in ast.mac_calls().iter() {
        if m.toks.hi > m.toks.lo {
            push_local(m.toks.lo, m.toks.hi);
        }
    }
    for it in ast.items.iter() {
        if let ItemKind::MacroRules(r) = it.kind {
            if r.hi > r.lo {
                push_local(r.lo, r.hi);
            }
        }
    }
    for s in ast.fn_sigs.iter() {
        if let Some(r) = s.lazy_body.get() {
            // Keep `{` at `r.lo - 1` and `}` at `r.hi` for `cache/items.rs` and `parse_part`.
            push_local(r.lo.saturating_sub(1), r.hi.saturating_add(1));
        }
    }
    if runs.is_empty() {
        return runs;
    }
    runs.sort_unstable();
    let mut merged: Vec<(u32, u32)> = Vec::with_capacity(runs.len());
    for (lo, hi) in runs {
        if let Some(last) = merged.last_mut() {
            if lo <= last.1.saturating_add(GAP_MERGE) {
                if hi > last.1 {
                    last.1 = hi;
                }
                continue;
            }
        }
        merged.push((lo, hi));
    }
    merged
}

fn encode_exp_stream(toks: &PackedToks, start: usize) -> (Vec<u8>, bool) {
    let n_exp = toks.len().saturating_sub(start);
    if n_exp == 0 {
        return (Vec::new(), false);
    }
    let mut kinds = Vec::with_capacity(n_exp);
    let mut lens = Vec::with_capacity(n_exp);
    let mut gaps = Vec::with_capacity(n_exp);
    let mut esc: Vec<u32> = Vec::new();
    let mut prev_hi = 0u32;
    for i in start..toks.len() {
        let t = toks.at(i);
        let diff = (t.lo as i64) - (prev_hi as i64);
        let len = (t.hi as i64) - (t.lo as i64);
        if (-128..=127).contains(&diff) && (0..=255).contains(&len) {
            kinds.push(t.kind as u8);
            lens.push(len as u8);
            gaps.push((diff as i8) as u8);
        } else {
            kinds.push((t.kind as u8) | 0x80);
            lens.push(0);
            gaps.push(0);
            esc.push(t.lo);
            esc.push(t.hi);
        }
        prev_hi = t.hi;
    }
    let n_esc = (esc.len() / 2) as u32;
    let mut raw = Vec::with_capacity(4 + 3 * n_exp + esc.len() * 4);
    raw.extend_from_slice(&n_esc.to_le_bytes());
    raw.extend_from_slice(&kinds);
    raw.extend_from_slice(&lens);
    raw.extend_from_slice(&gaps);
    for w in esc {
        raw.extend_from_slice(&w.to_le_bytes());
    }
    if raw.len() >= 128 {
        let compressed = if raw.len() >= 4096 {
            crate::lz4::compress_framed_hc(&raw)
        } else {
            crate::lz4::compress_framed(&raw)
        };
        if compressed.len() + 16 < raw.len() {
            return (compressed, true);
        }
    }
    (raw, false)
}

fn decode_exp_stream_into(bytes: &[u8], n_exp: usize, lz4: bool, out: &mut impl TokenSink) -> Option<()> {
    if n_exp == 0 {
        return bytes.is_empty().then_some(());
    }
    let max_raw = 4usize.checked_add(n_exp.checked_mul(11)?)?;
    let owned;
    let raw: &[u8] = if lz4 {
        owned = crate::lz4::decompress_framed(bytes, max_raw)?;
        &owned
    } else {
        bytes
    };
    if raw.len() < 4 {
        return None;
    }
    let n_esc = u32::from_le_bytes(raw[..4].try_into().ok()?) as usize;
    let streams_end = 4usize.checked_add(n_exp.checked_mul(3)?)?;
    let expected = streams_end.checked_add(n_esc.checked_mul(8)?)?;
    if raw.len() != expected {
        return None;
    }
    let kinds = &raw[4..4 + n_exp];
    let lens = &raw[4 + n_exp..4 + 2 * n_exp];
    let gaps = &raw[4 + 2 * n_exp..streams_end];
    let esc = &raw[streams_end..];
    let mut ei = 0usize;
    let mut prev_hi = 0u32;
    for i in 0..n_exp {
        let kb = kinds[i];
        let kind_u8 = kb & 0x7f;
        if kind_u8 > T::LazyBody as u8 {
            return None;
        }
        let kind: T = unsafe { std::mem::transmute::<u8, T>(kind_u8) };
        let (lo, hi) = if kb & 0x80 == 0 {
            let diff = gaps[i] as i8 as i64;
            let lo = (prev_hi as i64).wrapping_add(diff) as u32;
            let hi = lo.wrapping_add(lens[i] as u32);
            (lo, hi)
        } else {
            if ei >= n_esc {
                return None;
            }
            let off = ei * 8;
            let lo = u32::from_le_bytes(esc[off..off + 4].try_into().ok()?);
            let hi = u32::from_le_bytes(esc[off + 4..off + 8].try_into().ok()?);
            ei += 1;
            (lo, hi)
        };
        prev_hi = hi;
        out.push(kind, lo, hi);
    }
    (ei == n_esc).then_some(())
}

/// Encodes `toks` compactly into aligned `u32` words.
/// Pass `authored = Some((authored_src, edition))` for a main non-`token_input` file; pass `None`
/// for `token_input` files or `FilePart`s (all tokens go through stream-split delta + LZ4).
/// Pass `attr_src = Some(full_src)` for main files so attribute head tokens resolve without
/// decompressing `FileSrc`.
pub fn encode_compact(
    toks: &PackedToks,
    ast: &Ast,
    tok_base: u32,
    authored: Option<(&[u8], u16)>,
    authored_patches: Option<(u32, &[(u32, Tok)], u16, u32)>,
    attr_src: Option<&[u8]>,
) -> Vec<u32> {
    encode_compact_lexed(toks, ast, tok_base, authored, authored_patches, attr_src, false)
}

/// `encode_compact` for a file whose authored tokens are a skeleton lex (`skeleton`: its
/// `ParsedFile::skeleton_lex`): the image re-lexes them with `lex_skeleton_into`.
pub fn encode_compact_lexed(
    toks: &PackedToks,
    ast: &Ast,
    tok_base: u32,
    authored: Option<(&[u8], u16)>,
    authored_patches: Option<(u32, &[(u32, Tok)], u16, u32)>,
    attr_src: Option<&[u8]>,
    skeleton: bool,
) -> Vec<u32> {
    let total_len = toks.len();
    // 1. Collect retained O(1) runs and pack their tokens.
    let runs = collect_retained_runs(ast, tok_base, total_len);
    let total_retained: usize = runs.iter().map(|&(l, h)| (h - l) as usize).sum();
    let mut retained_toks = Vec::with_capacity(total_retained);
    let mut run_starts = Vec::with_capacity(runs.len());
    let mut run_meta = Vec::with_capacity(runs.len() * 2);
    for (lo, hi) in runs {
        let off = retained_toks.len() as u32;
        for i in lo as usize..hi as usize {
            retained_toks.push(toks.at(i));
        }
        run_starts.push(lo);
        run_meta.push(hi - lo);
        run_meta.push(off);
    }
    let retained_packed = PackedToks::encode(&retained_toks);
    let retained_words = retained_packed.words();

    // 1b. Collect sorted deduplicated attribute head strings for zero-decompression `tok_text`.
    let mut attr_toks: Vec<u32> = Vec::new();
    let mut attr_ids: Vec<u8> = Vec::new();
    let mut attr_strs: Vec<u8> = Vec::new();
    if let Some(full_src) = attr_src {
        let mut pairs: Vec<(u32, &str)> = Vec::new();
        for a in ast.root_attrs.iter().chain(ast.attrs.iter()) {
            if a.toks.hi > a.toks.lo && a.toks.lo >= tok_base {
                let local = (a.toks.lo - tok_base) as usize;
                if local < total_len {
                    let t = toks.at(local);
                    if let Some(s) = full_src
                        .get(t.lo as usize..t.hi as usize)
                        .and_then(|b| std::str::from_utf8(b).ok())
                    {
                        pairs.push((local as u32, s));
                    }
                }
            }
        }
        pairs.sort_unstable_by_key(|&(idx, _)| idx);
        pairs.dedup_by_key(|p| p.0);
        if !pairs.is_empty() {
            let mut str_list: Vec<&str> = Vec::new();
            let mut pool_len = 0usize;
            for (idx, s) in pairs {
                let id = if let Some(pos) = str_list.iter().position(|&x| x == s) {
                    Some(pos)
                } else if str_list.len() < 255 && pool_len + s.len() <= u16::MAX as usize {
                    let pos = str_list.len();
                    str_list.push(s);
                    pool_len += s.len();
                    Some(pos)
                } else {
                    None
                };
                if let Some(id) = id {
                    attr_toks.push(idx);
                    attr_ids.push(id as u8);
                }
            }
            if !attr_toks.is_empty() {
                attr_strs.reserve(1 + (str_list.len() + 1) * 2 + pool_len);
                attr_strs.push(str_list.len() as u8);
                let mut off = 0u16;
                attr_strs.extend_from_slice(&off.to_le_bytes());
                for s in &str_list {
                    off += s.len() as u16;
                    attr_strs.extend_from_slice(&off.to_le_bytes());
                }
                for s in &str_list {
                    attr_strs.extend_from_slice(s.as_bytes());
                }
            }
        }
    }

    // A cold parse already folded its edit log. Restored files can reconstruct it by comparison.
    let mut fallback = Vec::new();
    let mut edition = 2021;
    let mut src_len = 0;
    let prefix = authored_patches.or_else(|| {
        let (src, ed) = authored?;
        edition = ed;
        src_len = src.len() as u32;
        let mut lexed = Vec::with_capacity(src.len() / 4);
        if skeleton {
            crate::lexer::lex_skeleton_into(src, ed, &mut lexed, None).ok()?;
        } else {
            crate::lexer::lex(src, ed, &mut lexed).ok()?;
        }
        if lexed.len() > total_len { return None; }
        let limit = (lexed.len() / 6).max(32);
        for (i, &original) in lexed.iter().enumerate() {
            let actual = toks.at(i);
            if actual != original {
                fallback.push((i as u32, actual));
                if fallback.len() > limit { return None; }
            }
        }
        Some((lexed.len() as u32, fallback.as_slice(), ed, src.len() as u32))
    });
    let mut authored_n = 0;
    let mut patches = Vec::new();
    if let Some((n, diffs, ed, len)) = prefix {
        edition = ed;
        src_len = len;
        if n as usize <= total_len && diffs.len() <= (n as usize / 6).max(32) {
            authored_n = n;
            put_varint(diffs.len() as u32, &mut patches);
            let mut prev = 0;
            for &(idx, t) in diffs {
                put_varint(idx - prev, &mut patches);
                prev = idx;
                patches.push(t.kind as u8);
                put_varint(t.lo, &mut patches);
                put_varint(t.hi.wrapping_sub(t.lo), &mut patches);
            }
        }
    }

    // 3. Stream-split delta + LZ4 for `[authored_n..total_len)`.
    let (exp_bytes, exp_lz4) = encode_exp_stream(toks, authored_n as usize);
    let flags: u16 = if exp_lz4 { FLAG_EXP_LZ4 } else { 0 } | if skeleton && authored_n > 0 { FLAG_SKELETON_LEX } else { 0 };

    // 4. Assemble aligned u32 payload.
    let tail_bytes = patches.len() + exp_bytes.len() + attr_ids.len() + attr_strs.len();
    let tail_words = tail_bytes.div_ceil(4);
    let total_words =
        HEADER_WORDS + run_starts.len() + run_meta.len() + retained_words.len() + attr_toks.len() + tail_words;
    let mut out = Vec::with_capacity(total_words);
    out.push(total_len as u32);
    out.push(authored_n);
    out.push((edition as u32) | ((flags as u32) << 16));
    out.push(src_len);
    out.push(run_starts.len() as u32);
    out.push(retained_words.len() as u32);
    out.push(patches.len() as u32);
    out.push(exp_bytes.len() as u32);
    out.push(attr_toks.len() as u32);
    out.push(attr_strs.len() as u32);
    out.extend_from_slice(&run_starts);
    out.extend_from_slice(&run_meta);
    out.extend_from_slice(retained_words);
    out.extend_from_slice(&attr_toks);
    if tail_words > 0 {
        let mut tail = vec![0u8; tail_words * 4];
        let mut at = 0usize;
        tail[at..at + patches.len()].copy_from_slice(&patches);
        at += patches.len();
        tail[at..at + exp_bytes.len()].copy_from_slice(&exp_bytes);
        at += exp_bytes.len();
        tail[at..at + attr_ids.len()].copy_from_slice(&attr_ids);
        at += attr_ids.len();
        tail[at..at + attr_strs.len()].copy_from_slice(&attr_strs);
        for chunk in tail.chunks_exact(4) {
            out.push(u32::from_le_bytes(chunk.try_into().unwrap()));
        }
    }
    out
}

struct CompactTokProvider {
    raw_words: &'static [u32],
    total_len: usize,
    authored_n: usize,
    edition: u16,
    src_len: usize,
    exp_lz4: bool,
    /// FLAG_SKELETON_LEX: the authored prefix is `lex_skeleton_into`'s
    skeleton: bool,
    patches: &'static [u8],
    exp: &'static [u8],
    attr_toks: &'static [u32],
    attr_ids: &'static [u8],
    attr_str_offs: &'static [u8],
    attr_str_pool: &'static [u8],
    attr_text: std::sync::OnceLock<Option<&'static str>>,
    src: Option<FileSrc>,
}

/// Patch indices are delta-coded from the previous patch, including zero deltas.
fn read_patch(cursor: &mut &[u8], prev_idx: u32) -> Option<(u32, Tok)> {
    let idx = prev_idx.checked_add(get_varint(cursor)?)?;
    let (&byte, rest) = cursor.split_first()?;
    if byte > T::LazyBody as u8 { return None; }
    // T is repr(u8) with contiguous discriminants through LazyBody.
    let kind = unsafe { std::mem::transmute::<u8, T>(byte) };
    *cursor = rest;
    let lo = get_varint(cursor)?;
    let hi = lo.wrapping_add(get_varint(cursor)?);
    Some((idx, Tok { kind, lo, hi }))
}

struct PatchedSink<'a> {
    builder: &'a mut PackedToksBuilder,
    next_idx: u32,
    patch_rem: usize,
    next_patch: Option<(u32, Tok)>,
    cursor: &'a [u8],
}

impl<'a> PatchedSink<'a> {
    fn new(builder: &'a mut PackedToksBuilder, mut cursor: &'a [u8]) -> Self {
        let patch_rem = get_varint(&mut cursor).expect("validated patch count") as usize;
        let mut sink = Self { builder, next_idx: 0, patch_rem, next_patch: None, cursor };
        sink.advance_patch(0);
        sink
    }

    fn advance_patch(&mut self, prev_idx: u32) {
        self.next_patch = if self.patch_rem == 0 {
            None
        } else {
            self.patch_rem -= 1;
            Some(read_patch(&mut self.cursor, prev_idx).expect("validated patch"))
        };
    }
}

impl TokenSink for PatchedSink<'_> {
    #[inline]
    fn push(&mut self, kind: T, lo: u32, hi: u32) {
        let mut token = Tok { kind, lo, hi };
        while let Some((idx, replacement)) = self.next_patch {
            if idx != self.next_idx { break; }
            token = replacement;
            self.advance_patch(idx);
        }
        self.builder.push(token.kind, token.lo, token.hi);
        self.next_idx += 1;
    }
}

impl TokProvider for CompactTokProvider {
    fn materialize(&self) -> PackedToks {
        let mut builder = PackedToksBuilder::with_capacity(self.total_len);
        if self.authored_n > 0 {
            let src = self.src.as_ref().expect("compact authored tokens require FileSrc");
            let mut sink = PatchedSink::new(&mut builder, self.patches);
            src.with_authored(self.src_len, |authored| {
                if self.skeleton {
                    crate::lexer::lex_skeleton_into(authored, self.edition, &mut sink, None).expect("validated authored source lexes");
                } else {
                    crate::lexer::lex_into(authored, self.edition, &mut sink).expect("validated authored source lexes");
                }
            });
            assert_eq!(sink.next_idx as usize, self.authored_n, "compact authored token count mismatch");
            assert!(sink.next_patch.is_none(), "compact patch exceeds authored prefix");
        }
        let n_exp = self.total_len - self.authored_n;
        decode_exp_stream_into(self.exp, n_exp, self.exp_lz4, &mut builder).expect("validated compact expansion tokens");
        builder.finish()
    }

    fn raw_words(&self) -> &[u32] {
        self.raw_words
    }

    fn attr_head_text(&self, tok_idx: u32) -> Option<&'static str> {
        let pos = self.attr_toks.binary_search(&tok_idx).ok()?;
        let id = *self.attr_ids.get(pos)? as usize;
        let o = id * 2;
        let lo = u16::from_le_bytes([*self.attr_str_offs.get(o)?, *self.attr_str_offs.get(o + 1)?]) as usize;
        let hi = u16::from_le_bytes([*self.attr_str_offs.get(o + 2)?, *self.attr_str_offs.get(o + 3)?]) as usize;
        self.attr_text.get_or_init(|| std::str::from_utf8(self.attr_str_pool).ok()).as_ref()?.get(lo..hi)
    }
}

/// A parsed file's tokens. Directory restoration only needs their count. The
/// first token query opens the packed view (including the compact run index)
/// once, using the same checked constructors as a certified restore.
pub enum FileToks {
    Ready(PackedToks),
    Mapped(Box<DeferredToks>),
}

pub struct DeferredToks {
    words: &'static [u32],
    compact: bool,
    len: usize,
    src: FileSrc,
    src_len: u32,
    opened: std::sync::OnceLock<PackedToks>,
}

impl From<PackedToks> for FileToks {
    fn from(toks: PackedToks) -> Self { Self::Ready(toks) }
}

impl Default for FileToks {
    fn default() -> Self { Self::Ready(PackedToks::default()) }
}

impl FileToks {
    pub fn mapped_from_dir(words: &'static [u32], compact: bool, len: u32, src: FileSrc, src_len: u32) -> Self {
        Self::Mapped(Box::new(DeferredToks { words, compact, len: len as usize, src, src_len, opened: Default::default() }))
    }
    pub fn len(&self) -> usize {
        match self { Self::Ready(t) => t.len(), Self::Mapped(_) => (**self).len() }
    }
    pub fn is_empty(&self) -> bool { self.len() == 0 }
    pub fn is_mapped(&self) -> bool {
        match self { Self::Ready(t) => t.is_mapped(), Self::Mapped(_) => true }
    }
    pub fn heap_bytes(&self) -> usize {
        match self { Self::Ready(t) => t.heap_bytes(), Self::Mapped(_) => 0 }
    }
    pub fn is_sparse(&self) -> bool {
        match self { Self::Ready(t) => t.is_sparse(), Self::Mapped(t) => t.compact }
    }
    pub fn words(&self) -> &[u32] {
        match self { Self::Ready(t) => t.words(), Self::Mapped(t) => t.words }
    }
}

impl crate::parser::lazy_bodies::TokSeq for FileToks {
    fn len(&self) -> usize { self.len() }
    fn at(&self, i: usize) -> Tok { (**self).at(i) }
    fn get(&self, i: usize) -> Option<Tok> { (**self).get(i) }
    fn slice(&self, lo: usize, hi: usize) -> Option<std::borrow::Cow<'_, [Tok]>> {
        (**self).slice(lo, hi)
    }
}

impl std::ops::Deref for FileToks {
    type Target = PackedToks;
    fn deref(&self) -> &PackedToks {
        match self {
            Self::Ready(t) => t,
            Self::Mapped(t) => t.opened.get_or_init(|| {
                if t.compact {
                    map_words(t.words, Some(t.src.clone()), Some(t.src_len), false, false)
                } else {
                    PackedToks::mapped(t.words)
                }.filter(|tokens| tokens.len() == t.len).unwrap_or_default()
            }),
        }
    }
}

/// Whether an `S_TOKS_COMPACT` section's authored tokens are a skeleton lex (FLAG_SKELETON_LEX).
pub fn compact_is_skeleton(words: &[u32]) -> bool {
    words.get(2).is_some_and(|w| ((w >> 16) as u16) & FLAG_SKELETON_LEX != 0)
}

/// Validates and maps an `S_TOKS_COMPACT` / `P_TOKS_COMPACT` section into a zero-heap
/// `PackedToks::sparse`. Pass `src = Some(pf.src.clone())` for main files (`None` for parts).
pub fn mapped_compact(
    words: &'static [u32],
    src: Option<FileSrc>,
    expected_src_len: Option<u32>,
    certified: bool,
) -> Option<PackedToks> {
    map_words(words, src, expected_src_len, certified, false)
}

fn map_words(
    words: &'static [u32],
    src: Option<FileSrc>,
    expected_src_len: Option<u32>,
    certified: bool,
    dir_validated: bool,
) -> Option<PackedToks> {
    if words.len() < HEADER_WORDS {
        return None;
    }
    let total_len = words[0] as usize;
    let authored_n = words[1] as usize;
    let ed_flags = words[2];
    let edition = (ed_flags & 0xffff) as u16;
    let flags = (ed_flags >> 16) as u16;
    if flags & !(FLAG_EXP_LZ4 | FLAG_SKELETON_LEX) != 0 {
        return None;
    }
    let src_len = words[3] as usize;
    let n_runs = words[4] as usize;
    let ret_wlen = words[5] as usize;
    let patches_blen = words[6] as usize;
    let exp_blen = words[7] as usize;
    let n_attr_heads = words[8] as usize;
    let attr_str_blen = words[9] as usize;
    if authored_n > total_len {
        return None;
    }
    if authored_n > 0 {
        if src.is_none() {
            return None;
        }
        if let Some(exp_sl) = expected_src_len {
            if src_len != exp_sl as usize {
                return None;
            }
        }
    }
    let runs_end = HEADER_WORDS.checked_add(n_runs)?;
    let meta_end = runs_end.checked_add(n_runs.checked_mul(2)?)?;
    let ret_end = meta_end.checked_add(ret_wlen)?;
    let attr_toks_end = ret_end.checked_add(n_attr_heads)?;
    let tail_blen = patches_blen
        .checked_add(exp_blen)?
        .checked_add(n_attr_heads)?
        .checked_add(attr_str_blen)?;
    let tail_wlen = tail_blen.div_ceil(4);
    if words.len() != attr_toks_end.checked_add(tail_wlen)? {
        return None;
    }
    let run_starts = &words[HEADER_WORDS..runs_end];
    let run_meta = &words[runs_end..meta_end];
    let retained = PackedToks::mapped(&words[meta_end..ret_end])?;
    let attr_toks = &words[ret_end..attr_toks_end];
    let tail_slice: &'static [u8] = if tail_wlen == 0 {
        &[]
    } else {
        unsafe { std::slice::from_raw_parts(words[attr_toks_end..].as_ptr() as *const u8, tail_wlen * 4) }
    };
    let mut at = 0usize;
    let patches = &tail_slice[at..at + patches_blen];
    at += patches_blen;
    let exp = &tail_slice[at..at + exp_blen];
    at += exp_blen;
    let attr_ids = &tail_slice[at..at + n_attr_heads];
    at += n_attr_heads;
    let attr_strs = &tail_slice[at..at + attr_str_blen];

    let attr_text = std::sync::OnceLock::new();
    let (attr_str_offs, attr_str_pool): (&'static [u8], &'static [u8]) = if n_attr_heads == 0 {
        if attr_str_blen != 0 {
            return None;
        }
        (&[], &[])
    } else {
        let n_strs = *attr_strs.first()? as usize;
        if n_strs == 0 {
            return None;
        }
        let offs_len = (n_strs + 1) * 2;
        if attr_strs.len() < 1 + offs_len {
            return None;
        }
        let offs = &attr_strs[1..1 + offs_len];
        let pool_bytes = &attr_strs[1 + offs_len..];
        if !dir_validated {
            attr_text.set(Some(std::str::from_utf8(pool_bytes).ok()?)).ok()?;
        }
        if !certified {
            let pool = attr_text.get()?.as_ref()?;
            if !attr_toks.windows(2).all(|w| w[0] < w[1]) {
                return None;
            }
            if !attr_ids.iter().all(|&id| (id as usize) < n_strs) {
                return None;
            }
            let mut prev = 0usize;
            for k in 0..=n_strs {
                let off = u16::from_le_bytes([offs[k * 2], offs[k * 2 + 1]]) as usize;
                if (k == 0 && off != 0) || off < prev || off > pool.len() || !pool.is_char_boundary(off) {
                    return None;
                }
                prev = off;
            }
            if prev != pool.len() {
                return None;
            }
        }
        (offs, pool_bytes)
    };

    // Validate patches structure (tiny, typically 0..20 entries) when !certified.
    if authored_n > 0 && !certified {
        let mut r = patches;
        let count = get_varint(&mut r)? as usize;
        let mut idx = 0u32;
        for _ in 0..count {
            (idx, _) = read_patch(&mut r, idx)?;
            if idx as usize >= authored_n { return None; }
        }
        if !r.is_empty() {
            return None;
        }
    }
    // Validate expansion stream header/frame bounds.
    let exp_lz4 = flags & FLAG_EXP_LZ4 != 0;
    if !dir_validated {
        check_expansion(exp, total_len - authored_n, exp_lz4, certified)?;
    }

    let provider = Arc::new(CompactTokProvider {
        raw_words: words,
        total_len,
        authored_n,
        edition,
        src_len,
        exp_lz4,
        skeleton: flags & FLAG_SKELETON_LEX != 0,
        patches,
        exp,
        attr_toks,
        attr_ids,
        attr_str_offs,
        attr_str_pool,
        attr_text,
        src,
    });
    PackedToks::sparse(total_len, run_starts, run_meta, retained, provider)
}

fn check_expansion(exp: &[u8], n_exp: usize, exp_lz4: bool, certified: bool) -> Option<()> {
    if n_exp == 0 {
        if !exp.is_empty() {
            return None;
        }
    } else if exp_lz4 {
        let max_raw = 4usize.checked_add(n_exp.checked_mul(11)?)?;
        if certified {
            crate::lz4::framed_len(exp, max_raw)?;
        } else {
            crate::lz4::validated_len(exp, max_raw)?;
        }
    } else {
        if exp.len() < 4 {
            return None;
        }
        let n_esc = u32::from_le_bytes(exp[..4].try_into().ok()?) as usize;
        let expected = 4usize.checked_add(n_exp.checked_mul(3)?)?.checked_add(n_esc.checked_mul(8)?)?;
        if exp.len() != expected {
            return None;
        }
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_deferred_token_sections_are_empty() {
        for (compact, words) in [(true, &[0][..]), (false, &[1][..]), (false, &[0, 0][..])] {
            let file = FileToks::mapped_from_dir(words, compact, 1, FileSrc::mapped(b""), 0);
            assert_eq!(file.len(), 0, "len() must agree with opened view before first access");
            assert!(file.get(0).is_none());
            assert!(file.is_empty(), "a rejected token header must leave an empty view");
        }
    }

    #[test]
    fn compact_tok_provider_streaming_materialize_matches_legacy() {
        let src = b"a + b";
        let mut authored = Vec::new();
        crate::lexer::lex(src, 2021, &mut authored).unwrap();
        let last = authored.len() as u32 - 1;
        for (indices, n_exp) in [(&[][..], 0), (&[0, 1, 1, last][..], 256)] {
            let mut toks = authored.clone();
            let mut patches = Vec::new();
            put_varint(indices.len() as u32, &mut patches);
            let mut prev_idx = 0;
            for (i, &idx) in indices.iter().enumerate() {
                let t = Tok { kind: T::Interp, lo: 70000 + i as u32, hi: i as u32 };
                toks[idx as usize] = t;
                put_varint(idx - prev_idx, &mut patches);
                patches.push(t.kind as u8);
                put_varint(t.lo, &mut patches);
                put_varint(t.hi.wrapping_sub(t.lo), &mut patches);
                prev_idx = idx;
            }
            for i in 0..n_exp {
                toks.push(Tok { kind: T::Ident, lo: i, hi: i + 1 });
            }
            let expected = PackedToks::encode(&toks);
            let (exp, exp_lz4) = encode_exp_stream(&expected, authored.len());
            assert_eq!(exp_lz4, n_exp > 0, "exercise the framed expansion decoder");
            let provider = CompactTokProvider {
                raw_words: &[], total_len: toks.len(), authored_n: authored.len(),
                edition: 2021, src_len: src.len(), src: Some(FileSrc::mapped(src)),
                patches: patches.leak(), exp: exp.leak(), exp_lz4, skeleton: false,
                attr_toks: &[0], attr_ids: &[0], attr_str_offs: &[0, 0, 1, 0], attr_str_pool: &[0xff], attr_text: Default::default(),
            };
            assert_eq!(provider.attr_head_text(0), None, "invalid mapped UTF-8 has no attribute text");
            assert_eq!(provider.materialize().words(), expected.words(), "patch indices {indices:?}");
        }
    }

    #[test]
    fn compact_toks_patch_log_matches_relex_roundtrip() {
        let sess = &Arc::new(crate::Session::default());
        let cfg = crate::cfg::CfgSet::host(sess, &[]);
        let path = "compact_test.rs";
        let src = br#"
#![allow(unused)]
macro_rules! make_fn {
    ($name:ident, $v:expr) => {
        #[inline]
        pub fn $name<T: Into<Vec<Option<u32>>>>(x: T) -> bool {
            let a = true && false;
            let b = 1u32 >= 0;
            a || b || x.into().len() == $v
        }
    };
}
#[r#repr(r#C)]
pub struct Pair<A, B>(pub A, pub B);
make_fn!(alpha, 1);
make_fn!(beta, 2);
pub fn lazy_target(x: u32) -> u32 {
    let v: Vec<Option<u32>> = Vec::new();
    if x >= 1 && !v.is_empty() { x + 1 } else { x }
}
"#;
        for lazy in [false, true] {
            let ctx = std::rc::Rc::new(crate::builtins::FileCtx::new("test", path, "test", &cfg));
            let table = Arc::new(crate::macros::MacroTable::default());
            let (pf, _) = crate::parser::parse_owned_ctx(
                sess,
                src.to_vec(),
                None,
                2021,
                Some(crate::macros::MacroScope::new(table)),
                "test",
                Some(ctx),
                lazy,
            )
            .unwrap();
            let authored = &pf.src[..pf.src_len as usize];
            let compact_words = encode_compact(&pf.toks, &pf.ast, 0, Some((authored, pf.edition)), None, Some(&pf.src[..]));
            let patches = Some((pf.authored_n, pf.authored_patches.as_ref(), pf.edition, pf.src_len));
            assert_eq!(compact_words, encode_compact(&pf.toks, &pf.ast, 0, None, patches, Some(&pf.src[..])));
            let leaked: &'static [u32] = Box::leak(compact_words.into_boxed_slice());
            let frame: &'static [u8] = Box::leak(crate::lz4::compress_framed(&pf.src).into_boxed_slice());
            let deferred_src = FileSrc::lz4(frame, pf.src_len as usize, pf.src.len(), None);
            let restored = mapped_compact(leaked, Some(deferred_src.clone()), Some(pf.src_len), false).unwrap();
            assert!(restored.is_mapped() && restored.is_sparse() && restored.heap_bytes() == 0);
            assert_eq!(restored.len(), pf.toks.len());
            // Attribute head names resolve without materializing deferred FileSrc!
            for a in pf.ast.root_attrs.iter().chain(pf.ast.attrs.iter()) {
                if a.toks.hi > a.toks.lo {
                    assert_eq!(restored.attr_head_text(a.toks.lo as usize), Some(pf.tok_text(a.toks.lo)));
                }
            }
            assert!(!deferred_src.is_materialized(), "attr_head_text must not materialize deferred FileSrc");
            // Retained ranges (attrs, macro_rules, lazy_body) match bit-for-bit.
            for a in pf.ast.root_attrs.iter().chain(pf.ast.attrs.iter()) {
                for i in a.toks.lo.saturating_sub(3)..a.toks.hi {
                    assert_eq!(restored.at(i as usize), pf.toks.at(i as usize));
                }
            }
            for s in pf.ast.fn_sigs.iter() {
                if let Some(r) = s.lazy_body.get() {
                    for i in r.lo.saturating_sub(1)..=r.hi {
                        assert_eq!(restored.at(i as usize), pf.toks.at(i as usize));
                    }
                }
            }
            // Full token stream (including break_and_eat `>>`/`>=`/`&&`, unraw_attr `r#repr`, and macro expansions) is 100% bit-exact!
            assert!(restored.same_tokens(&pf.toks));
            assert_eq!(restored.to_vec(), pf.toks.to_vec());
            // Certified open path also matches.
            let certified = mapped_compact(leaked, Some(pf.src.clone()), Some(pf.src_len), true).unwrap();
            assert!(certified.same_tokens(&pf.toks));
        }

        // Also test `authored = None` (e.g. token_input / FilePart stream-split LZ4 path) with escaped tokens.
        let mut tricky = Vec::new();
        for i in 0..400u32 {
            tricky.push(Tok { kind: T::Ident, lo: i * 10, hi: i * 10 + 4 });
            if i % 50 == 0 {
                tricky.push(Tok { kind: T::Str, lo: i * 10 + 5, hi: i * 10 + 400 }); // len > 255
                tricky.push(Tok { kind: T::Ident, lo: 5, hi: 8 }); // backward jump
            }
        }
        let packed = PackedToks::encode(&tricky);
        let compact = encode_compact(&packed, &Ast::default(), 0, None, None, None);
        let leaked: &'static [u32] = Box::leak(compact.into_boxed_slice());
        let restored = mapped_compact(leaked, None, None, false).unwrap();
        assert_eq!(restored.to_vec(), tricky);
        assert!(restored.same_tokens(&packed));
    }
}
