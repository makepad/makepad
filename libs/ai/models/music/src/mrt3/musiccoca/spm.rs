#![forbid(unsafe_code)]

//! Fail-closed pure-Rust SentencePiece `ModelProto` protobuf parser and Unigram
//! Viterbi (`f64` DP) / BPE encoder.

use super::spm_norm::{NormalizerConfig, PrecompiledCharsMap};
use super::MusicCoCaError;
use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::path::Path;

const MAX_PIECES: usize = 512_000;
const MAX_PROTO_DEPTH: usize = 8;
const MAX_PROTO_FIELD_NUM: u64 = 0x1FFF_FFFF; // 29-bit protobuf field number limit
const MAX_PROMPT_BYTES: usize = 65_536;
const UNK_PENALTY: f64 = 10.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PieceType {
    Normal = 1,
    Unknown = 2,
    Control = 3,
    UserDefined = 4,
    Unused = 5,
    Byte = 6,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModelType {
    Unigram = 1,
    Bpe = 2,
    Word = 3,
    Char = 4,
}

#[derive(Clone, Debug)]
pub struct SentencePieceTokenizer {
    model_type: ModelType,
    pieces: Vec<String>,
    scores: Vec<f32>,
    prefix_index: HashMap<char, Vec<usize>>,
    piece_char_lens: Vec<usize>,
    token_to_id: HashMap<String, i32>,
    user_defined: Vec<(String, i32)>,
    byte_to_id: Option<[i32; 256]>,
    unk_id: i32,
    bos_id: i32,
    eos_id: i32,
    pad_id: i32,
    unk_score: f64,
    normalizer: NormalizerConfig,
}

fn proto(msg: impl Into<String>) -> MusicCoCaError {
    MusicCoCaError::MalformedProtobuf(msg.into())
}

// ---------------------------------------------------------------------------
// Strictly bounds-checked Protobuf wire reader
// ---------------------------------------------------------------------------

struct ProtoCursor<'a> {
    data: &'a [u8],
    pos: usize,
    depth: usize,
}

impl<'a> ProtoCursor<'a> {
    fn new(data: &'a [u8], depth: usize) -> Result<Self, MusicCoCaError> {
        if depth > MAX_PROTO_DEPTH {
            return Err(proto("protobuf nesting depth limit exceeded"));
        }
        Ok(Self { data, pos: 0, depth })
    }

    fn done(&self) -> bool {
        self.pos >= self.data.len()
    }

    fn read_varint(&mut self) -> Result<u64, MusicCoCaError> {
        let mut out = 0u64;
        for i in 0..10 {
            let byte = *self
                .data
                .get(self.pos)
                .ok_or_else(|| proto("truncated protobuf varint"))?;
            self.pos += 1;
            if i == 9 && byte > 1 {
                return Err(proto("protobuf varint overflows u64"));
            }
            out |= u64::from(byte & 0x7F) << (i * 7);
            if (byte & 0x80) == 0 {
                return Ok(out);
            }
        }
        Err(proto("protobuf varint exceeds 10 bytes"))
    }

    fn read_i32_varint(&mut self) -> Result<i32, MusicCoCaError> {
        let signed = self.read_varint()? as i64;
        i32::try_from(signed).map_err(|_| proto(format!("protobuf int32 value {signed} out of range")))
    }

    fn read_bool(&mut self) -> Result<bool, MusicCoCaError> {
        match self.read_varint()? {
            0 => Ok(false),
            1 => Ok(true),
            other => Err(proto(format!("invalid protobuf bool value {other}"))),
        }
    }

    fn read_tag(&mut self) -> Result<(u32, u8), MusicCoCaError> {
        let tag = self.read_varint()?;
        let wire = (tag & 7) as u8;
        let field_u64 = tag >> 3;
        if field_u64 == 0 || field_u64 > MAX_PROTO_FIELD_NUM {
            return Err(proto(format!("invalid protobuf field number {field_u64}")));
        }
        Ok((field_u64 as u32, wire))
    }

    fn read_fixed32(&mut self) -> Result<[u8; 4], MusicCoCaError> {
        let end = self
            .pos
            .checked_add(4)
            .filter(|&e| e <= self.data.len())
            .ok_or_else(|| proto("truncated protobuf fixed32"))?;
        let s = &self.data[self.pos..end];
        self.pos = end;
        Ok([s[0], s[1], s[2], s[3]])
    }

