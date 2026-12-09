#![forbid(unsafe_code)]

//! SentencePiece normalizer: `precompiled_charsmap` Darts-clone double-array trie
//! (with strict load-time validation and safe longest-prefix matching) and whitespace
//! normalization preserving `USER_DEFINED` symbol boundaries.

use super::MusicCoCaError;

pub const MAX_CHARSMAP_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_NORMALIZED_BYTES: usize = 256 * 1024;
pub const METASPACE: char = '\u{2581}';

#[derive(Clone, Debug)]
pub(super) struct NormalizerConfig {
    pub name: String,
    pub precompiled: Option<PrecompiledCharsMap>,
    pub add_dummy_prefix: bool,
    pub remove_extra_whitespaces: bool,
    pub escape_whitespaces: bool,
    pub treat_whitespace_as_suffix: bool,
}

impl Default for NormalizerConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            precompiled: None,
            add_dummy_prefix: true,
            remove_extra_whitespaces: true,
            escape_whitespaces: true,
            treat_whitespace_as_suffix: false,
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct PrecompiledCharsMap {
    trie: Vec<u32>,
    normalized: Vec<u8>,
}

impl PrecompiledCharsMap {
    pub(super) fn parse(bytes: &[u8]) -> Result<Self, MusicCoCaError> {
        let proto = |m: String| MusicCoCaError::MalformedProtobuf(m);
        if bytes.is_empty() {
            return Err(proto("empty precompiled_charsmap".into()));
        }
        if bytes.len() > MAX_CHARSMAP_BYTES {
            return Err(proto("precompiled_charsmap exceeds size limit".into()));
        }
        let header = bytes
            .get(0..4)
            .ok_or_else(|| proto("truncated precompiled_charsmap header".into()))?;
        let trie_bytes = u32::from_le_bytes([header[0], header[1], header[2], header[3]]) as usize;
        if trie_bytes == 0 || trie_bytes % 4 != 0 {
            return Err(proto(format!("invalid precompiled_charsmap trie size {trie_bytes}")));
        }
        let trie_end = 4usize
            .checked_add(trie_bytes)
            .filter(|&e| e <= bytes.len())
            .ok_or_else(|| proto("precompiled_charsmap trie extends past buffer".into()))?;
        let trie: Vec<u32> = bytes[4..trie_end]
            .chunks_exact(4)
            .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect();
        let normalized = bytes[trie_end..].to_vec();
        // Validate every non-empty NUL-delimited replacement slice in the pool is valid UTF-8.
        if !normalized.is_empty() {
            if *normalized.last().unwrap() != 0 {
                return Err(proto("precompiled_charsmap replacement pool missing trailing NUL".into()));
            }
            for seg in normalized[..normalized.len() - 1].split(|&b| b == 0) {
                if std::str::from_utf8(seg).is_err() {
                    return Err(proto("precompiled_charsmap pool contains invalid UTF-8".into()));
                }
            }
        }
        Ok(Self { trie, normalized })
    }

    /// Longest-prefix lookup in Darts-clone double-array trie.
    /// Never discards an earlier valid prefix match when deeper bytes leave the trie!
    pub(super) fn longest_prefix<'a>(&'a self, input: &str) -> Option<(usize, &'a str)> {
        let bytes = input.as_bytes();
        let mut node_pos: usize = 0;
        let mut unit = *self.trie.first()?;
        let mut best: Option<(usize, &'a str)> = None;

        for (i, &ch) in bytes.iter().enumerate() {
            if ch == 0 {
                break;
            }
            let offset = darts_offset(unit);
            node_pos = node_pos ^ offset ^ usize::from(ch);
            let Some(&next_unit) = self.trie.get(node_pos) else {
                break;
            };
            unit = next_unit;
            if darts_label(unit) != u32::from(ch) {
                break;
            }
            if darts_has_leaf(unit) {
                let consumed = i + 1;
                if input.is_char_boundary(consumed) {
                    let leaf_pos = node_pos ^ darts_offset(unit);
                    if let Some(&leaf_unit) = self.trie.get(leaf_pos) {
                        let pool_off = (leaf_unit & 0x7FFF_FFFF) as usize;
                        if let Some(rest) = self.normalized.get(pool_off..) {
                            if let Some(nul) = rest.iter().position(|&b| b == 0) {
                                if let Ok(repl) = std::str::from_utf8(&rest[..nul]) {
                                    best = Some((consumed, repl));
                                }
                            }
                        }
                    }
                }
            }
        }
        best
    }
}

