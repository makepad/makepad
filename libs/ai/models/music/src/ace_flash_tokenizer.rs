//! Qwen3.5 byte-level BPE for ACE Music V1 Flash. The language model and the
//! DiT's text encoders share the text vocabulary and its control tokens; the
//! language model adds 32,768 music tokens, `<|00000|>` to `<|32767|>`, after
//! them. Those are matched by their digits, not searched for.
//!
//! Text is taken as already NFC, as the other tokenizers here do: there are
//! no Unicode composition tables in the tree.

use crate::{DiffusionError, Result};
use makepad_ai_common::json::Json;
use makepad_ai_h3::h3_tokenizer::gpt2_byte_to_unicode;
use std::collections::HashMap;
use std::path::Path;

pub const LM_VOCAB: usize = 280_845;
/// Rows of the text encoders' embedding tables, padding included.
pub const DIT_VOCAB: usize = 248_320;
pub const ENDOFTEXT: u32 = 248_044;
pub const IM_START: u32 = 248_045;
pub const IM_END: u32 = 248_046;
pub const THINK: u32 = 248_068;
pub const THINK_END: u32 = 248_069;
pub const MUSIC_FIRST: u32 = 248_077;
pub const MUSIC_CODES: u32 = 32_768;
pub const MUSIC_LAST: u32 = MUSIC_FIRST + MUSIC_CODES - 1;

/// The music code of a language model token.
pub fn music_code(token: u32) -> Option<u32> {
    (MUSIC_FIRST..=MUSIC_LAST).contains(&token).then(|| token - MUSIC_FIRST)
}

pub struct FlashTokenizer {
    /// Raw bytes of every ordinary piece.
    pieces: HashMap<Vec<u8>, u32>,
    bytes: Vec<Vec<u8>>,
    /// Pair of ids to (rank, merged id).
    merges: HashMap<(u32, u32), (u32, u32)>,
    byte_ids: [u32; 256],
    /// Control tokens, longest first. Music tokens are not in it.
    added: Vec<(String, u32)>,
    music: bool,
    /// Whether the pattern keeps `\p{M}` inside words (Qwen3.5, not Qwen2).
    marks: bool,
}

fn bad(message: impl std::fmt::Display) -> DiffusionError {
    DiffusionError::model(format!("flash tokenizer: {message}"))
}

