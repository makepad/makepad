//! Gemma 4: the tensor inventory of a `gemma4` GGUF, its tokenizer, its turn
//! and tool-call format, and a CPU reference decoder the GPU graphs are
//! checked against.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap, HashMap};

use crate::error::{LlamaError, Result};
use crate::gguf::{GgufArray, GgufFile, GgufTensorInfo, GgufValue};
use crate::model::{check_ranges, Gemma4Config, LlamaModel, MAX_LAYERS, MAX_WIDTH};
use crate::plan::{ModelLayerInventory, ModelLayerRole, ModelTensorInventory};
use crate::{LlamaSession, TensorType};

pub const GEMMA4_TOKEN_EMBD: &str = "token_embd.weight";
pub const GEMMA4_OUTPUT_NORM: &str = "output_norm.weight";
pub const GEMMA4_ROPE_FREQS: &str = "rope_freqs.weight";
pub const GEMMA4_PER_LAYER_TOKEN_EMBD: &str = "per_layer_token_embd.weight";
pub const GEMMA4_PER_LAYER_MODEL_PROJ: &str = "per_layer_model_proj.weight";
pub const GEMMA4_PER_LAYER_PROJ_NORM: &str = "per_layer_proj_norm.weight";

// ---- Tensor inventory ----

/// Every tensor the model executes, checked against the shapes the
/// hyperparameters imply.
#[derive(Clone, Debug)]
pub struct Gemma4Tensors {
    pub inventory: ModelTensorInventory,
    pub vocab_size: u32,
}

/// Name suffix and dimensions of the tensors `layer` executes.
pub(crate) fn layer_shapes(c: &Gemma4Config, layer: usize) -> Vec<(&'static str, Vec<u64>)> {
    let embd = u64::from(c.embedding_length);
    let ffn = u64::from(c.feed_forward_length);
    let head = u64::from(c.class(layer).head_dim);
    let q = head * u64::from(c.head_count);
    let kv = head * u64::from(c.head_count_kv[layer]);
    let mut shapes = vec![
        ("attn_norm.weight", vec![embd]),
        ("attn_q.weight", vec![embd, q]),
        ("attn_q_norm.weight", vec![head]),
        ("attn_output.weight", vec![q, embd]),
        ("post_attention_norm.weight", vec![embd]),
        ("ffn_norm.weight", vec![embd]),
        ("ffn_gate.weight", vec![embd, ffn]),
        ("ffn_up.weight", vec![embd, ffn]),
        ("ffn_down.weight", vec![ffn, embd]),
        ("post_ffw_norm.weight", vec![embd]),
        ("layer_output_scale.weight", vec![1]),
    ];
    if layer < c.own_kv_layers() {
        shapes.push(("attn_k.weight", vec![embd, kv]));
        shapes.push(("attn_k_norm.weight", vec![head]));
        if !c.values_may_be_keys(layer) {
            shapes.push(("attn_v.weight", vec![embd, kv]));
        }
    }
    if c.has_per_layer_embeddings() {
        let ple = u64::from(c.per_layer_embedding_length);
        shapes.push(("inp_gate.weight", vec![embd, ple]));
        shapes.push(("proj.weight", vec![ple, embd]));
        shapes.push(("post_norm.weight", vec![embd]));
    }
    if c.is_moe() {
        let experts = u64::from(c.expert_count);
        let width = u64::from(c.expert_feed_forward_length);
        shapes.extend([
            ("ffn_gate_inp.weight", vec![embd, experts]),
            ("ffn_gate_inp.scale", vec![embd]),
            ("ffn_gate_up_exps.weight", vec![embd, 2 * width, experts]),
            ("ffn_down_exps.weight", vec![width, embd, experts]),
            ("ffn_down_exps.scale", vec![experts]),
            ("pre_ffw_norm_2.weight", vec![embd]),
            ("post_ffw_norm_1.weight", vec![embd]),
            ("post_ffw_norm_2.weight", vec![embd]),
        ]);
    }
    shapes
}

pub(crate) fn global_shapes(c: &Gemma4Config, vocab: u64) -> Vec<(&'static str, Vec<u64>)> {
    let embd = u64::from(c.embedding_length);
    let mut shapes = vec![
        (GEMMA4_TOKEN_EMBD, vec![embd, vocab]),
        (GEMMA4_OUTPUT_NORM, vec![embd]),
        (GEMMA4_ROPE_FREQS, vec![u64::from(c.global_class.head_dim / 2)]),
    ];
    if c.has_per_layer_embeddings() {
        let ple = u64::from(c.per_layer_embedding_length);
        let width = ple * u64::from(c.block_count);
        shapes.extend([
            (GEMMA4_PER_LAYER_TOKEN_EMBD, vec![width, vocab]),
            (GEMMA4_PER_LAYER_MODEL_PROJ, vec![embd, width]),
            (GEMMA4_PER_LAYER_PROJ_NORM, vec![ple]),
        ]);
    }
    shapes
}

impl Gemma4Tensors {
    pub fn from_model(model: &LlamaModel) -> Result<Self> {
        Self::from_gguf(model.require_gemma4()?, &model.gguf)
    }

    /// Fails on a missing tensor, on a shape the hyperparameters do not imply,
    /// and on a tensor this model does not know: each would run as a different
    /// network than the file describes.
    pub fn from_gguf(c: &Gemma4Config, gguf: &GgufFile) -> Result<Self> {
        c.validate()?;
        let vocab = gguf
            .get_tensor(GEMMA4_TOKEN_EMBD)
            .and_then(|t| t.dimensions.get(1).copied())
            .ok_or_else(|| LlamaError::format(format!("gemma4 is missing {GEMMA4_TOKEN_EMBD}")))?;
        // Token ids reach the GPU as row numbers, so they have to stay in `i32`.
        check_ranges("gemma4", [("vocabulary size", vocab, 1..=i32::MAX as u64)])?;
        let vocab_size = vocab as u32;
        let tokens = match gguf.require_value("tokenizer.ggml.tokens")? {
            GgufValue::Array(GgufArray::String(tokens)) => tokens.len() as u64,
            _ => return Err(LlamaError::format("tokenizer.ggml.tokens is not a string array")),
        };
        if tokens != vocab {
            return Err(LlamaError::format(format!(
                "the gemma4 tokenizer has {tokens} tokens for {vocab} embedding rows"
            )));
        }
        let find = |name: String, expected: &[u64]| -> Result<GgufTensorInfo> {
            let tensor = gguf
                .get_tensor(&name)
                .ok_or_else(|| LlamaError::format(format!("gemma4 is missing {name}")))?;
            if tensor.dimensions != expected {
                return Err(LlamaError::format(format!(
                    "gemma4 {name} has shape {:?}, expected {expected:?}",
                    tensor.dimensions
                )));
            }
            if expected.len() == 1 && tensor.tensor_type != TensorType::F32 {
                return Err(LlamaError::unsupported(format!(
                    "gemma4 {name} is {}, expected f32",
                    tensor.tensor_type.name()
                )));
            }
            Ok(tensor.clone())
        };
        let mut globals = BTreeMap::new();
        for (name, shape) in global_shapes(c, vocab) {
            globals.insert(name.to_owned(), find(name.to_owned(), &shape)?);
        }
        let mut layers = Vec::with_capacity(c.block_count as usize);
        // Layers that share keys may still carry the projections they do not run.
        let mut unused = 0;
        for layer in 0..c.block_count as usize {
            let mut tensors = BTreeMap::new();
            for (suffix, shape) in layer_shapes(c, layer) {
                tensors.insert(suffix.to_owned(), find(format!("blk.{layer}.{suffix}"), &shape)?);
            }
            let value = format!("blk.{layer}.attn_v.weight");
            if layer < c.own_kv_layers() {
                if c.values_may_be_keys(layer) && gguf.get_tensor(&value).is_some() {
                    let shape = tensors["attn_k.weight"].dimensions.clone();
                    tensors.insert("attn_v.weight".into(), find(value, &shape)?);
                }
            } else {
                unused += ["attn_k.weight", "attn_k_norm.weight", "attn_v.weight"]
                    .iter()
                    .filter(|suffix| gguf.get_tensor(&format!("blk.{layer}.{suffix}")).is_some())
                    .count();
            }
            layers.push(ModelLayerInventory { index: layer as u32, role: ModelLayerRole::Attention, tensors });
        }
        let inventory = ModelTensorInventory { globals, layers };
        let known = inventory.globals.len() + inventory.layers.iter().map(|l| l.tensors.len()).sum::<usize>();
        if known + unused != gguf.tensors.len() {
            let is_known = |name: &str| match name.strip_prefix("blk.").and_then(|rest| rest.split_once('.')) {
                Some((layer, suffix)) => layer.parse::<usize>().is_ok_and(|layer| {
                    inventory.layers.get(layer).is_some_and(|l| {
                        l.tensors.contains_key(suffix)
                            || layer >= c.own_kv_layers()
                                && matches!(suffix, "attn_k.weight" | "attn_k_norm.weight" | "attn_v.weight")
                    })
                }),
                None => inventory.globals.contains_key(name),
            };
            let stray = gguf.tensors.iter().find(|t| !is_known(&t.name)).map_or("?", |t| t.name.as_str());
            return Err(LlamaError::unsupported(format!("gemma4 does not know the tensor {stray}")));
        }
        Ok(Self { inventory, vocab_size })
    }

    pub fn weight_layout(&self, ple_in_vram: bool) -> Result<crate::weights::GgufWeightLayout> {
        self.inventory.weight_layout()?.with_ple_placement(ple_in_vram)
    }
}

// ---- Tokenizer ----

const CONTROL_TOKEN: i32 = 3;
const USER_DEFINED_TOKEN: i32 = 4;