#[inline]
fn darts_has_leaf(unit: u32) -> bool {
    ((unit >> 8) & 1) != 0
}

#[inline]
fn darts_offset(unit: u32) -> usize {
    let shift = ((unit & (1 << 9)) >> 6) as u32;
    ((unit >> 10) << shift) as usize
}

#[inline]
fn darts_label(unit: u32) -> u32 {
    unit & ((1 << 31) | 0xFF)
}

impl NormalizerConfig {
    /// Normalize a plain (non-user-defined) text slice, returning a bounded string.
    pub(super) fn normalize_plain(&self, input: &str) -> Result<String, MusicCoCaError> {
        let mut mapped = String::with_capacity(input.len().min(MAX_NORMALIZED_BYTES));
        if let Some(ref map) = self.precompiled {
            let mut i = 0;
            while i < input.len() {
                let rest = &input[i..];
                if let Some((consumed, repl)) = map.longest_prefix(rest) {
                    if mapped.len().saturating_add(repl.len()) > MAX_NORMALIZED_BYTES {
                        return Err(MusicCoCaError::EvalError(
                            "SentencePiece normalized output exceeds size cap".into(),
                        ));
                    }
                    mapped.push_str(repl);
                    i += consumed;
                } else {
                    let ch = rest.chars().next().unwrap();
                    if mapped.len().saturating_add(ch.len_utf8()) > MAX_NORMALIZED_BYTES {
                        return Err(MusicCoCaError::EvalError(
                            "SentencePiece normalized output exceeds size cap".into(),
                        ));
                    }
                    mapped.push(ch);
                    i += ch.len_utf8();
                }
            }
        } else {
            let fold_case = self.name.ends_with("_cf");
            let fold_nfkc = self.name.contains("nfkc");
            for ch in input.chars() {
                let c = if fold_nfkc { basic_nfkc_char(ch) } else { ch };
                if fold_case {
                    for lc in c.to_lowercase() {
                        mapped.push(lc);
                    }
                } else {
                    mapped.push(c);
                }
                if mapped.len() > MAX_NORMALIZED_BYTES {
                    return Err(MusicCoCaError::EvalError(
                        "SentencePiece normalized output exceeds size cap".into(),
                    ));
                }
            }
        }
        Ok(mapped)
    }

    /// Collapses/escapes whitespace on a plain segment, optionally adding dummy prefix/suffix.
    pub(super) fn apply_whitespace(&self, input: &str, is_first: bool, is_last: bool) -> String {
        let mut cleaned = String::with_capacity(input.len() + 4);
        if self.remove_extra_whitespaces {
            let mut in_space = is_first;
            for ch in input.chars() {
                if is_sp_whitespace(ch) {
                    if !in_space {
                        cleaned.push(' ');
                        in_space = true;
                    }
                } else {
                    cleaned.push(ch);
                    in_space = false;
                }
            }
            if is_last && cleaned.ends_with(' ') {
                cleaned.pop();
            }
        } else {
            cleaned.push_str(input);
        }
        if cleaned.is_empty() {
            return cleaned;
        }
        let mut out = if self.escape_whitespaces {
            cleaned.replace(' ', &METASPACE.to_string())
        } else {
            cleaned
        };
        if self.add_dummy_prefix {
            let ws = if self.escape_whitespaces { METASPACE } else { ' ' };
            if self.treat_whitespace_as_suffix {
                if is_last && (!self.remove_extra_whitespaces || !out.ends_with(ws)) {
                    out.push(ws);
                }
            } else if is_first && (!self.remove_extra_whitespaces || !out.starts_with(ws)) {
                out.insert(0, ws);
            }
        }
        out
    }
}

#[inline]
fn is_sp_whitespace(ch: char) -> bool {
    matches!(ch, ' ' | '\t' | '\n' | '\r' | '\u{00A0}' | '\u{3000}')
}

fn basic_nfkc_char(ch: char) -> char {
    match ch {
        '\u{FF01}'..='\u{FF5E}' => char::from_u32(ch as u32 - 0xFEE0).unwrap_or(ch),
        '\u{3000}' | '\u{00A0}' => ' ',
        '\u{2018}' | '\u{2019}' => '\'',
        '\u{201C}' | '\u{201D}' => '"',
        '\u{2013}' | '\u{2014}' => '-',
        other => other,
    }
}