impl FlashTokenizer {
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let text = std::fs::read_to_string(path).map_err(|e| DiffusionError::io(path, e.to_string()))?;
        let root = Json::parse(&text).map_err(|e| DiffusionError::json(path, e))?;
        let tokenizer = Self::from_json(&root)?;
        for (piece, id) in [("<|endoftext|>", ENDOFTEXT), ("<|im_start|>", IM_START), ("<|im_end|>", IM_END),
            ("<think>", THINK), ("</think>", THINK_END)] {
            if tokenizer.token_id(piece) != Some(id) {
                return Err(bad(format!("{piece} is {:?}, expected {id}", tokenizer.token_id(piece))));
            }
        }
        Ok(tokenizer)
    }

    fn from_json(root: &Json) -> Result<Self> {
        let mut pattern = None;
        find_regex(root.get("pre_tokenizer"), &mut pattern);
        let pattern = pattern.ok_or_else(|| bad("no split pattern"))?;
        // Qwen2 and Qwen3.5 differ only in where marks go. Any other pattern
        // would tokenize differently without a sign of it.
        if !pattern.contains("(?i:'s|'t|'re|'ve|'m|'ll|'d)") || !pattern.contains("|\\p{N}|") {
            return Err(bad(format!("unknown split pattern {pattern}")));
        }
        let model = root.get("model").ok_or_else(|| bad("no model"))?;
        let vocab = model.get("vocab").and_then(Json::as_obj).ok_or_else(|| bad("no vocab"))?;
        let unmap: HashMap<char, u8> = gpt2_byte_to_unicode().iter().enumerate().map(|(b, &c)| (c, b as u8)).collect();
        let raw = |piece: &str| -> Result<Vec<u8>> {
            piece.chars().map(|c| unmap.get(&c).copied().ok_or_else(|| bad(format!("{piece:?} is not byte-level")))).collect()
        };
        let mut pieces = HashMap::with_capacity(vocab.len());
        let mut bytes = Vec::new();
        for (piece, id) in vocab {
            let id = id.as_u32().filter(|&id| (id as usize) < LM_VOCAB).ok_or_else(|| bad(format!("bad id for {piece:?}")))?;
            let piece = raw(piece)?;
            if bytes.len() <= id as usize { bytes.resize(id as usize + 1, Vec::new()); }
            bytes[id as usize] = piece.clone();
            pieces.insert(piece, id);
        }
        let rules = model.get("merges").and_then(Json::as_arr).ok_or_else(|| bad("no merges"))?;
        let mut merges = HashMap::with_capacity(rules.len());
        for (rank, rule) in rules.iter().enumerate() {
            let pair = match rule {
                Json::Str(s) => s.split_once(' '),
                Json::Arr(p) if p.len() == 2 => p[0].as_str().zip(p[1].as_str()),
                _ => None,
            };
            let (left, right) = pair.ok_or_else(|| bad(format!("malformed merge {rank}")))?;
            let (left, right) = (raw(left)?, raw(right)?);
            let id = |piece: &[u8]| pieces.get(piece).copied().ok_or_else(|| bad(format!("merge {rank} names no piece")));
            let merged = id(&[&left[..], &right[..]].concat())?;
            merges.entry((id(&left)?, id(&right)?)).or_insert((rank as u32, merged));
        }
        let mut byte_ids = [0u32; 256];
        for (b, id) in byte_ids.iter_mut().enumerate() {
            *id = *pieces.get(&[b as u8][..]).ok_or_else(|| bad(format!("no piece for byte {b:#04x}")))?;
        }
        let mut added = Vec::new();
        let mut music = vec![false; MUSIC_CODES as usize];
        for entry in root.get("added_tokens").and_then(Json::as_arr).unwrap_or(&[]) {
            let (Some(piece), Some(id)) = (entry.get("content").and_then(Json::as_str), entry.get("id").and_then(Json::as_u32)) else {
                return Err(bad("malformed added token"));
            };
            match music_token(piece) {
                Some((token, len)) if token == id && len == piece.len() => {
                    if std::mem::replace(&mut music[(token - MUSIC_FIRST) as usize], true) { return Err(bad(format!("{piece} is there twice"))); }
                }
                Some(_) => return Err(bad(format!("{piece} has id {id}"))),
                None => added.push((piece.to_string(), id)),
            }
        }
        let music = match music.iter().filter(|&&seen| seen).count() {
            0 => false,
            n if n == music.len() => true,
            n => return Err(bad(format!("{n} music tokens, expected {MUSIC_CODES} or none"))),
        };
        added.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then(a.1.cmp(&b.1)));
        Ok(Self { pieces, bytes, merges, byte_ids, added, music, marks: pattern.contains("\\p{M}") })
    }

    pub fn token_id(&self, piece: &str) -> Option<u32> {
        self.added.iter().find(|(p, _)| p == piece).map(|a| a.1)
            .or_else(|| self.music.then(|| music_token(piece)).flatten().filter(|t| t.1 == piece.len()).map(|t| t.0))
            .or_else(|| self.pieces.get(piece.as_bytes()).copied())
    }

    /// Encode text; control and music tokens written in it become their ids.
    pub fn encode(&self, text: &str) -> Vec<u32> {
        let mut out = Vec::new();
        let (mut start, mut at) = (0, 0);
        while let Some(skip) = text[at..].find('<') {
            at += skip;
            let rest = &text[at..];
            let hit = self.music.then(|| music_token(rest)).flatten().or_else(|| {
                self.added.iter().find(|(p, _)| rest.starts_with(p.as_str())).map(|(p, id)| (*id, p.len()))
            });
            let Some((id, len)) = hit else { at += 1; continue };
            self.encode_text(&text[start..at], &mut out);
            out.push(id);
            at += len;
            start = at;
        }
        self.encode_text(&text[start..], &mut out);
        out
    }

    fn encode_text(&self, text: &str, out: &mut Vec<u32>) {
        for word in split_words(text, self.marks) {
            if let Some(&id) = self.pieces.get(word.as_bytes()) {
                // A whole piece is what merging its bytes ends at.
                out.push(id);
                continue;
            }
            let mut ids: Vec<u32> = word.bytes().map(|b| self.byte_ids[b as usize]).collect();
            while let Some((_, merged, i)) = ids.windows(2).enumerate()
                .filter_map(|(i, p)| self.merges.get(&(p[0], p[1])).map(|&(rank, id)| (rank, id, i)))
                .min_by_key(|&(rank, _, i)| (rank, i))
            {
                ids[i] = merged;
                ids.remove(i + 1);
            }
            out.extend(ids);
        }
    }

    /// Append a token's bytes: raw text for a piece, its spelling for a
    /// control token.
    pub fn push_bytes(&self, id: u32, out: &mut Vec<u8>) {
        if let Some((piece, _)) = self.added.iter().find(|a| a.1 == id) {
            out.extend_from_slice(piece.as_bytes());
        } else if let Some(code) = music_code(id) {
            out.extend_from_slice(format!("<|{code:05}|>").as_bytes());
        } else if let Some(bytes) = self.bytes.get(id as usize) {
            out.extend_from_slice(bytes);
        }
    }

    pub fn decode(&self, ids: &[u32]) -> String {
        let mut bytes = Vec::new();
        for &id in ids { self.push_bytes(id, &mut bytes); }
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

/// The music token `text` starts with, and its length.
fn music_token(text: &str) -> Option<(u32, usize)> {
    let digits = text.strip_prefix("<|")?.get(..5)?;
    if !digits.bytes().all(|b| b.is_ascii_digit()) || !text[7..].starts_with("|>") { return None; }
    let code: u32 = digits.parse().ok()?;
    (code < MUSIC_CODES).then_some((MUSIC_FIRST + code, 9))
}

fn find_regex<'a>(node: Option<&'a Json>, out: &mut Option<&'a str>) {
    match node {
        Some(Json::Obj(fields)) => for (key, value) in fields {
            if key == "Regex" { *out = value.as_str(); } else { find_regex(Some(value), out); }
        },
        Some(Json::Arr(values)) => for value in values { find_regex(Some(value), out); },
        _ => {}
    }
}