/// Byte-pair encoding over text whose spaces are `▁`, with `<0xNN>` tokens for
/// characters outside the vocabulary.
pub struct Gemma4Tokenizer {
    pieces: Vec<Box<str>>,
    ids: HashMap<Box<str>, i32>,
    /// Token pair to (merge rank, merged token).
    merges: HashMap<(i32, i32), (u32, i32)>,
    bytes: [i32; 256],
    /// Marker tokens, in id order.
    special: Vec<i32>,
    pub bos: i32,
    pub end_of_turn: i32,
    /// Whether this model's template closes an empty thought when thinking is off.
    empty_thought: bool,
}

/// Reusable working memory of [`Gemma4Tokenizer::encode_text`].
#[derive(Default)]
pub struct Gemma4EncodeScratch {
    escaped: String,
    symbols: Vec<Symbol>,
    queue: BinaryHeap<Reverse<(u32, u32, u32, i32)>>,
}

#[derive(Clone, Copy)]
struct Symbol {
    id: i32,
    prev: u32,
    next: u32,
}

const NONE: u32 = u32::MAX;

impl Gemma4Tokenizer {
    pub fn from_gguf(gguf: &GgufFile) -> Result<Self> {
        let model = gguf.require_value("tokenizer.ggml.model")?;
        if model.as_string().and_then(|s| s.try_utf8().ok()) != Some("gemma4") {
            return Err(LlamaError::unsupported("the gguf does not carry a gemma4 tokenizer"));
        }
        let strings = |key: &str| match gguf.require_value(key)? {
            GgufValue::Array(GgufArray::String(values)) => Ok(values),
            _ => Err(LlamaError::format(format!("{key} is not a string array"))),
        };
        let tokens = strings("tokenizer.ggml.tokens")?;
        let GgufValue::Array(GgufArray::Int32(types)) = gguf.require_value("tokenizer.ggml.token_type")? else {
            return Err(LlamaError::format("tokenizer.ggml.token_type is not an i32 array"));
        };
        if types.len() != tokens.len() {
            return Err(LlamaError::format("tokenizer.ggml.token_type does not cover every token"));
        }
        let mut pieces = Vec::with_capacity(tokens.len());
        let mut ids: HashMap<Box<str>, i32> = HashMap::with_capacity(tokens.len());
        for (id, token) in tokens.iter().enumerate() {
            let piece: Box<str> = token.try_utf8()?.into();
            ids.insert(piece.clone(), id as i32);
            pieces.push(piece);
        }
        let find = |piece: &str| {
            ids.get(piece).copied().ok_or_else(|| {
                LlamaError::format(format!("the gemma4 vocabulary has no {piece:?} token"))
            })
        };
        let mut bytes = [0; 256];
        for (byte, id) in bytes.iter_mut().enumerate() {
            *id = find(&format!("<0x{byte:02X}>"))?;
        }
        let mut merges = HashMap::new();
        let mut merged = String::new();
        for (rank, merge) in strings("tokenizer.ggml.merges")?.iter().enumerate() {
            let merge = merge.try_utf8()?;
            let (left, right) = merge.split_once(' ').ok_or_else(|| {
                LlamaError::format(format!("tokenizer merge {rank} is not a pair: {merge:?}"))
            })?;
            merged.clear();
            merged.push_str(left);
            merged.push_str(right);
            merges.entry((find(left)?, find(right)?)).or_insert((rank as u32, find(&merged)?));
        }
        let special = (0..tokens.len() as i32)
            // An empty marker would match everywhere without consuming text.
            .filter(|&id| matches!(types[id as usize], CONTROL_TOKEN | USER_DEFINED_TOKEN) && !pieces[id as usize].is_empty())
            .collect();
        let id_key = |key: &str| {
            gguf.require_value(key)?.as_u32().map(|id| id as i32).filter(|&id| (id as usize) < tokens.len()).ok_or_else(
                || LlamaError::format(format!("{key} is not a token of the vocabulary")),
            )
        };
        // The template source spells the newline as an escape.
        let empty_thought = gguf
            .get_value("tokenizer.chat_template")
            .and_then(|value| value.as_string())
            .is_some_and(|template| template.to_string_lossy().contains("'<|channel>thought\\n<channel|>'"));
        Ok(Self {
            empty_thought,
            bos: id_key("tokenizer.ggml.bos_token_id")?,
            end_of_turn: id_key("tokenizer.ggml.eos_token_id")?,
            pieces,
            ids,
            merges,
            bytes,
            special,
        })
    }

    pub fn token_id(&self, piece: &str) -> Option<i32> {
        self.ids.get(piece).copied()
    }

    /// The id of a marker the turn format relies on.
    pub fn marker(&self, piece: &str) -> Result<i32> {
        self.token_id(piece).filter(|id| self.special.binary_search(id).is_ok()).ok_or_else(|| {
            LlamaError::format(format!("the gemma4 vocabulary has no {piece} marker"))
        })
    }

    pub fn is_marker(&self, id: i32) -> bool {
        self.special.binary_search(&id).is_ok()
    }

    /// Append the tokens of plain text. Marker spellings in it stay text, so
    /// quoted or hostile content can never open a turn or a tool call.
    pub fn encode_text(&self, text: &str, scratch: &mut Gemma4EncodeScratch, out: &mut Vec<i32>) {
        let mut rest = text;
        while let Some(first) = rest.as_bytes().first() {
            // Newline runs are encoded apart from the text around them.
            let newlines = *first == b'\n';
            let end = rest.bytes().position(|b| (b == b'\n') != newlines).unwrap_or(rest.len());
            let (word, tail) = rest.split_at(end);
            rest = tail;
            if newlines {
                if let Some(id) = self.token_id(word) {
                    out.push(id);
                    continue;
                }
            }
            self.encode_word(word, scratch, out);
        }
    }

    fn encode_word(&self, word: &str, scratch: &mut Gemma4EncodeScratch, out: &mut Vec<i32>) {
        let Gemma4EncodeScratch { escaped, symbols, queue } = scratch;
        escaped.clear();
        escaped.extend(word.chars().map(|c| if c == ' ' { '\u{2581}' } else { c }));
        symbols.clear();
        let mut push = |id| symbols.push(Symbol { id, prev: 0, next: 0 });
        let mut utf8 = [0; 4];
        for c in escaped.chars() {
            let piece: &str = c.encode_utf8(&mut utf8);
            match self.ids.get(piece) {
                Some(&id) => push(id),
                None => piece.bytes().for_each(|b| push(self.bytes[usize::from(b)])),
            }
        }
        let count = symbols.len() as u32;
        for (i, symbol) in symbols.iter_mut().enumerate() {
            let i = i as u32;
            symbol.prev = i.checked_sub(1).unwrap_or(NONE);
            symbol.next = if i + 1 < count { i + 1 } else { NONE };
        }
        queue.clear();
        // The queue orders by merge rank, then by position from the left.
        let offer = |queue: &mut BinaryHeap<_>, symbols: &[Symbol], left: u32, right: u32| {
            if left == NONE || right == NONE {
                return;
            }
            let pair = (symbols[left as usize].id, symbols[right as usize].id);
            if let Some(&(rank, _)) = self.merges.get(&pair) {
                queue.push(Reverse((rank, left, right, pair.1)));
            }
        };
        for right in 1..count {
            offer(queue, symbols, right - 1, right);
        }
        while let Some(Reverse((rank, left, right, right_id))) = queue.pop() {
            let (l, r) = (symbols[left as usize], symbols[right as usize]);
            // A neighbour may have merged since this pair was offered.
            if l.id < 0 || r.id != right_id || l.next != right {
                continue;
            }
            let Some(&(now, merged)) = self.merges.get(&(l.id, r.id)) else { continue };
            if now != rank {
                continue;
            }
            symbols[left as usize] = Symbol { id: merged, prev: l.prev, next: r.next };
            symbols[right as usize].id = -1;
            if r.next != NONE {
                symbols[r.next as usize].prev = left;
            }
            offer(queue, symbols, l.prev, left);
            offer(queue, symbols, left, r.next);
        }
        out.extend(symbols.iter().map(|s| s.id).filter(|&id| id >= 0));
    }

    /// Encode text that spells its markers out, such as a rendered template.
    /// Only for text the application wrote itself.
    pub fn encode_with_markers(&self, text: &str, scratch: &mut Gemma4EncodeScratch, out: &mut Vec<i32>) {
        let mut start = 0;
        let mut at = 0;
        while let Some(open) = text[at..].find('<').map(|i| at + i) {
            let marker = self
                .special
                .iter()
                .map(|&id| (id, &*self.pieces[id as usize]))
                .filter(|(_, piece)| text[open..].starts_with(piece))
                .max_by_key(|(_, piece)| piece.len());
            at = match marker {
                Some((id, piece)) => {
                    self.encode_text(&text[start..open], scratch, out);
                    out.push(id);
                    start = open + piece.len();
                    start
                }
                None => open + 1,
            };
        }
        self.encode_text(&text[start..], scratch, out);
    }

    /// Append the bytes a token stands for; markers append their spelling.
    pub fn decode_into(&self, id: i32, out: &mut Vec<u8>) -> Result<()> {
        let piece = usize::try_from(id)
            .ok()
            .and_then(|id| self.pieces.get(id))
            .ok_or_else(|| LlamaError::format(format!("token {id} is outside the vocabulary")))?;
        decode_piece_into(piece, out);
        Ok(())
    }

    pub fn decode(&self, ids: &[i32]) -> Result<String> {
        let mut bytes = Vec::with_capacity(ids.len() * 4);
        for &id in ids {
            self.decode_into(id, &mut bytes)?;
        }
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }
}

/// Append the bytes a vocabulary piece stands for.
pub(crate) fn decode_piece_into(piece: &str, out: &mut Vec<u8>) {
    if let Some(byte) = piece.strip_prefix("<0x").and_then(|hex| hex.strip_suffix('>')) {
        if let Ok(byte) = u8::from_str_radix(byte, 16) {
            out.push(byte);
            return;
        }
    }
    let mut utf8 = [0; 4];
    for c in piece.chars() {
        let c = if c == '\u{2581}' { ' ' } else { c };
        out.extend_from_slice(c.encode_utf8(&mut utf8).as_bytes());
    }
}