    fn read_f32(&mut self) -> Result<f32, MusicCoCaError> {
        let v = f32::from_le_bytes(self.read_fixed32()?);
        if !v.is_finite() {
            return Err(proto("non-finite float in SentencePiece protobuf"));
        }
        Ok(v)
    }

    fn read_bytes(&mut self) -> Result<&'a [u8], MusicCoCaError> {
        let len = usize::try_from(self.read_varint()?).map_err(|_| proto("protobuf length overflows usize"))?;
        let end = self
            .pos
            .checked_add(len)
            .filter(|&e| e <= self.data.len())
            .ok_or_else(|| proto("truncated protobuf length-delimited field"))?;
        let slice = &self.data[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn read_string(&mut self) -> Result<String, MusicCoCaError> {
        let b = self.read_bytes()?;
        std::str::from_utf8(b)
            .map(str::to_owned)
            .map_err(|e| proto(format!("invalid UTF-8 string: {e}")))
    }

    fn skip(&mut self, wire: u8) -> Result<(), MusicCoCaError> {
        match wire {
            0 => {
                self.read_varint()?;
            }
            1 => {
                let end = self
                    .pos
                    .checked_add(8)
                    .filter(|&e| e <= self.data.len())
                    .ok_or_else(|| proto("truncated protobuf fixed64"))?;
                self.pos = end;
            }
            2 => {
                self.read_bytes()?;
            }
            5 => {
                self.read_fixed32()?;
            }
            other => return Err(proto(format!("unsupported protobuf wire type {other}"))),
        }
        Ok(())
    }
}

impl SentencePieceTokenizer {
    pub fn load(path: impl AsRef<Path>) -> Result<Self, MusicCoCaError> {
        let meta = std::fs::metadata(path.as_ref())
            .map_err(|e| MusicCoCaError::Io(format!("{}: {e}", path.as_ref().display())))?;
        if meta.len() > 64 * 1024 * 1024 {
            return Err(proto("SentencePiece model file exceeds 64 MiB safety limit"));
        }
        let bytes = std::fs::read(path.as_ref())
            .map_err(|e| MusicCoCaError::Io(format!("{}: {e}", path.as_ref().display())))?;
        Self::from_proto_bytes(&bytes)
    }