/// Marks (`\p{M}`) that Rust's `Alphabetic` leaves out: accents, viramas and
/// nuktas, tone marks and variation selectors.
fn is_mark(c: char) -> bool {
    matches!(c as u32,
        0x0300..=0x036F | 0x0483..=0x0489 | 0x0591..=0x05BD | 0x05BF | 0x05C1..=0x05C2 | 0x05C4..=0x05C5 | 0x05C7
        | 0x0610..=0x061A | 0x064B..=0x065F | 0x0670 | 0x06D6..=0x06DC | 0x06DF..=0x06E4 | 0x06E7..=0x06E8
        | 0x06EA..=0x06ED | 0x0730..=0x074A | 0x093C | 0x094D | 0x0951..=0x0957 | 0x09BC | 0x09CD | 0x0A3C | 0x0A4D
        | 0x0ABC | 0x0ACD | 0x0B3C | 0x0B4D | 0x0BCD | 0x0C4D | 0x0CBC | 0x0CCD | 0x0D4D | 0x0DCA | 0x0E47..=0x0E4E
        | 0x0EBA | 0x0EC8..=0x0ECE | 0x0F18..=0x0F19 | 0x0F35 | 0x0F37 | 0x0F39 | 0x0F82..=0x0F84 | 0x0F86..=0x0F87
        | 0x1037 | 0x1039..=0x103A | 0x135D..=0x135F | 0x17C9..=0x17D3 | 0x17DD | 0x1AB0..=0x1AFF | 0x1B34 | 0x1B44
        | 0x1DC0..=0x1DFF | 0x20D0..=0x20F0 | 0x302A..=0x302F | 0x3099..=0x309A | 0xFE00..=0xFE0F | 0xFE20..=0xFE2F
        | 0xE0100..=0xE01EF)
}