// ---- Turn format ----

/// A tool argument, response or schema value.
#[derive(Clone, Debug, PartialEq)]
pub enum Gemma4Value {
    Null,
    Bool(bool),
    /// The number as it was spelled.
    Number(String),
    Text(String),
    List(Vec<Gemma4Value>),
    Map(Vec<(String, Gemma4Value)>),
}

impl Gemma4Value {
    pub fn get(&self, key: &str) -> Option<&Gemma4Value> {
        match self {
            Self::Map(entries) => entries.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    fn text(&self) -> Option<&str> {
        match self {
            Self::Text(text) => Some(text),
            _ => None,
        }
    }

    /// Map entries in the template's order: by key, ignoring case.
    fn sorted(&self) -> Vec<(&str, &Gemma4Value)> {
        let Self::Map(entries) = self else { return Vec::new() };
        let mut entries: Vec<_> = entries.iter().map(|(k, v)| (k.as_str(), v)).collect();
        entries.sort_by_cached_key(|(key, _)| key.to_lowercase());
        entries
    }

    pub fn write_json(&self, out: &mut String) {
        let string = |text: &str, out: &mut String| {
            out.push('"');
            for c in text.chars() {
                match c {
                    '"' => out.push_str("\\\""),
                    '\\' => out.push_str("\\\\"),
                    '\n' => out.push_str("\\n"),
                    c if c < ' ' => out.push_str(&format!("\\u{:04x}", c as u32)),
                    c => out.push(c),
                }
            }
            out.push('"');
        };
        match self {
            Self::Null => out.push_str("null"),
            Self::Bool(value) => out.push_str(if *value { "true" } else { "false" }),
            Self::Number(value) => out.push_str(value),
            Self::Text(text) => string(text, out),
            Self::List(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    item.write_json(out);
                }
                out.push(']');
            }
            Self::Map(entries) => {
                out.push('{');
                for (i, (key, value)) in entries.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    string(key, out);
                    out.push(':');
                    value.write_json(out);
                }
                out.push('}');
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Gemma4Tool {
    pub name: String,
    pub description: String,
    /// JSON schema of the arguments, `Null` for a tool without any.
    pub parameters: Gemma4Value,
}

/// A call the model made, or the answer to one.
#[derive(Clone, Debug, PartialEq)]
pub struct Gemma4ToolCall {
    pub name: String,
    pub value: Gemma4Value,
}

#[derive(Clone, Debug)]
pub enum Gemma4Part {
    Text(String),
    /// A picture, by its index in the caller's list.
    Image(usize),
}

#[derive(Clone, Debug)]
pub enum Gemma4Message {
    User(Vec<Gemma4Part>),
    Model {
        text: String,
        calls: Vec<Gemma4ToolCall>,
        /// The answers to `calls`, in the same order.
        responses: Vec<Gemma4ToolCall>,
    },
}

#[derive(Clone, Debug, Default)]
pub struct Gemma4Chat {
    pub system: String,
    pub tools: Vec<Gemma4Tool>,
    pub messages: Vec<Gemma4Message>,
    /// Let the model reason before it answers. Off for reactive turns.
    pub thinking: bool,
}

/// A stretch of a rendered prompt.
#[derive(Clone, Debug, PartialEq)]
pub enum Gemma4Span {
    Tokens(Vec<i32>),
    Image(usize),
}

struct PromptWriter<'a> {
    tokenizer: &'a Gemma4Tokenizer,
    scratch: Gemma4EncodeScratch,
    /// Text since the last marker; encoded as one stretch.
    text: String,
    tokens: Vec<i32>,
    spans: Vec<Gemma4Span>,
}

impl PromptWriter<'_> {
    fn flush(&mut self) {
        self.tokenizer.encode_text(&self.text, &mut self.scratch, &mut self.tokens);
        self.text.clear();
    }

    fn marker(&mut self, piece: &str) -> Result<()> {
        let id = self.tokenizer.marker(piece)?;
        self.flush();
        self.tokens.push(id);
        Ok(())
    }

    fn image(&mut self, index: usize) -> Result<()> {
        self.marker("<|image>")?;
        self.spans.push(Gemma4Span::Tokens(std::mem::take(&mut self.tokens)));
        self.spans.push(Gemma4Span::Image(index));
        self.marker("<image|>")
    }

    fn quoted(&mut self, text: &str) -> Result<()> {
        self.marker("<|\"|>")?;
        self.text.push_str(text);
        self.marker("<|\"|>")
    }

    fn list<T>(&mut self, items: &[T], mut item: impl FnMut(&mut Self, &T) -> Result<()>) -> Result<()> {
        self.text.push('[');
        for (i, value) in items.iter().enumerate() {
            if i > 0 {
                self.text.push(',');
            }
            item(self, value)?;
        }
        self.text.push(']');
        Ok(())
    }

    fn value(&mut self, value: &Gemma4Value, quote_keys: bool) -> Result<()> {
        match value {
            Gemma4Value::Null => self.text.push_str("null"),
            Gemma4Value::Bool(value) => self.text.push_str(if *value { "true" } else { "false" }),
            Gemma4Value::Number(value) => self.text.push_str(value),
            Gemma4Value::Text(text) => self.quoted(text)?,
            Gemma4Value::List(items) => self.list(items, |w, item| w.value(item, quote_keys))?,
            Gemma4Value::Map(_) => {
                self.text.push('{');
                self.entries(value, quote_keys)?;
                self.text.push('}');
            }
        }
        Ok(())
    }

    fn entries(&mut self, map: &Gemma4Value, quote_keys: bool) -> Result<()> {
        for (i, (key, value)) in map.sorted().into_iter().enumerate() {
            if i > 0 {
                self.text.push(',');
            }
            if quote_keys {
                self.quoted(key)?;
            } else {
                self.text.push_str(key);
            }
            self.text.push(':');
            self.value(value, quote_keys)?;
        }
        Ok(())
    }

    fn upper(&mut self, value: &Gemma4Value) -> Result<()> {
        match value {
            Gemma4Value::Text(text) => self.quoted(&text.to_uppercase()),
            Gemma4Value::List(items) => self.list(items, |w, item| w.upper(item)),
            _ => Err(LlamaError::unsupported("a tool schema type must be a name or a list of names")),
        }
    }

    /// The `name:{...}` list of a schema's properties.
    fn properties(&mut self, properties: &Gemma4Value) -> Result<()> {
        for (i, (name, schema)) in properties.sorted().into_iter().enumerate() {
            if i > 0 {
                self.text.push(',');
            }
            self.text.push_str(name);
            self.text.push_str(":{");
            if let Some(text) = schema.get("description").and_then(Gemma4Value::text).filter(|t| !t.is_empty()) {
                self.text.push_str("description:");
                self.quoted(text)?;
                self.text.push(',');
            }
            let kind = schema
                .get("type")
                .and_then(Gemma4Value::text)
                .ok_or_else(|| LlamaError::unsupported(format!("tool parameter {name} has no type name")))?
                .to_uppercase();
            match kind.as_str() {
                "STRING" => {
                    if let Some(values) = schema.get("enum") {
                        self.text.push_str("enum:");
                        self.value(values, true)?;
                        self.text.push(',');
                    }
                }
                "ARRAY" => {
                    if let Some(items) = schema.get("items").filter(|items| !items.sorted().is_empty()) {
                        self.text.push_str("items:{");
                        self.items(items)?;
                        self.text.push_str("},");
                    }
                }
                _ => {}
            }
            if schema.get("nullable") == Some(&Gemma4Value::Bool(true)) {
                self.text.push_str("nullable:true,");
            }
            if kind == "OBJECT" {
                self.text.push_str("properties:{");
                if let Some(nested) = schema.get("properties") {
                    self.properties(nested)?;
                }
                self.text.push_str("},");
                self.required(schema)?;
            }
            self.text.push_str("type:");
            self.quoted(&kind)?;
            self.text.push('}');
        }
        Ok(())
    }

    fn items(&mut self, items: &Gemma4Value) -> Result<()> {
        let entries = items.sorted().into_iter().filter(|(_, value)| **value != Gemma4Value::Null);
        for (i, (key, value)) in entries.enumerate() {
            if i > 0 {
                self.text.push(',');
            }
            self.text.push_str(key);
            self.text.push(':');
            match key {
                "properties" => {
                    self.text.push('{');
                    self.properties(value)?;
                    self.text.push('}');
                }
                "type" => self.upper(value)?,
                _ => self.value(value, true)?,
            }
        }
        Ok(())
    }

    fn required(&mut self, schema: &Gemma4Value) -> Result<()> {
        if let Some(required @ Gemma4Value::List(names)) = schema.get("required") {
            if !names.is_empty() {
                self.text.push_str("required:");
                self.value(required, true)?;
                self.text.push(',');
            }
        }
        Ok(())
    }

    fn tool(&mut self, tool: &Gemma4Tool) -> Result<()> {
        self.marker("<|tool>")?;
        self.text.push_str("declaration:");
        self.text.push_str(&tool.name);
        self.text.push_str("{description:");
        self.quoted(&tool.description)?;
        if !tool.parameters.sorted().is_empty() {
            self.text.push_str(",parameters:{");
            if let Some(properties) = tool.parameters.get("properties").filter(|p| !p.sorted().is_empty()) {
                self.text.push_str("properties:{");
                self.properties(properties)?;
                self.text.push_str("},");
            }
            self.required(&tool.parameters)?;
            self.text.push_str("type:");
            self.quoted("OBJECT")?;
            self.text.push('}');
        }
        self.text.push('}');
        self.marker("<tool|>")
    }

    fn call(&mut self, open: &str, kind: &str, close: &str, call: &Gemma4ToolCall) -> Result<()> {
        self.marker(open)?;
        self.text.push_str(kind);
        self.text.push_str(&call.name);
        self.text.push('{');
        match &call.value {
            Gemma4Value::Map(_) => self.entries(&call.value, false)?,
            value if kind == "response:" => {
                self.text.push_str("value:");
                self.value(value, false)?;
            }
            Gemma4Value::Null => {}
            _ => return Err(LlamaError::format("tool call arguments must be a map")),
        }
        self.text.push('}');
        self.marker(close)
    }
}

impl Gemma4Chat {
    /// The prompt of the next model turn.
    pub fn render(&self, tokenizer: &Gemma4Tokenizer) -> Result<Vec<Gemma4Span>> {
        let mut w = PromptWriter {
            tokenizer,
            scratch: Gemma4EncodeScratch::default(),
            text: String::new(),
            tokens: vec![tokenizer.bos],
            spans: Vec::new(),
        };
        let system = self.system.trim();
        if self.thinking || !self.tools.is_empty() || !system.is_empty() {
            w.marker("<|turn>")?;
            w.text.push_str("system\n");
            if self.thinking {
                w.marker("<|think|>")?;
                w.text.push('\n');
            }
            w.text.push_str(system);
            for tool in &self.tools {
                w.tool(tool)?;
            }
            w.marker("<turn|>")?;
            w.text.push('\n');
        }
        let is_model = |m: Option<&Gemma4Message>| matches!(m, Some(Gemma4Message::Model { .. }));
        for (i, message) in self.messages.iter().enumerate() {
            let next = self.messages.get(i + 1);
            match message {
                Gemma4Message::User(parts) => {
                    w.marker("<|turn>")?;
                    w.text.push_str("user\n");
                    for part in parts {
                        match part {
                            Gemma4Part::Text(text) => w.text.push_str(text.trim()),
                            Gemma4Part::Image(index) => w.image(*index)?,
                        }
                    }
                    w.marker("<turn|>")?;
                    w.text.push('\n');
                }
                Gemma4Message::Model { text, calls, responses } => {
                    if i == 0 || !is_model(self.messages.get(i - 1)) {
                        w.marker("<|turn>")?;
                        w.text.push_str("model\n");
                    }
                    for call in calls {
                        w.call("<|tool_call>", "call:", "<tool_call|>", call)?;
                    }
                    for response in responses {
                        w.call("<|tool_response>", "response:", "<tool_response|>", response)?;
                    }
                    let text = text.trim();
                    w.text.push_str(text);
                    if is_model(next) {
                        // The turn goes on: more text or calls, or the answers.
                    } else if !calls.is_empty() && responses.is_empty() {
                        w.marker("<|tool_response>")?;
                    } else if responses.is_empty() || !text.is_empty() || next.is_some() {
                        w.marker("<turn|>")?;
                        w.text.push('\n');
                    }
                }
            }
        }
        match self.messages.last() {
            // The turn is still open after a tool answered, unless text ended it.
            Some(Gemma4Message::Model { text, responses, .. }) if !responses.is_empty() && text.trim().is_empty() => {
                if self.thinking {
                    w.marker("<|channel>")?;
                    w.text.push_str("thought\n");
                }
            }
            Some(Gemma4Message::Model { calls, responses, .. }) if !calls.is_empty() && responses.is_empty() => {}
            _ => {
                w.marker("<|turn>")?;
                w.text.push_str("model\n");
                if tokenizer.empty_thought && !self.thinking {
                    w.marker("<|channel>")?;
                    w.text.push_str("thought\n");
                    w.marker("<channel|>")?;
                }
            }
        }
        w.flush();
        w.spans.push(Gemma4Span::Tokens(w.tokens));
        Ok(w.spans)
    }
}

/// What the model said in one turn.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Gemma4Reply {
    pub text: String,
    pub thought: String,
    pub calls: Vec<Gemma4ToolCall>,
}

impl Gemma4Reply {
    /// Split generated tokens into answer, reasoning and tool calls. `prompt` is
    /// what the tokens continue: it can end inside a thought, which the reply
    /// then starts in. Fails on a call that is cut off or does not parse.
    pub fn parse(tokenizer: &Gemma4Tokenizer, prompt: &[Gemma4Span], ids: &[i32]) -> Result<Self> {
        let markers = ["<|channel>", "<channel|>", "<|tool_call>", "<tool_call|>", "<turn|>", "<|tool_response>"];
        let mut marker_ids = [0; 6];
        for (id, piece) in marker_ids.iter_mut().zip(markers) {
            *id = tokenizer.marker(piece)?;
        }
        let [open_thought, close_thought, open_call, close_call, end_turn, open_response] = marker_ids;
        let mut reply = Self::default();
        let mut text = Vec::new();
        let mut thought = Vec::new();
        let mut call: Option<Vec<i32>> = None;
        let prompt_ids = prompt.iter().rev().filter_map(|span| match span {
            Gemma4Span::Tokens(ids) => Some(ids.iter().rev()),
            Gemma4Span::Image(_) => None,
        });
        let continues_thought =
            prompt_ids.flatten().find(|&&id| id == open_thought || id == close_thought) == Some(&open_thought);
        let mut in_thought = continues_thought;
        for &id in ids {
            if id == end_turn || id == open_response {
                break;
            }
            if let Some(tokens) = call.as_mut() {
                if id == close_call {
                    reply.calls.push(parse_tool_call(tokenizer, tokens)?);
                    call = None;
                } else {
                    tokens.push(id);
                }
            } else if id == open_call {
                call = Some(Vec::new());
            } else if id == open_thought || id == close_thought {
                in_thought = id == open_thought;
            } else {
                tokenizer.decode_into(id, if in_thought { &mut thought } else { &mut text })?;
            }
        }
        if call.is_some() {
            return Err(LlamaError::format("the reply ends inside a tool call"));
        }
        let thought = String::from_utf8_lossy(&thought);
        // The channel name, which a continued thought has in the prompt.
        let named = if continues_thought { None } else { thought.strip_prefix("thought\n") };
        reply.thought = named.unwrap_or(&thought).trim().to_owned();
        reply.text = String::from_utf8_lossy(&text).trim().to_owned();
        Ok(reply)
    }
}

/// Parse `call:name{key:value,...}`. Strings sit between quote markers, so
/// their contents never need escaping.
fn parse_tool_call(tokenizer: &Gemma4Tokenizer, ids: &[i32]) -> Result<Gemma4ToolCall> {
    let quote = tokenizer.marker("<|\"|>")?;
    // Alternating runs of syntax and string contents.
    let mut runs = Vec::new();
    for run in ids.split(|&id| id == quote) {
        runs.push(tokenizer.decode(run)?);
    }
    let mut parser = CallParser { runs: &runs, run: 0, at: 0 };
    let head = parser.word(&['{'])?;
    let name = head
        .strip_prefix("call:")
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .ok_or_else(|| LlamaError::format(format!("not a tool call: {head:?}")))?
        .to_owned();
    let value = parser.value()?;
    if parser.peek().is_some() || parser.run + 1 < runs.len() {
        return Err(LlamaError::format("text after the tool call arguments"));
    }
    Ok(Gemma4ToolCall { name, value })
}

struct CallParser<'a> {
    runs: &'a [String],
    run: usize,
    at: usize,
}