    pub fn from_proto_bytes(data: &[u8]) -> Result<Self, MusicCoCaError> {
        if data.is_empty() {
            return Err(proto("empty SentencePiece protobuf"));
        }
        let mut pieces = Vec::new();
        let mut scores = Vec::new();
        let mut types = Vec::new();

        let mut model_type = ModelType::Unigram;
        let mut byte_fallback = false;
        let mut unk_id_spec: Option<i32> = None;
        let mut bos_id: i32 = 1;
        let mut eos_id: i32 = 2;
        let mut pad_id: i32 = -1;
        let mut treat_ws_as_suffix = false;
        let mut normalizer = NormalizerConfig::default();

        let mut cursor = ProtoCursor::new(data, 0)?;
        while !cursor.done() {
            let (field, wire) = cursor.read_tag()?;
            match (field, wire) {
                (1, 2) => {
                    if pieces.len() >= MAX_PIECES {
                        return Err(proto("SentencePiece piece count exceeds limit"));
                    }
                    let msg = cursor.read_bytes()?;
                    let (piece, score, ptype) = parse_sentence_piece(msg, cursor.depth + 1)?;
                    pieces.push(piece);
                    scores.push(score);
                    types.push(ptype);
                }
                (2, 2) => {
                    let msg = cursor.read_bytes()?;
                    let mut inner = ProtoCursor::new(msg, cursor.depth + 1)?;
                    while !inner.done() {
                        let (f, w) = inner.read_tag()?;
                        match (f, w) {
                            (3, 0) => {
                                model_type = match inner.read_varint()? {
                                    1 => ModelType::Unigram,
                                    2 => ModelType::Bpe,
                                    3 => ModelType::Word,
                                    4 => ModelType::Char,
                                    other => return Err(proto(format!("unknown TrainerSpec.model_type {other}"))),
                                };
                            }
                            (24, 0) => treat_ws_as_suffix = inner.read_bool()?,
                            (35, 0) => byte_fallback = inner.read_bool()?,
                            (40, 0) => unk_id_spec = Some(inner.read_i32_varint()?),
                            (41, 0) => bos_id = inner.read_i32_varint()?,
                            (42, 0) => eos_id = inner.read_i32_varint()?,
                            (43, 0) => pad_id = inner.read_i32_varint()?,
                            (_, w) => inner.skip(w)?,
                        }
                    }
                }
                (3, 2) => {
                    let msg = cursor.read_bytes()?;
                    let mut inner = ProtoCursor::new(msg, cursor.depth + 1)?;
                    while !inner.done() {
                        let (f, w) = inner.read_tag()?;
                        match (f, w) {
                            (1, 2) => normalizer.name = inner.read_string()?,
                            (2, 2) => {
                                let map_bytes = inner.read_bytes()?;
                                if !map_bytes.is_empty() {
                                    normalizer.precompiled = Some(PrecompiledCharsMap::parse(map_bytes)?);
                                }
                            }
                            (3, 0) => normalizer.add_dummy_prefix = inner.read_bool()?,
                            (4, 0) => normalizer.remove_extra_whitespaces = inner.read_bool()?,
                            (5, 0) => normalizer.escape_whitespaces = inner.read_bool()?,
                            (_, w) => inner.skip(w)?,
                        }
                    }
                }
                (_, w) => cursor.skip(w)?,
            }
        }

        if matches!(model_type, ModelType::Word | ModelType::Char) {
            return Err(proto(format!("unsupported SentencePiece model_type {model_type:?}")));
        }
        normalizer.treat_whitespace_as_suffix = treat_ws_as_suffix;
        if pieces.is_empty() {
            return Err(proto("SentencePiece model contains no pieces"));
        }

        let mut seen = HashSet::with_capacity(pieces.len());
        let mut token_to_id = HashMap::with_capacity(pieces.len());
        let mut prefix_index: HashMap<char, Vec<usize>> = HashMap::new();
        let mut piece_char_lens = Vec::with_capacity(pieces.len());
        let mut user_defined = Vec::new();
        let mut byte_map = [-1i32; 256];
        let mut byte_count = 0usize;
        let mut unknown_ids = Vec::new();
        let mut min_normal_score = f64::INFINITY;

        for (id, piece) in pieces.iter().enumerate() {
            if !seen.insert(piece.as_str()) {
                return Err(proto(format!("duplicate SentencePiece piece {:?}", piece)));
            }
            piece_char_lens.push(piece.chars().count());
            let id_i32 = i32::try_from(id).map_err(|_| proto("vocab size overflows i32"))?;
            match types[id] {
                PieceType::Unknown => unknown_ids.push(id_i32),
                PieceType::Control | PieceType::Unused => {}
                PieceType::Byte => {
                    let byte = parse_byte_piece(piece)
                        .ok_or_else(|| proto(format!("invalid BYTE piece syntax {:?}", piece)))?;
                    if byte_map[usize::from(byte)] != -1 {
                        return Err(proto(format!("duplicate BYTE piece for 0x{byte:02X}")));
                    }
                    byte_map[usize::from(byte)] = id_i32;
                    byte_count += 1;
                }
                PieceType::Normal | PieceType::UserDefined => {
                    if piece.is_empty() {
                        return Err(proto(format!("empty lexical piece at id {id}")));
                    }
                    token_to_id.insert(piece.clone(), id_i32);
                    if types[id] == PieceType::UserDefined {
                        user_defined.push((piece.clone(), id_i32));
                    } else {
                        if let Some(first) = piece.chars().next() {
                            prefix_index.entry(first).or_default().push(id);
                        }
                        min_normal_score = min_normal_score.min(f64::from(scores[id]));
                    }
                }
            }
        }

        if unknown_ids.len() != 1 {
            return Err(proto(format!(
                "SentencePiece model must have exactly one UNKNOWN piece, found {}",
                unknown_ids.len()
            )));
        }
        let unk_id = unknown_ids[0];
        if let Some(spec) = unk_id_spec {
            if spec != unk_id {
                return Err(proto(format!(
                    "TrainerSpec.unk_id ({spec}) disagrees with UNKNOWN piece index ({unk_id})"
                )));
            }
        }
        let vocab_len = pieces.len() as i32;
        for (label, sid) in [("bos_id", bos_id), ("eos_id", eos_id), ("pad_id", pad_id)] {
            if sid < -1 || sid >= vocab_len {
                return Err(proto(format!("{label} {sid} out of range -1..{vocab_len}")));
            }
            if sid >= 0 && matches!(types[sid as usize], PieceType::Byte | PieceType::Unused) {
                return Err(proto(format!("{label} {sid} points to {:?} piece", types[sid as usize])));
            }
        }
        let byte_to_id = if byte_fallback {
            if byte_count != 256 {
                return Err(proto(format!(
                    "byte_fallback enabled but found {byte_count}/256 BYTE pieces"
                )));
            }
            Some(byte_map)
        } else {
            None
        };

        user_defined.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.1.cmp(&b.1)));
        let unk_score = if min_normal_score.is_finite() {
            min_normal_score - UNK_PENALTY
        } else {
            -UNK_PENALTY
        };