/// `(?i:'s|'t|'re|'ve|'m|'ll|'d)|[^\r\n\p{L}\p{N}]?[\p{L}\p{M}]+|\p{N}|`
/// ` ?[^\s\p{L}\p{M}\p{N}]+[\r\n]*|\s*[\r\n]+|\s+(?!\S)|\s+`, with the marks
/// left out of the classes when `marks` is false.
fn split_words(text: &str, marks: bool) -> Vec<&str> {
    let letter = |c: char| (c.is_alphabetic() && !c.is_numeric()) || (marks && is_mark(c));
    let newline = |c: char| matches!(c, '\r' | '\n');
    let symbol = |c: char| !c.is_whitespace() && !c.is_numeric() && !letter(c);
    let mut words = Vec::new();
    let mut rest = text;
    // Bytes of the longest prefix whose characters all satisfy `test`.
    let run = |s: &str, test: &dyn Fn(char) -> bool| s.find(|c| !test(c)).unwrap_or(s.len());
    while let Some(first) = rest.chars().next() {
        let after = &rest[first.len_utf8()..];
        let contraction = (first == '\'').then(|| {
            ["s", "t", "re", "ve", "m", "ll", "d"].iter()
                .find(|s| after.get(..s.len()).is_some_and(|a| a.eq_ignore_ascii_case(s))).map(|s| 1 + s.len())
        }).flatten();
        let len = if let Some(len) = contraction {
            len
        } else if letter(first) || (!newline(first) && !first.is_numeric() && after.chars().next().is_some_and(letter)) {
            first.len_utf8() + run(after, &letter)
        } else if first.is_numeric() {
            first.len_utf8()
        } else if symbol(first) || (first == ' ' && after.chars().next().is_some_and(symbol)) {
            let end = first.len_utf8() + run(after, &symbol);
            end + run(&rest[end..], &newline)
        } else {
            let space = run(rest, &char::is_whitespace);
            match rest[..space].rfind(newline) {
                Some(last) => last + 1,
                // The last space goes to the word after it.
                None => match rest[..space].char_indices().next_back() {
                    Some((last, _)) if last > 0 && space < rest.len() => last,
                    _ => space,
                },
            }
        };
        let (word, tail) = rest.split_at(len);
        words.push(word);
        rest = tail;
    }
    words
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A byte-level vocabulary with a few merges and the real control ids.
    pub(crate) fn tiny(music: bool) -> FlashTokenizer {
        tiny_with((0..if music { MUSIC_CODES } else { 0 }).map(|c| (format!("<|{c:05}|>"), MUSIC_FIRST + c)).collect()).unwrap()
    }

    fn tiny_with(music: Vec<(String, u32)>) -> Result<FlashTokenizer> {
        let map = gpt2_byte_to_unicode();
        let spell = |s: &str| s.bytes().map(|b| map[b as usize]).collect::<String>();
        let mut vocab: Vec<(String, Json)> = (0..256).map(|b| (map[b].to_string(), Json::Num(b as f64))).collect();
        let mut merges = Vec::new();
        for (i, (l, r)) in [("a", "b"), ("ab", "c"), (" ", "a"), ("b", "c")].iter().enumerate() {
            vocab.push((spell(&format!("{l}{r}")), Json::Num((256 + i) as f64)));
            merges.push(Json::Arr(vec![Json::Str(spell(l)), Json::Str(spell(r))]));
        }
        let mut added: Vec<(String, u32)> = [("<|endoftext|>", ENDOFTEXT), ("<|im_start|>", IM_START), ("<|im_end|>", IM_END),
            ("<think>", THINK), ("</think>", THINK_END)].iter().map(|(p, id)| (p.to_string(), *id)).collect();
        added.extend(music);
        let obj = |fields: Vec<(&str, Json)>| Json::Obj(fields.into_iter().map(|(k, v)| (k.to_string(), v)).collect());
        let pattern = "(?i:'s|'t|'re|'ve|'m|'ll|'d)|[^\\r\\n\\p{L}\\p{N}]?[\\p{L}\\p{M}]+|\\p{N}| ?[^\\s\\p{L}\\p{M}\\p{N}]+[\\r\\n]*|\\s*[\\r\\n]+|\\s+(?!\\S)|\\s+";
        FlashTokenizer::from_json(&obj(vec![
            ("pre_tokenizer", obj(vec![("pretokenizers", Json::Arr(vec![obj(vec![("pattern", obj(vec![("Regex", Json::Str(pattern.into()))]))])]))])),
            ("model", obj(vec![("vocab", Json::Obj(vocab)), ("merges", Json::Arr(merges))])),
            ("added_tokens", Json::Arr(added.into_iter().map(|(p, id)| obj(vec![("content", Json::Str(p)), ("id", Json::Num(id as f64))])).collect())),
        ]))
    }

    #[test]
    fn words_split_as_the_pattern_does() {
        let split = |s| split_words(s, true);
        assert_eq!(split("Hello world 42"), ["Hello", " world", " ", "4", "2"]);
        assert_eq!(split("don't we'LL 'x"), ["don", "'t", " we", "'LL", " '", "x"]);
        assert_eq!(split("a  \n b"), ["a", "  \n", " b"]);
        assert_eq!(split("dots...   three  "), ["dots", "...", "  ", " three", "  "]);
        assert_eq!(split("[Verse]\n(oh yeah)"), ["[Verse", "]\n", "(oh", " yeah", ")"]);
        assert_eq!(split("|: \"Am\"a2 :|\n"), ["|:", " \"", "Am", "\"a", "2", " :|\n"]);
        assert_eq!(split("東京の夜"), ["東京の夜"]);
        assert_eq!(split("n\u{303}o"), ["n\u{303}o"]);
        assert_eq!(split_words("n\u{303}o", false), ["n", "\u{303}o"]);
        for text in ["it's\u{a0}\u{a0}a\r\n\r\nb", "\u{2764}\u{fe0f} x", "'", " ", "'é"] { assert_eq!(split(text).concat(), text); }
    }

    #[test]
    fn merges_controls_and_music_tokens_round_trip() {
        let t = tiny(true);
        assert_eq!(t.encode("abc bc"), [257, b' ' as u32, 259]);
        assert_eq!(t.encode("aab"), [b'a' as u32, 256]);
        assert_eq!(t.encode("<|im_start|>ab<|im_end|>\n"), [IM_START, 256, IM_END, 10]);
        assert_eq!(t.encode("<|00000|><|32767|>"), [MUSIC_FIRST, MUSIC_LAST]);
        assert_eq!(MUSIC_LAST as usize + 1, LM_VOCAB);
        // Not music tokens: out of range, too short, or cut off.
        for text in ["<|32768|>", "<|0001|>", "<|00001|", "<<|é"] {
            assert!(t.encode(text).iter().all(|&id| id < 260), "{text}");
            assert_eq!(t.decode(&t.encode(text)), text);
        }
        let text = "<think>\nbpm: 90\n</think><|00042|> naïve 夜";
        assert_eq!(t.decode(&t.encode(text)), text);
        assert_eq!(music_code(MUSIC_FIRST + 42), Some(42));
        assert_eq!(music_code(THINK_END), None);
        // The encoders' vocabulary has no music tokens: the text stays text.
        assert!(tiny(false).encode("<|00042|>").iter().all(|&id| id < 260));
        assert_eq!((t.token_id("<|00042|>"), t.token_id("<|32768|>"), t.token_id("<|00042|>x")), (Some(MUSIC_FIRST + 42), None, None));
        assert_eq!((t.token_id("<think>"), t.token_id("ab"), tiny(false).token_id("<|00042|>")), (Some(THINK), Some(256), None));
    }

    #[test]
    fn music_tokens_come_all_or_none() {
        let token = |c: u32| (format!("<|{c:05}|>"), MUSIC_FIRST + c);
        let refused = |music: Vec<(String, u32)>| tiny_with(music).err().unwrap().to_string();
        assert!(refused((1..MUSIC_CODES).map(token).collect()).contains("32767 music tokens"));
        // The count is right, but one code stands in for another.
        assert!(refused((1..MUSIC_CODES).chain([7]).map(token).collect()).contains("<|00007|> is there twice"));
        assert!(refused(vec![(token(3).0, MUSIC_FIRST)]).contains("has id"));
    }
}