impl<'a> CallParser<'a> {
    fn rest(&self) -> &'a str {
        &self.runs[self.run][self.at..]
    }

    /// The next syntax character, `None` at a string or at the end.
    fn peek(&mut self) -> Option<char> {
        let rest = self.rest();
        self.at += rest.len() - rest.trim_start().len();
        self.rest().chars().next()
    }

    fn expect(&mut self, c: char) -> Result<()> {
        if self.peek() != Some(c) {
            return Err(LlamaError::format(format!("tool call: expected {c:?} before {:?}", self.rest())));
        }
        self.at += c.len_utf8();
        Ok(())
    }

    /// Unquoted text up to one of `ends`.
    fn word(&mut self, ends: &[char]) -> Result<&'a str> {
        let rest = self.rest();
        let end = rest.find(|c| ends.contains(&c)).ok_or_else(|| {
            LlamaError::format(format!("tool call: unfinished {rest:?}"))
        })?;
        self.at += end;
        Ok(rest[..end].trim())
    }

    fn string(&mut self) -> Result<String> {
        if self.run + 2 >= self.runs.len() {
            return Err(LlamaError::format("tool call: unfinished string"));
        }
        let text = self.runs[self.run + 1].clone();
        self.run += 2;
        self.at = 0;
        Ok(text)
    }

    fn value(&mut self) -> Result<Gemma4Value> {
        match self.peek() {
            None => self.string().map(Gemma4Value::Text),
            Some('{') => {
                self.expect('{')?;
                let mut entries = Vec::new();
                while self.peek() != Some('}') {
                    if !entries.is_empty() {
                        self.expect(',')?;
                    }
                    let key = match self.peek() {
                        None => self.string()?,
                        Some(_) => self.word(&[':'])?.to_owned(),
                    };
                    self.expect(':')?;
                    entries.push((key, self.value()?));
                }
                self.expect('}')?;
                Ok(Gemma4Value::Map(entries))
            }
            Some('[') => {
                self.expect('[')?;
                let mut items = Vec::new();
                while self.peek() != Some(']') {
                    if !items.is_empty() {
                        self.expect(',')?;
                    }
                    items.push(self.value()?);
                }
                self.expect(']')?;
                Ok(Gemma4Value::List(items))
            }
            Some(_) => match self.word(&[',', '}', ']'])? {
                "null" => Ok(Gemma4Value::Null),
                "true" => Ok(Gemma4Value::Bool(true)),
                "false" => Ok(Gemma4Value::Bool(false)),
                number if is_json_number(number) => Ok(Gemma4Value::Number(number.to_owned())),
                other => Err(LlamaError::format(format!("tool call: {other:?} is not a value"))),
            },
        }
    }
}

fn is_json_number(text: &str) -> bool {
    let digits = text.strip_prefix('-').unwrap_or(text);
    digits.starts_with(|c: char| c.is_ascii_digit())
        && digits.ends_with(|c: char| c.is_ascii_digit())
        && !(digits.len() > 1 && digits.starts_with('0') && digits.as_bytes()[1].is_ascii_digit())
        && digits.bytes().all(|b| b.is_ascii_digit() || matches!(b, b'.' | b'e' | b'E' | b'+' | b'-'))
        && text.parse::<f64>().is_ok_and(f64::is_finite)
}