        Ok(Self {
            model_type,
            pieces,
            scores,
            prefix_index,
            piece_char_lens,
            token_to_id,
            user_defined,
            byte_to_id,
            unk_id,
            bos_id,
            eos_id,
            pad_id,
            unk_score,
            normalizer,
        })
    }

    pub fn vocab_size(&self) -> usize {
        self.pieces.len()
    }
    pub fn unk_id(&self) -> i32 {
        self.unk_id
    }
    pub fn bos_id(&self) -> Option<i32> {
        (self.bos_id >= 0).then_some(self.bos_id)
    }
    pub fn eos_id(&self) -> Option<i32> {
        (self.eos_id >= 0).then_some(self.eos_id)
    }
    pub fn pad_id(&self) -> Option<i32> {
        (self.pad_id >= 0).then_some(self.pad_id)
    }
    pub fn piece(&self, id: i32) -> Option<&str> {
        usize::try_from(id).ok().and_then(|i| self.pieces.get(i)).map(String::as_str)
    }

    /// Encode raw text into SentencePiece token IDs with optional BOS/EOS wrappers.
    /// Preserves `USER_DEFINED` symbols verbatim (including internal whitespace).
    pub fn encode_checked(&self, text: &str, add_bos: bool, add_eos: bool) -> Result<Vec<i32>, MusicCoCaError> {
        if text.len() > MAX_PROMPT_BYTES {
            return Err(MusicCoCaError::EvalError(format!(
                "prompt length {} exceeds limit {MAX_PROMPT_BYTES}",
                text.len()
            )));
        }
        let mut out = Vec::new();
        if add_bos && self.bos_id >= 0 {
            out.push(self.bos_id);
        }
        if !text.is_empty() {
            let segs = self.split_preserving_user_defined(text);
            let total_segs = segs.len();
            for (idx, seg) in segs.into_iter().enumerate() {
                match seg {
                    Seg::User(id) => out.push(id),
                    Seg::Plain(raw) => {
                        let norm = self.normalizer.normalize_plain(&raw)?;
                        let prepared = self
                            .normalizer
                            .apply_whitespace(&norm, idx == 0, idx + 1 == total_segs);
                        if !prepared.is_empty() {
                            match self.model_type {
                                ModelType::Bpe => self.encode_bpe(&prepared, &mut out),
                                ModelType::Unigram | ModelType::Word | ModelType::Char => {
                                    self.encode_unigram(&prepared, &mut out);
                                }
                            }
                        }
                    }
                }
            }
        }
        if add_eos && self.eos_id >= 0 {
            out.push(self.eos_id);
        }
        Ok(out)
    }

    pub fn encode(&self, text: &str, add_bos: bool, add_eos: bool) -> Vec<i32> {
        self.encode_checked(text, add_bos, add_eos).unwrap_or_default()
    }

    /// Encode and pad/truncate to fixed `seq_len`, returning `(padded_ids, valid_token_count)`
    /// so attention masks never confuse `<unk>` (ID 0) with padding (ID 0).
    pub fn encode_padded_with_len(
        &self,
        text: &str,
        seq_len: usize,
        add_bos: bool,
        add_eos: bool,
        pad_override: Option<i32>,
    ) -> Result<(Vec<i32>, usize), MusicCoCaError> {
        if seq_len == 0 {
            return Err(MusicCoCaError::ShapeMismatch("seq_len must be >= 1".into()));
        }
        let pad_token = match pad_override {
            Some(p) => {
                if p < 0 || (p as usize) >= self.pieces.len() {
                    return Err(MusicCoCaError::InvalidSignature(format!(
                        "pad_id override {p} out of vocab range 0..{}",
                        self.pieces.len()
                    )));
                }
                p
            }
            None => self.pad_id().unwrap_or(0),
        };
        let mut ids = self.encode_checked(text, add_bos, add_eos)?;
        if ids.len() > seq_len {
            ids.truncate(seq_len);
            if add_eos && self.eos_id >= 0 {
                ids[seq_len - 1] = self.eos_id;
            }
        }
        let valid_len = ids.len();
        ids.resize(seq_len, pad_token);
        Ok((ids, valid_len))
    }

    pub fn encode_padded(
        &self,
        text: &str,
        seq_len: usize,
        add_bos: bool,
        add_eos: bool,
        pad_override: Option<i32>,
    ) -> Result<Vec<i32>, MusicCoCaError> {
        Ok(self.encode_padded_with_len(text, seq_len, add_bos, add_eos, pad_override)?.0)
    }

    fn split_preserving_user_defined(&self, text: &str) -> Vec<Seg> {
        if self.user_defined.is_empty() {
            return vec![Seg::Plain(text.to_owned())];
        }
        let mut out = Vec::new();
        let mut plain = String::new();
        let mut i = 0;
        while i < text.len() {
            let rest = &text[i..];
            if let Some((sym, id)) = self.user_defined.iter().find(|(s, _)| rest.starts_with(s.as_str())) {
                if !plain.is_empty() {
                    out.push(Seg::Plain(std::mem::take(&mut plain)));
                }
                out.push(Seg::User(*id));
                i += sym.len();
            } else {
                let ch = rest.chars().next().unwrap();
                plain.push(ch);
                i += ch.len_utf8();
            }
        }
        if !plain.is_empty() {
            out.push(Seg::Plain(plain));
        }
        out
    }

    /// Exact forward Unigram Viterbi DP in `f64` (never overflows on extreme `f32` scores).
    fn encode_unigram(&self, text: &str, out: &mut Vec<i32>) {
        let mut offsets: Vec<usize> = text.char_indices().map(|(o, _)| o).collect();
        offsets.push(text.len());
        let n = offsets.len() - 1;
        if n == 0 {
            return;
        }

        let mut best_score: Vec<Option<f64>> = vec![None; n + 1];
        let mut back: Vec<(usize, Option<i32>)> = vec![(0, None); n + 1];
        best_score[0] = Some(0.0);

        for start in 0..n {
            let Some(cur_score) = best_score[start] else { continue; };
            let rest = &text[offsets[start]..];
            let first = rest.chars().next().unwrap();
            let mut has_single_char = false;

            if let Some(cands) = self.prefix_index.get(&first) {
                for &tid in cands {
                    let piece = &self.pieces[tid];
                    if !rest.starts_with(piece.as_str()) {
                        continue;
                    }
                    let clen = self.piece_char_lens[tid];
                    if clen == 1 {
                        has_single_char = true;
                    }
                    let end = start + clen;
                    let cand = cur_score + f64::from(self.scores[tid]);
                    if best_score[end].is_none_or(|prev| cand > prev) {
                        best_score[end] = Some(cand);
                        back[end] = (start, Some(tid as i32));
                    }
                }
            }

            if !has_single_char {
                let end = start + 1;
                let cand = cur_score + self.unk_score;
                if best_score[end].is_none_or(|prev| cand > prev) {
                    best_score[end] = Some(cand);
                    back[end] = (start, None);
                }
            }
        }

        let mut path = Vec::new();
        let mut cur = n;
        while cur > 0 {
            let (prev, tok) = back[cur];
            path.push((prev, cur, tok));
            cur = prev;
        }
        path.reverse();

        let mut prev_was_unk = false;
        for (start, end, tok) in path {
            match tok {
                Some(id) => {
                    out.push(id);
                    prev_was_unk = false;
                }
                None => {
                    if let Some(ref bmap) = self.byte_to_id {
                        for &b in text[offsets[start]..offsets[end]].as_bytes() {
                            out.push(bmap[usize::from(b)]);
                        }
                        prev_was_unk = false;
                    } else if !prev_was_unk {
                        out.push(self.unk_id);
                        prev_was_unk = true;
                    }
                }
            }
        }
    }

    fn encode_bpe(&self, text: &str, out: &mut Vec<i32>) {
        #[derive(Clone, Copy)]
        struct Sym {
            start: usize,
            len: usize,
            prev: Option<usize>,
            next: Option<usize>,
        }
        #[derive(Clone, Copy)]
        struct Merge {
            left: usize,
            right: usize,
            score: f32,
            size: usize,
        }
        impl PartialEq for Merge {
            fn eq(&self, o: &Self) -> bool {
                self.left == o.left && self.right == o.right && self.score.to_bits() == o.score.to_bits() && self.size == o.size
            }
        }
        impl Eq for Merge {}
        impl PartialOrd for Merge {
            fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
                Some(self.cmp(o))
            }
        }
        impl Ord for Merge {
            fn cmp(&self, o: &Self) -> Ordering {
                self.score
                    .total_cmp(&o.score)
                    .then_with(|| o.left.cmp(&self.left))
                    .then_with(|| o.right.cmp(&self.right))
            }
        }

        let mut syms: Vec<Sym> = Vec::new();
        let mut i = 0;
        while i < text.len() {
            let len = text[i..].chars().next().unwrap().len_utf8();
            let idx = syms.len();
            let prev = idx.checked_sub(1);
            if let Some(p) = prev {
                syms[p].next = Some(idx);
            }
            syms.push(Sym { start: i, len, prev, next: None });
            i += len;
        }

        let mut heap = BinaryHeap::new();
        let try_push = |l: usize, r: usize, syms: &[Sym], heap: &mut BinaryHeap<Merge>| {
            if syms[l].len == 0 || syms[r].len == 0 {
                return;
            }
            let merged = &text[syms[l].start..syms[r].start + syms[r].len];
            if let Some(&id) = self.token_to_id.get(merged) {
                heap.push(Merge { left: l, right: r, score: self.scores[id as usize], size: merged.len() });
            }
        };
        for idx in 1..syms.len() {
            try_push(idx - 1, idx, &syms, &mut heap);
        }
        while let Some(m) = heap.pop() {
            if syms[m.left].len == 0
                || syms[m.right].len == 0
                || syms[m.left].next != Some(m.right)
                || syms[m.left].len + syms[m.right].len != m.size
            {
                continue;
            }
            let rn = syms[m.right].next;
            syms[m.left].len += syms[m.right].len;
            syms[m.left].next = rn;
            syms[m.right].len = 0;
            if let Some(n) = rn {
                syms[n].prev = Some(m.left);
            }
            if let Some(p) = syms[m.left].prev {
                try_push(p, m.left, &syms, &mut heap);
            }
            if let Some(n) = syms[m.left].next {
                try_push(m.left, n, &syms, &mut heap);
            }
        }

        let mut cur = (!syms.is_empty()).then_some(0);
        let mut prev_was_unk = false;
        while let Some(idx) = cur {
            let s = syms[idx];
            let frag = &text[s.start..s.start + s.len];
            if let Some(&id) = self.token_to_id.get(frag) {
                out.push(id);
                prev_was_unk = false;
            } else if let Some(ref bmap) = self.byte_to_id {
                for &b in frag.as_bytes() {
                    out.push(bmap[usize::from(b)]);
                }
                prev_was_unk = false;
            } else if !prev_was_unk {
                out.push(self.unk_id);
                prev_was_unk = true;
            }
            cur = s.next;
        }
    }
}

enum Seg {
    Plain(String),
    User(i32),
}

fn parse_sentence_piece(msg: &[u8], depth: usize) -> Result<(String, f32, PieceType), MusicCoCaError> {
    let mut inner = ProtoCursor::new(msg, depth)?;
    let mut piece = String::new();
    let mut score = 0.0f32;
    let mut ptype = PieceType::Normal;
    while !inner.done() {
        let (f, w) = inner.read_tag()?;
        match (f, w) {
            (1, 2) => piece = inner.read_string()?,
            (2, 5) => score = inner.read_f32()?,
            (3, 0) => {
                ptype = match inner.read_varint()? {
                    1 => PieceType::Normal,
                    2 => PieceType::Unknown,
                    3 => PieceType::Control,
                    4 => PieceType::UserDefined,
                    5 => PieceType::Unused,
                    6 => PieceType::Byte,
                    other => return Err(proto(format!("unknown SentencePiece.Type {other}"))),
                };
            }
            (_, w) => inner.skip(w)?,
        }
    }
    Ok((piece, score, ptype))
}

fn parse_byte_piece(piece: &str) -> Option<u8> {
    let hex = piece.strip_prefix("<0x")?.strip_suffix('>')?;
    if hex.len() != 2 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u8::from_str_radix(hex, 16).ok()
}