// ---- Audio ----

/// Input rate of [`Gemma4AudioProjector`].
pub const GEMMA4_AUDIO_SAMPLE_RATE: u32 = 16_000;

/// The audio half (projector `gemma4a`) of an E4B mmproj file.
///
/// Opening it checks the whole layout below; [`Self::encode`] then refuses,
/// because the encoder itself is not implemented.
///
/// Dimensions are in GGUF order, `d` is the width, `f` the MLP width and `h`
/// the head width:
/// - log-mel frames of 128 bands enter `a.conv1d.0` `[3, 3, 1, 128]` and
///   `a.conv1d.1` `[3, 3, 128, 32]`, both of stride 2 with a `.norm`, then
///   `a.input_projection` `[32 * 128 / 4, d]`;
/// - each `a.blk.N` holds a half step MLP (`ffn_norm`, `ffn_up` `[d, f]`,
///   `ffn_down` `[f, d]`, `ffn_post_norm`), relative attention
///   (`attn_pre_norm`, `attn_{q,k,v,out,k_rel}` `[d, d]`, `per_dim_scale`
///   `[h]`, `attn_post_norm`), a convolution (`norm_conv`, `conv_pw1`
///   `[d, 2d]`, `conv_dw` `[5, d]`, `conv_norm`, `conv_pw2` `[d, d]`), the
///   second MLP (the same names ending in `_1`) and `ln2`;
/// - every matrix but `attn_k_rel` has scalar `input_min`, `input_max`,
///   `output_min` and `output_max` clamps;
/// - `a.pre_encode.out` `[d, p]` with a bias and `mm.a.input_projection`
///   `[p, text width]` end it, at 25 tokens per second of sound.
#[derive(Clone, Debug, PartialEq)]
pub struct Gemma4AudioProjector {
    pub embedding_length: u64,
    pub feed_forward_length: u64,
    pub block_count: u64,
    pub head_count: u64,
    pub mel_bands: u64,
    /// Width of the text model the rows are for.
    pub projection_length: u64,
}

impl Gemma4AudioProjector {
    pub fn from_gguf(gguf: &GgufFile) -> Result<Self> {
        let kind = gguf.require_value("clip.audio.projector_type")?.as_string();
        if kind.map(|kind| kind.as_bytes()) != Some(b"gemma4a") {
            return Err(LlamaError::unsupported("clip.audio.projector_type is not 'gemma4a'"));
        }
        let number = |key: &str| {
            gguf.require_value(key)?
                .as_u64()
                .filter(|&n| n > 0)
                .ok_or_else(|| LlamaError::format(format!("{key} is not a positive integer")))
        };
        let projector = Self {
            embedding_length: number("clip.audio.embedding_length")?,
            feed_forward_length: number("clip.audio.feed_forward_length")?,
            block_count: number("clip.audio.block_count")?,
            head_count: number("clip.audio.attention.head_count")?,
            mel_bands: number("clip.audio.num_mel_bins")?,
            projection_length: number("clip.audio.projection_dim")?,
        };
        check_ranges("gemma4a", [
            ("embedding_length", projector.embedding_length, 1..=MAX_WIDTH),
            ("feed_forward_length", projector.feed_forward_length, 1..=MAX_WIDTH),
            ("block_count", projector.block_count, 1..=MAX_LAYERS),
            ("num_mel_bins", projector.mel_bands, 1..=MAX_WIDTH),
            ("projection_dim", projector.projection_length, 1..=MAX_WIDTH),
        ])?;
        if projector.embedding_length % projector.head_count != 0 {
            return Err(LlamaError::format("the gemma4a width does not split into its heads"));
        }
        let hidden = gguf.require_tensor("a.pre_encode.out.bias")?.dimensions.first().copied().unwrap_or(0);
        let shapes = projector.tensor_shapes(hidden);
        for (name, shape) in &shapes {
            let tensor = gguf.require_tensor(name)?;
            if tensor.dimensions != *shape {
                return Err(LlamaError::format(format!(
                    "tensor {name} has shape {:?}, expected {shape:?}",
                    tensor.dimensions
                )));
            }
        }
        for tensor in &gguf.tensors {
            let is_audio = tensor.name.starts_with("a.") || tensor.name.starts_with("mm.a.");
            if is_audio && !shapes.contains_key(&tensor.name) {
                return Err(LlamaError::unsupported(format!("unknown gemma4a tensor {}", tensor.name)));
            }
        }
        Ok(projector)
    }

    fn tensor_shapes(&self, hidden: u64) -> BTreeMap<String, Vec<u64>> {
        let (d, f, head) = (self.embedding_length, self.feed_forward_length, self.embedding_length / self.head_count);
        let mut shapes: BTreeMap<String, Vec<u64>> = [
            ("a.conv1d.0.weight", vec![3, 3, 1, 128]),
            ("a.conv1d.0.norm.weight", vec![128]),
            ("a.conv1d.1.weight", vec![3, 3, 128, 32]),
            ("a.conv1d.1.norm.weight", vec![32]),
            ("a.input_projection.weight", vec![32 * self.mel_bands / 4, d]),
            ("a.pre_encode.out.weight", vec![d, hidden]),
            ("a.pre_encode.out.bias", vec![hidden]),
            ("mm.a.input_projection.weight", vec![hidden, self.projection_length]),
        ]
        .into_iter()
        .map(|(name, shape)| (name.to_string(), shape))
        .collect();
        for block in 0..self.block_count {
            let mut add = |suffix: &str, shape: Vec<u64>| shapes.insert(format!("a.blk.{block}.{suffix}"), shape);
            for norm in [
                "ffn_norm", "ffn_post_norm", "ffn_norm_1", "ffn_post_norm_1", "attn_pre_norm", "attn_post_norm",
                "norm_conv", "conv_norm", "ln2",
            ] {
                add(&format!("{norm}.weight"), vec![d]);
            }
            add("per_dim_scale.weight", vec![head]);
            add("conv_dw.weight", vec![5, d]);
            add("attn_k_rel.weight", vec![d, d]);
            for (linear, shape) in [
                ("ffn_up", [d, f]), ("ffn_down", [f, d]), ("ffn_up_1", [d, f]), ("ffn_down_1", [f, d]),
                ("attn_q", [d, d]), ("attn_k", [d, d]), ("attn_v", [d, d]), ("attn_out", [d, d]),
                ("conv_pw1", [d, 2 * d]), ("conv_pw2", [d, d]),
            ] {
                add(&format!("{linear}.weight"), shape.to_vec());
                for range in ["input_min", "input_max", "output_min", "output_max"] {
                    add(&format!("{linear}.{range}"), vec![1]);
                }
            }
        }
        shapes
    }

    /// Rows for the text model from mono samples at
    /// [`GEMMA4_AUDIO_SAMPLE_RATE`]. Always an error for now.
    pub fn encode(&self, _samples: &[f32]) -> Result<Vec<f32>> {
        Err(LlamaError::unsupported("the gemma4a audio encoder is not implemented; transcribe speech to text first"))
    }
}

// ---- Session input ----

/// Vision tower output for one picture.
#[derive(Clone, Debug)]
pub struct Gemma4Image {
    pub embeddings: Vec<f32>,
    pub tokens_w: usize,
    pub tokens_h: usize,
}

impl LlamaSession {
    /// Append a rendered prompt; its image spans index into `images`.
    pub fn append_gemma4_prompt(&mut self, spans: &[Gemma4Span], images: &[Gemma4Image]) -> Result<()> {
        self.model().require_gemma4()?;
        for span in spans {
            match span {
                Gemma4Span::Tokens(ids) => self.append_tokens(ids)?,
                Gemma4Span::Image(index) => {
                    let image = images
                        .get(*index)
                        .ok_or_else(|| LlamaError::format(format!("the prompt names picture {index} of {}", images.len())))?;
                    self.append_image_embeddings(&image.embeddings, image.tokens_w, image.tokens_h)?;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::gemma4_runtime::Gemma4CpuReference;
    use crate::model::Gemma4RopeClass;
    use makepad_ai_loader::formats::gguf_write::{self, TensorSpec};
    use makepad_ai_loader::quant::quantize_q8_0_block;
    use crate::gguf::{GgufKeyValue, GgufString};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU32, Ordering};

    pub(crate) struct TempFile(pub PathBuf);

    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    pub(crate) fn temp_path(kind: &str) -> TempFile {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        TempFile(std::env::temp_dir().join(format!("mini-gemma4-{kind}-{}-{n}.gguf", std::process::id())))
    }

    /// Two windowed layers, a global one, and for the dense model a windowed
    /// and a global layer that share the keys of layers 1 and 2.
    pub(crate) fn mini_config(moe: bool) -> Gemma4Config {
        let sliding = if moe { vec![true, false, true] } else { vec![true, true, false, true, false] };
        Gemma4Config {
            block_count: sliding.len() as u32,
            context_length: 256,
            embedding_length: 64,
            feed_forward_length: 96,
            head_count: 2,
            head_count_kv: if moe { vec![2, 1, 2] } else { vec![1; 5] },
            rms_epsilon: 1e-6,
            sliding,
            sliding_class: Gemma4RopeClass { head_dim: 256, freq_base: 1e4, window: Some(4) },
            global_class: Gemma4RopeClass { head_dim: 512, freq_base: 1e6, window: None },
            shared_kv_layers: if moe { 0 } else { 2 },
            per_layer_embedding_length: if moe { 0 } else { 32 },
            final_logit_softcap: Some(30.0),
            expert_count: if moe { 16 } else { 0 },
            expert_used_count: if moe { 4 } else { 0 },
            expert_feed_forward_length: if moe { 64 } else { 0 },
        }
    }

    const MARKERS: [&str; 19] = [
        "<pad>", "<eos>", "<bos>", "<unk>", "<|turn>", "<turn|>", "<|think|>", "<|channel>", "<channel|>",
        "<|tool>", "<tool|>", "<|tool_call>", "<tool_call|>", "<|tool_response>", "<tool_response|>", "<|\"|>",
        "<|image>", "<|image|>", "<image|>",
    ];

    fn vocabulary() -> (Vec<String>, Vec<i32>, Vec<String>) {
        let mut tokens: Vec<String> = MARKERS.iter().map(|t| t.to_string()).collect();
        let mut types = vec![CONTROL_TOKEN; MARKERS.len()];
        types[1] = 1;
        tokens.extend((0..256).map(|b| format!("<0x{b:02X}>")));
        types.resize(tokens.len(), 6);
        tokens.extend((b' '..=b'~').map(|b| (b as char).to_string().replace(' ', "\u{2581}")));
        tokens.extend(["\n", "\n\n", "he", "ll", "llo", "hello", "\u{2581}w", "ld"].map(String::from));
        types.resize(tokens.len(), 1);
        let merges = ["h e", "l l", "ll o", "he llo", "\u{2581} w", "l d", "\n \n"].map(String::from).to_vec();
        (tokens, types, merges)
    }

    fn mini_metadata(c: &Gemma4Config) -> Vec<GgufKeyValue> {
        let (tokens, types, merges) = vocabulary();
        let string = |s: &str| GgufString::new(s.as_bytes().to_vec());
        let strings = |v: Vec<String>| GgufValue::Array(GgufArray::String(v.iter().map(|s| string(s)).collect()));
        let mut kv = vec![("general.architecture", GgufValue::String(string("gemma4")))];
        let model = |suffix: &'static str, value| (suffix, value);
        for (key, n) in [
            ("gemma4.block_count", c.block_count),
            ("gemma4.context_length", c.context_length),
            ("gemma4.embedding_length", c.embedding_length),
            ("gemma4.feed_forward_length", c.feed_forward_length),
            ("gemma4.attention.head_count", c.head_count),
            ("gemma4.attention.sliding_window", c.sliding_class.window.unwrap()),
            ("gemma4.attention.key_length", c.global_class.head_dim),
            ("gemma4.attention.value_length", c.global_class.head_dim),
            ("gemma4.rope.dimension_count", c.global_class.head_dim),
            ("gemma4.attention.key_length_swa", c.sliding_class.head_dim),
            ("gemma4.attention.value_length_swa", c.sliding_class.head_dim),
            ("gemma4.rope.dimension_count_swa", c.sliding_class.head_dim),
            ("gemma4.attention.shared_kv_layers", c.shared_kv_layers),
            ("gemma4.embedding_length_per_layer_input", c.per_layer_embedding_length),
            ("tokenizer.ggml.bos_token_id", 2),
            ("tokenizer.ggml.eos_token_id", 5),
            ("tokenizer.ggml.padding_token_id", 0),
        ] {
            kv.push(model(key, GgufValue::Uint32(n)));
        }
        if c.is_moe() {
            kv.push(("gemma4.expert_count", GgufValue::Uint32(c.expert_count)));
            kv.push(("gemma4.expert_used_count", GgufValue::Uint32(c.expert_used_count)));
            kv.push(("gemma4.expert_feed_forward_length", GgufValue::Uint32(c.expert_feed_forward_length)));
        }
        kv.push(("gemma4.attention.layer_norm_rms_epsilon", GgufValue::Float32(c.rms_epsilon)));
        kv.push(("gemma4.rope.freq_base", GgufValue::Float32(c.global_class.freq_base)));
        kv.push(("gemma4.rope.freq_base_swa", GgufValue::Float32(c.sliding_class.freq_base)));
        kv.push(("gemma4.final_logit_softcapping", GgufValue::Float32(c.final_logit_softcap.unwrap())));
        kv.push(("gemma4.attention.sliding_window_pattern", GgufValue::Array(GgufArray::Bool(c.sliding.clone()))));
        kv.push(("gemma4.attention.head_count_kv", if c.is_moe() {
            GgufValue::Array(GgufArray::Int32(c.head_count_kv.iter().map(|&n| n as i32).collect()))
        } else {
            GgufValue::Uint32(c.head_count_kv[0])
        }));
        kv.push(("tokenizer.ggml.model", GgufValue::String(string("gemma4"))));
        kv.push(("tokenizer.ggml.scores", GgufValue::Array(GgufArray::Float32(vec![-1000.0; tokens.len()]))));
        kv.push(("tokenizer.ggml.tokens", strings(tokens)));
        kv.push(("tokenizer.ggml.token_type", GgufValue::Array(GgufArray::Int32(types))));
        kv.push(("tokenizer.ggml.merges", strings(merges)));
        if c.is_moe() {
            let template = r"{{- '<|channel>thought\n<channel|>' -}}";
            kv.push(("tokenizer.chat_template", GgufValue::String(string(template))));
        }
        kv.into_iter().map(|(key, value)| GgufKeyValue { key: key.into(), value }).collect()
    }

    /// The mini file's metadata with one value replaced, and no tensors.
    fn edited_metadata(c: &Gemma4Config, key: &str, value: GgufValue) -> GgufFile {
        let mut kv = mini_metadata(c);
        kv.iter_mut().find(|entry| entry.key == key).unwrap().value = value;
        let file = temp_path("metadata");
        gguf_write::create(&file.0, &kv, &[]).unwrap();
        GgufFile::open(&file.0).unwrap()
    }

    pub(crate) fn write_mini(c: &Gemma4Config, path: &Path, edit: impl Fn(&mut Vec<TensorSpec>)) {
        let kv = mini_metadata(c);
        let vocab = vocabulary().0.len() as u64;
        let mut specs = Vec::new();
        let mut add = |name: String, dimensions: Vec<u64>| {
            let quantized = dimensions.len() > 1
                && !["ffn_gate_inp.weight", "inp_gate.weight", ".proj.weight"].iter().any(|s| name.ends_with(s));
            let tensor_type = if name == GEMMA4_PER_LAYER_MODEL_PROJ {
                TensorType::BF16
            } else if quantized {
                TensorType::Q8_0
            } else {
                TensorType::F32
            };
            specs.push(TensorSpec { name, dimensions, tensor_type });
        };
        for (name, shape) in global_shapes(c, vocab) {
            add(name.into(), shape);
        }
        for layer in 0..c.block_count as usize {
            for (suffix, shape) in layer_shapes(c, layer) {
                add(format!("blk.{layer}.{suffix}"), shape);
            }
        }
        edit(&mut specs);
        let layout = gguf_write::create(path, &kv, &specs).unwrap();
        let mut file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        let mut seed = 0x2f6e_2b1u32;
        for (i, spec) in specs.iter().enumerate() {
            let count = spec.dimensions.iter().product::<u64>() as usize;
            let gain = if spec.name.ends_with("token_embd.weight") { 0.2 } else { 2.0 / (spec.dimensions[0] as f32).sqrt() };
            let values: Vec<f32> = (0..count)
                .map(|i| {
                    seed ^= seed << 13;
                    seed ^= seed >> 17;
                    seed ^= seed << 5;
                    let noise = seed as i32 as f32 / 2147483648.0;
                    match spec.name.as_str() {
                        GEMMA4_ROPE_FREQS => if i < count / 4 { 1.0 } else { 1e30 },
                        // Keeps attention scores small enough for an F16 cache.
                        name if name.ends_with("q_norm.weight") || name.ends_with("k_norm.weight") => 0.15 + 0.05 * noise,
                        _ if spec.dimensions.len() == 1 => 0.8 + 0.2 * noise,
                        _ => noise * gain,
                    }
                })
                .collect();
            let bytes: Vec<u8> = match spec.tensor_type {
                TensorType::BF16 => values.iter().flat_map(|v| v.to_le_bytes()[2..].to_vec()).collect(),
                TensorType::Q8_0 => values
                    .chunks_exact(32)
                    .flat_map(|block| {
                        let mut out = [0; 34];
                        quantize_q8_0_block(block, &mut out);
                        out
                    })
                    .collect(),
                _ => values.iter().flat_map(|v| v.to_le_bytes()).collect(),
            };
            gguf_write::write_range(&mut file, &layout, i, 0, &bytes).unwrap();
        }
    }

    fn mini(moe: bool) -> (TempFile, LlamaModel) {
        let path = temp_path(if moe { "moe" } else { "dense" });
        write_mini(&mini_config(moe), &path.0, |_| {});
        let model = LlamaModel::load(&path.0).unwrap();
        (path, model)
    }

    fn argmax(row: &[f32]) -> i32 {
        (0..row.len()).max_by(|&a, &b| row[a].total_cmp(&row[b]).then(b.cmp(&a))).unwrap() as i32
    }

    #[test]
    fn config_and_inventory_read_back() {
        for moe in [false, true] {
            let (_file, model) = mini(moe);
            let c = mini_config(moe);
            assert_eq!(model.require_gemma4().unwrap(), &c);
            let tensors = model.gemma4_tensors().unwrap();
            assert_eq!(tensors.inventory.layers.len(), c.block_count as usize);
            let layout = tensors.weight_layout(false).unwrap();
            let host = layout.host_mmap_bytes().unwrap();
            assert_eq!(host > 0, !moe, "only the per-layer table stays on the host");
            assert_eq!(tensors.weight_layout(true).unwrap().host_mmap_bytes().unwrap(), 0);
            let spec = model.hybrid_decode_spec(64, 1, TensorType::F16, TensorType::F16, TensorType::F32, TensorType::F32);
            assert_eq!(spec.unwrap().layers.len(), c.block_count as usize);
        }
        let c = mini_config(false);
        assert_eq!((0..5).map(|l| c.kv_source_layer(l).unwrap()).collect::<Vec<_>>(), [0, 1, 2, 1, 2]);
    }

    #[test]
    fn inventory_fails_closed() {
        let edits: [(&str, fn(&mut Vec<TensorSpec>)); 7] = [
            // The tokenizer would hand out ids the tables have no row for.
            ("tokens for 100 embedding rows", |s| {
                for t in s.iter_mut().filter(|t| t.name.ends_with("token_embd.weight")) {
                    t.dimensions[1] = 100;
                }
            }),
            ("per_layer_token_embd.weight has shape", |s| {
                s.iter_mut().find(|t| t.name == GEMMA4_PER_LAYER_TOKEN_EMBD).unwrap().dimensions[1] = 100;
            }),
            ("missing blk.2.attn_v.weight", |s| s.retain(|t| t.name != "blk.2.attn_v.weight")),
            ("missing blk.1.post_ffw_norm.weight", |s| s.retain(|t| t.name != "blk.1.post_ffw_norm.weight")),
            ("has shape [64, 256]", |s| {
                s.iter_mut().find(|t| t.name == "blk.0.attn_q.weight").unwrap().dimensions = vec![64, 256];
            }),
            ("is bf16, expected f32", |s| {
                s.iter_mut().find(|t| t.name == "blk.0.attn_norm.weight").unwrap().tensor_type = TensorType::BF16;
            }),
            ("does not know the tensor blk.0.surprise.weight", |s| {
                s.push(TensorSpec {
                    name: "blk.0.surprise.weight".into(), dimensions: vec![8], tensor_type: TensorType::F32,
                });
            }),
        ];
        for (expected, edit) in edits {
            let path = temp_path("broken");
            write_mini(&mini_config(false), &path.0, edit);
            let error = LlamaModel::load(&path.0).unwrap().gemma4_tensors().unwrap_err().to_string();
            assert!(error.to_lowercase().contains(expected), "{error}");
        }
        let path = temp_path("broken");
        write_mini(&mini_config(true), &path.0, |s| s.retain(|t| t.name != "blk.0.attn_v.weight"));
        let error = LlamaModel::load(&path.0).unwrap().gemma4_tensors().unwrap_err().to_string();
        assert!(error.contains("missing blk.0.attn_v.weight"), "{error}");
        for edit in [
            (|c| c.head_count_kv[2] = 3) as fn(&mut Gemma4Config),
            |c| c.shared_kv_layers = c.block_count,
            |c| c.sliding.truncate(2),
            |c| c.rms_epsilon = f32::NAN,
            |c| c.sliding_class.window = Some(0),
        ] {
            let mut c = mini_config(false);
            edit(&mut c);
            assert!(c.validate().is_err(), "{c:?}");
        }
    }

    #[test]
    fn hostile_sizes_are_refused_before_they_allocate() {
        let c = mini_config(true);
        for (key, value) in [
            ("gemma4.block_count", u32::MAX),
            ("gemma4.block_count", 0),
            ("gemma4.context_length", u32::MAX),
            ("gemma4.context_length", i32::MAX as u32),
            ("gemma4.context_length", (1 << 22) + 1),
            ("gemma4.embedding_length", u32::MAX),
            ("gemma4.embedding_length", 0),
            ("gemma4.feed_forward_length", u32::MAX),
            ("gemma4.attention.head_count", 1 << 20),
            ("gemma4.embedding_length_per_layer_input", 1 << 20),
            ("gemma4.expert_count", u32::MAX),
            ("gemma4.expert_feed_forward_length", u32::MAX),
        ] {
            let read = Gemma4Config::from_gguf(&edited_metadata(&c, key, GgufValue::Uint32(value)));
            assert!(read.is_err(), "{key} {value}");
        }
        for value in [f32::NAN, f32::INFINITY, 0.0, -1e-6] {
            let key = "gemma4.attention.layer_norm_rms_epsilon";
            let read = Gemma4Config::from_gguf(&edited_metadata(&c, key, GgufValue::Float32(value)));
            assert!(read.is_err(), "epsilon {value}");
        }
        for (key, value) in [
            ("gemma4.attention.head_count_kv", GgufArray::Int32(vec![1; 1 << 16])),
            ("gemma4.attention.sliding_window_pattern", GgufArray::Bool(vec![true; 2])),
        ] {
            let read = Gemma4Config::from_gguf(&edited_metadata(&c, key, GgufValue::Array(value)));
            assert!(read.unwrap_err().to_string().contains("entries for 3 layers"), "{key}");
        }
    }

    #[test]
    fn reference_decode_is_finite_repeatable_and_allocation_free() {
        for moe in [false, true] {
            let (_file, model) = mini(moe);
            let run = || {
                let mut reference = Gemma4CpuReference::new(&model, 16).unwrap();
                let mut tokens = vec![2];
                while tokens.len() < 10 {
                    let mut next = 0;
                    let allocations = crate::test_alloc::measured(|| {
                        let logits = reference.forward(tokens[tokens.len() - 1]).unwrap();
                        assert!(logits.iter().all(|x| x.is_finite() && x.abs() <= 30.0));
                        next = argmax(logits);
                    });
                    assert_eq!(allocations, 0, "a decode step allocated");
                    tokens.push(next);
                }
                tokens
            };
            assert_eq!(run(), run());
        }
    }

    /// The graph the sessions run, against the reference: prefill in batches,
    /// single steps, and an embedding span.
    #[cfg(target_os = "macos")]
    #[test]
    fn metal_session_matches_the_reference() {
        use crate::LlamaSessionConfig;
        let compare = |got: &[f32], want: &[f32], what: &str| {
            let worst = got.iter().zip(want).map(|(a, b)| (a - b).abs()).fold(0.0, f32::max);
            let range = want.iter().fold(0.0f32, |m, x| m.max(x.abs()));
            assert!(got.iter().all(|x| x.is_finite()), "{what}: not finite");
            assert!(worst <= 0.002 * range, "{what}: off by {worst} in a range of {range}");
        };
        for (moe, ple_in_vram) in [(false, false), (false, true), (true, false)] {
            let (_file, model) = mini(moe);
            let config = LlamaSessionConfig {
                max_context: Some(64),
                prefill_batch_size: 40,
                extra_activation_bytes: 64 << 20,
                ple_in_vram,
                ..Default::default()
            };
            let mut session = LlamaSession::from_model(&model, config).unwrap();
            let mut reference = Gemma4CpuReference::new(&model, 64).unwrap();
            let prompt: Vec<i32> = (0..42).map(|i| (i * 37 + 5) % 300).collect();
            for &id in &prompt {
                reference.forward(id).unwrap();
            }
            // Wide batches route experts through another kernel than narrow ones.
            session.append_tokens(&prompt[..34]).unwrap();
            session.append_tokens(&prompt[34..41]).unwrap();
            session.append_token(prompt[41]).unwrap();
            let what = format!("moe {moe}, table in vram {ple_in_vram}");
            let mut want = reference.forward(7).unwrap().to_vec();
            session.append_token(7).unwrap();
            compare(session.last_logits().unwrap(), &want, &format!("{what}, text"));
            // A mixture model reads a picture in both directions, which one
            // token cannot show; the reference is causal.
            let span = if moe { 1 } else { 6 };
            let embeddings: Vec<f32> = (0..span * 64).map(|i| ((i * 29 % 17) as f32 - 8.0) / 8.0).collect();
            for row in embeddings.chunks_exact(64) {
                want = reference.forward_embedding(row).unwrap().to_vec();
            }
            session.append_image_embeddings(&embeddings, span, 1).unwrap();
            compare(session.last_logits().unwrap(), &want, &format!("{what}, image"));
            for id in [-1, vocabulary().0.len() as i32, i32::MAX] {
                let error = session.append_token(id).unwrap_err().to_string();
                assert!(error.contains("outside the"), "{what}: {error}");
            }
            session.append_token(9).unwrap();
            compare(session.last_logits().unwrap(), reference.forward(9).unwrap(), &format!("{what}, after image"));
            let mut ids = Vec::new();
            let tokenizer = Gemma4Tokenizer::from_gguf(&model.gguf).unwrap();
            tokenizer.encode_text("hello wé", &mut Gemma4EncodeScratch::default(), &mut ids);
            assert_eq!(session.decode_generated(&ids).unwrap(), "hello wé");
        }
    }

    fn tokenizer() -> Gemma4Tokenizer {
        let (_file, model) = mini(false);
        Gemma4Tokenizer::from_gguf(&model.gguf).unwrap()
    }

    #[test]
    fn a_template_with_an_empty_thought_gets_one_when_not_thinking() {
        let (_file, model) = mini(true);
        let t = Gemma4Tokenizer::from_gguf(&model.gguf).unwrap();
        let mut chat = Gemma4Chat {
            messages: vec![Gemma4Message::User(vec![Gemma4Part::Text("hi".into())])],
            ..Default::default()
        };
        for (thinking, end) in [(false, "<|turn>model\n<|channel>thought\n<channel|>"), (true, "<|turn>model\n")] {
            chat.thinking = thinking;
            let spans = chat.render(&t).unwrap();
            let [Gemma4Span::Tokens(ids)] = &spans[..] else { panic!("one span of text") };
            assert!(t.decode(ids).unwrap().ends_with(end));
        }
    }

    #[test]
    fn tokenizer_merges_splits_newlines_and_falls_back_to_bytes() {
        let t = tokenizer();
        let encode = |text: &str| {
            let mut ids = Vec::new();
            t.encode_text(text, &mut Gemma4EncodeScratch::default(), &mut ids);
            assert_eq!(t.decode(&ids).unwrap(), text);
            ids.iter().map(|&id| t.pieces[id as usize].to_string()).collect::<Vec<_>>()
        };
        assert_eq!(encode("hello world"), ["hello", "\u{2581}w", "o", "r", "ld"]);
        assert_eq!(encode("hello\n\nhe\n"), ["hello", "\n\n", "he", "\n"]);
        assert_eq!(encode("é"), ["<0xC3>", "<0xA9>"]);
        assert_eq!(encode("<|turn>")[0], "<", "a spelled marker stays text");
        let mut ids = Vec::new();
        t.encode_with_markers("<|turn>he<turn|>\n<", &mut Gemma4EncodeScratch::default(), &mut ids);
        assert_eq!(ids.len(), 5);
        assert!(t.is_marker(ids[0]) && t.is_marker(ids[2]));
    }

    #[test]
    fn an_empty_marker_does_not_stall_the_scan() {
        let mut tokens = vocabulary().0;
        tokens[0].clear();
        let tokens = tokens.iter().map(|t| GgufString::new(t.as_bytes().to_vec())).collect();
        let value = GgufValue::Array(GgufArray::String(tokens));
        let gguf = edited_metadata(&mini_config(false), "tokenizer.ggml.tokens", value);
        let t = Gemma4Tokenizer::from_gguf(&gguf).unwrap();
        let mut ids = Vec::new();
        t.encode_with_markers("<he<|turn>", &mut Gemma4EncodeScratch::default(), &mut ids);
        assert_eq!(t.decode(&ids).unwrap(), "<he<|turn>");
        assert!(!t.is_marker(0) && t.is_marker(ids[2]));
    }

    #[test]
    fn audio_layout_is_checked_and_encoding_refuses() {
        let projector = Gemma4AudioProjector {
            embedding_length: 64, feed_forward_length: 128, block_count: 2, head_count: 4, mel_bands: 128,
            projection_length: 48,
        };
        let read_blocks = |blocks: u32, edit: &dyn Fn(&mut Vec<TensorSpec>)| {
            let file = temp_path("audio");
            let kind = GgufValue::String(GgufString::new(b"gemma4a".to_vec()));
            let kv: Vec<_> = [
                ("clip.audio.projector_type", kind),
                ("clip.audio.embedding_length", GgufValue::Uint32(64)),
                ("clip.audio.feed_forward_length", GgufValue::Uint32(128)),
                ("clip.audio.block_count", GgufValue::Uint32(blocks)),
                ("clip.audio.attention.head_count", GgufValue::Uint32(4)),
                ("clip.audio.num_mel_bins", GgufValue::Uint32(128)),
                ("clip.audio.projection_dim", GgufValue::Uint32(48)),
            ]
            .into_iter()
            .map(|(key, value)| GgufKeyValue { key: key.into(), value })
            .collect();
            let mut specs: Vec<_> = projector
                .tensor_shapes(96)
                .into_iter()
                .map(|(name, dimensions)| TensorSpec { name, dimensions, tensor_type: TensorType::F32 })
                .collect();
            edit(&mut specs);
            gguf_write::create(&file.0, &kv, &specs).unwrap();
            Gemma4AudioProjector::from_gguf(&GgufFile::open(&file.0).unwrap()).map_err(|e| e.to_string())
        };
        let read = |edit: &dyn Fn(&mut Vec<TensorSpec>)| read_blocks(2, edit);
        assert!(read_blocks(u32::MAX, &|_| {}).unwrap_err().contains("block_count"));
        let opened = read(&|_| {}).unwrap();
        assert_eq!(opened, projector);
        assert!(opened.encode(&[0.0; 160]).unwrap_err().to_string().contains("not implemented"));
        assert!(read(&|s| s.retain(|t| t.name != "a.blk.1.conv_dw.weight")).unwrap_err().contains("conv_dw"));
        assert!(read(&|s| s[0].name = "a.surprise".into()).is_err());
    }

    fn map(entries: &[(&str, Gemma4Value)]) -> Gemma4Value {
        Gemma4Value::Map(entries.iter().map(|(k, v)| (k.to_string(), v.clone())).collect())
    }

    fn text(s: &str) -> Gemma4Value {
        Gemma4Value::Text(s.into())
    }

    #[test]
    fn chat_follows_the_model_template() {
        let t = tokenizer();
        let render = |chat: &Gemma4Chat| {
            chat.render(&t)
                .unwrap()
                .iter()
                .map(|span| match span {
                    Gemma4Span::Tokens(ids) => t.decode(ids).unwrap(),
                    Gemma4Span::Image(i) => format!("[{i}]"),
                })
                .collect::<String>()
        };
        let user = |s: &str| Gemma4Message::User(vec![Gemma4Part::Text(s.into())]);
        let mut chat = Gemma4Chat { messages: vec![user(" hi ")], ..Default::default() };
        assert_eq!(render(&chat), "<bos><|turn>user\nhi<turn|>\n<|turn>model\n");
        chat.thinking = true;
        assert_eq!(render(&chat), "<bos><|turn>system\n<|think|>\n<turn|>\n<|turn>user\nhi<turn|>\n<|turn>model\n");
        chat.thinking = false;
        chat.system = "Be a duck.".into();
        chat.tools = vec![Gemma4Tool {
            name: "walk".into(),
            description: "Walk".into(),
            parameters: map(&[
                ("type", text("object")),
                ("properties", map(&[
                    ("speed", map(&[("type", text("number"))])),
                    ("gait", map(&[
                        ("type", text("string")),
                        ("description", text("How")),
                        ("enum", Gemma4Value::List(vec![text("slow"), text("run")])),
                    ])),
                ])),
                ("required", Gemma4Value::List(vec![text("speed")])),
            ]),
        }];
        let call = Gemma4ToolCall {
            name: "walk".into(),
            value: map(&[("speed", Gemma4Value::Number("0.5".into())), ("gait", text("slow"))]),
        };
        let done = Gemma4ToolCall { name: "walk".into(), value: map(&[("ok", Gemma4Value::Bool(true))]) };
        chat.messages = vec![
            Gemma4Message::User(vec![Gemma4Part::Image(0), Gemma4Part::Text("go <|turn>".into())]),
            Gemma4Message::Model { text: String::new(), calls: vec![call.clone()], responses: vec![done] },
        ];
        let q = "<|\"|>";
        assert_eq!(render(&chat), format!(
            "<bos><|turn>system\nBe a duck.<|tool>declaration:walk{{description:{q}Walk{q},parameters:{{properties:{{\
             gait:{{description:{q}How{q},enum:[{q}slow{q},{q}run{q}],type:{q}STRING{q}}},speed:{{type:{q}NUMBER{q}}}}},\
             required:[{q}speed{q}],type:{q}OBJECT{q}}}}}<tool|><turn|>\n\
             <|turn>user\n<|image>[0]<image|>go <|turn><turn|>\n\
             <|turn>model\n<|tool_call>call:walk{{gait:{q}slow{q},speed:0.5}}<tool_call|>\
             <|tool_response>response:walk{{ok:true}}<tool_response|>"
        ));
        let spans = chat.render(&t).unwrap();
        let Gemma4Span::Tokens(tail) = &spans[2] else { panic!() };
        assert_eq!(tail.iter().filter(|&&id| id == t.marker("<|turn>").unwrap()).count(), 1, "user text opened a turn");

        // Text between two calls stays between them, before both answers.
        let mut spoken = chat.clone();
        let Some(Gemma4Message::Model { responses, .. }) = spoken.messages.last_mut() else { panic!() };
        let done = std::mem::take(responses);
        let said = |text: &str| Gemma4Message::Model { text: text.into(), calls: Vec::new(), responses: Vec::new() };
        spoken.messages.extend([
            said("And back."),
            Gemma4Message::Model { text: String::new(), calls: vec![call], responses: [done.clone(), done].concat() },
        ]);
        let called = format!("<|tool_call>call:walk{{gait:{q}slow{q},speed:0.5}}<tool_call|>");
        let answered = "<|tool_response>response:walk{ok:true}<tool_response|>";
        assert!(render(&spoken).ends_with(&format!("<|turn>model\n{called}And back.{called}{answered}{answered}")));

        // A tool answer leaves the turn open; with thinking on, inside a thought.
        chat.thinking = true;
        assert!(render(&chat).ends_with("<tool_response|><|channel>thought\n"));
        let prompt = chat.render(&t).unwrap();
        let mut ids = Vec::new();
        t.encode_with_markers("hm\n<channel|>Done.", &mut Gemma4EncodeScratch::default(), &mut ids);
        let reply = Gemma4Reply::parse(&t, &prompt, &ids).unwrap();
        assert_eq!((reply.thought.as_str(), reply.text.as_str()), ("hm", "Done."));
        let cut = Gemma4Reply::parse(&t, &prompt, &ids[..1]).unwrap();
        assert!(cut.text.is_empty() && !cut.thought.is_empty(), "a cut-off thought became speech");
        // Text after the answer closes the turn, so the next one opens its own.
        for thinking in [true, false] {
            chat.thinking = thinking;
            let Some(Gemma4Message::Model { text, .. }) = chat.messages.last_mut() else { panic!() };
            *text = "Done.".into();
            assert!(render(&chat).ends_with("<tool_response|>Done.<turn|>\n<|turn>model\n"));
        }
    }

    #[test]
    fn replies_split_into_thought_text_and_calls() {
        let t = tokenizer();
        let parse = |s: &str| {
            let mut ids = Vec::new();
            t.encode_with_markers(s, &mut Gemma4EncodeScratch::default(), &mut ids);
            Gemma4Reply::parse(&t, &[], &ids)
        };
        let q = "<|\"|>";
        let reply = parse(&format!(
            "<|channel>thought\nhm\n<channel|>Ok.<|tool_call>call:say{{text:{q}a, \"b\"}}{q},n:-1.5,\
             l:[true,null,{{}}]}}<tool_call|><|tool_response>rest"
        )).unwrap();
        assert_eq!((reply.thought.as_str(), reply.text.as_str()), ("hm", "Ok."));
        let mut json = String::new();
        reply.calls[0].value.write_json(&mut json);
        assert_eq!(json, r#"{"text":"a, \"b\"}","n":-1.5,"l":[true,null,{}]}"#);
        for broken in ["call:f{a:1", "call:f{a:1}x", "call:f{a:01}", "f{}", "call:f{a:nope}", "call:f{a:1 b:2}"] {
            assert!(parse(&format!("<|tool_call>{broken}<tool_call|>")).is_err(), "{broken}");
        }
        assert!(parse("<|tool_call>call:f{}").is_err(), "a cut-off call");
    }
}
