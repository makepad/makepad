//! Style conditioning seam: resolves a [`StyleInput`] to the 12 MusicCoCa RVQ tokens the
//! Depthformer's MuLan branch embeds. Slice 1 resolves masked style, direct tokens, 768-d
//! MusicCoCa embeddings (quantized against the checkpoint's own `mulan_dequantizer` codebooks)
//! and named presets; Slice 3 plugs a pure-Rust MusicCoCa text/audio encoder into the trait.

pub use super::StyleInput;
use super::MRT3_MULAN_CHANNELS;
use crate::{DiffusionError, Result};
use std::sync::Arc;

pub trait StyleConditioner: Send + Sync {
    fn resolve(&self, input: &StyleInput) -> Result<StyleResolution>;
}

#[derive(Clone, Debug, PartialEq)]
pub struct StyleResolution {
    pub tokens: [i32; MRT3_MULAN_CHANNELS],
    pub resolved_preset: Option<String>,
    pub warning: Option<String>,
}

impl StyleResolution {
    pub(crate) fn masked(warning: Option<String>) -> Self {
        Self { tokens: [-1; MRT3_MULAN_CHANNELS], resolved_preset: None, warning }
    }
}

/// Parses a live `style_prompt`: `"tokens:c0,c1,...,c11"` (each `-1` or a codebook index) gives
/// [`StyleInput::Tokens`]; `"text:<prompt>"` gives [`StyleInput::Text`]; empty, `"masked"` or
/// `"none"` gives [`StyleInput::Masked`]; anything else is a [`StyleInput::Preset`] name (which
/// [`super::musiccoca::MusicCoCaConditioner`] encodes as free-form text when not in the preset
/// table, while [`DefaultStyleConditioner`] falls back to masked with a warning).
pub fn style_input_from_prompt(prompt: &str) -> StyleInput {
    let p = prompt.trim();
    if p.is_empty() || p.eq_ignore_ascii_case("masked") || p.eq_ignore_ascii_case("none") {
        return StyleInput::Masked;
    }
    if let Some(list) = p.strip_prefix("tokens:") {
        let parsed: Option<Vec<i32>> = list.split(',').map(|v| v.trim().parse::<i32>().ok().filter(|t| *t >= -1)).collect();
        if let Some(Ok(tokens)) = parsed.map(<[i32; MRT3_MULAN_CHANNELS]>::try_from) {
            return StyleInput::Tokens(tokens);
        }
    }
    if let Some(text) = p.strip_prefix("text:") {
        let t = text.trim();
        return if t.is_empty() { StyleInput::Masked } else { StyleInput::Text(t.to_owned()) };
    }
    StyleInput::Preset(p.to_owned())
}

/// MuLan RVQ: 12 levels of `mulan_codebook` entries of `mulan_embed_dim`, the codebook rows
/// `7..7 + mulan_codebook` of each channel of `mulan_dequantizer/embedding`.
pub struct MulanRvqQuantizer {
    codebook_size: usize,
    dim: usize,
    codebooks: Vec<f32>, // [12, codebook_size, dim]
    norms_sq: Vec<f32>,  // [12, codebook_size]
}

impl MulanRvqQuantizer {
    /// `table` is the flattened `[12 * (7 + codebook_size), dim]` dequantizer embedding.
    pub fn from_embedding_table(table: &[f32], codebook_size: usize, dim: usize) -> Result<Self> {
        let rows = 7 + codebook_size;
        if codebook_size == 0 || dim == 0 || table.len() < MRT3_MULAN_CHANNELS * rows * dim {
            return Err(DiffusionError::model("mrt3 style: mulan dequantizer table too small"));
        }
        let mut codebooks = Vec::with_capacity(MRT3_MULAN_CHANNELS * codebook_size * dim);
        for i in 0..MRT3_MULAN_CHANNELS {
            codebooks.extend_from_slice(&table[(i * rows + 7) * dim..(i * rows + 7 + codebook_size) * dim]);
        }
        let norms_sq = codebooks.chunks_exact(dim).map(|c| super::ops::dot(c, c)).collect();
        Ok(Self { codebook_size, dim, codebooks, norms_sq })
    }

    pub fn dim(&self) -> usize {
        self.dim
    }

    /// Greedy residual L2 nearest neighbour over the 12 levels (lowest index on ties).
    pub fn quantize(&self, embedding: &[f32]) -> Result<[i32; MRT3_MULAN_CHANNELS]> {
        if embedding.len() != self.dim || embedding.iter().any(|v| !v.is_finite()) {
            return Err(DiffusionError::model(format!(
                "mrt3 style: embedding of {} values, expected {} finite values",
                embedding.len(),
                self.dim
            )));
        }
        let mut res = embedding.to_vec();
        let mut out = [0i32; MRT3_MULAN_CHANNELS];
        for (level, tok) in out.iter_mut().enumerate() {
            let mut best = (f32::INFINITY, 0usize);
            for c in 0..self.codebook_size {
                let e = &self.codebooks[(level * self.codebook_size + c) * self.dim..][..self.dim];
                let d = self.norms_sq[level * self.codebook_size + c] - 2.0 * super::ops::dot(&res, e);
                if d < best.0 {
                    best = (d, c);
                }
            }
            *tok = best.1 as i32;
            let e = &self.codebooks[(level * self.codebook_size + best.1) * self.dim..][..self.dim];
            for (r, v) in res.iter_mut().zip(e) {
                *r -= v;
            }
        }
        Ok(out)
    }
}

pub struct DefaultStyleConditioner {
    pub mulan_rvq: Option<Arc<MulanRvqQuantizer>>,
    pub presets: Vec<(&'static str, [i32; MRT3_MULAN_CHANNELS])>,
}

impl DefaultStyleConditioner {
    pub fn new(mulan_rvq: Option<MulanRvqQuantizer>) -> Self {
        Self::from_arc(mulan_rvq.map(Arc::new))
    }

    pub fn from_arc(mulan_rvq: Option<Arc<MulanRvqQuantizer>>) -> Self {
        Self { mulan_rvq, presets: Self::builtin_presets() }
    }

    /// Named presets shipped with the engine. Empty until the Slice 2 real-weight audit
    /// populates checkpoint-verified MusicCoCa tokens (plan §Slice 2.2); until then a named
    /// preset resolves to the masked style with a warning rather than to invented codes.
    pub fn builtin_presets() -> Vec<(&'static str, [i32; MRT3_MULAN_CHANNELS])> {
        Vec::new()
    }
}

impl StyleConditioner for DefaultStyleConditioner {
    fn resolve(&self, input: &StyleInput) -> Result<StyleResolution> {
        Ok(match input {
            StyleInput::Masked => StyleResolution::masked(None),
            StyleInput::Tokens(tokens) => StyleResolution { tokens: tokens.map(|t| t.max(-1)), resolved_preset: None, warning: None },
            StyleInput::Embedding768(embedding) => match &self.mulan_rvq {
                None => StyleResolution::masked(Some("style embedding ignored: no MuLan quantizer loaded; using masked style".into())),
                Some(q) => match q.quantize(embedding) {
                    Ok(tokens) => StyleResolution { tokens, resolved_preset: None, warning: None },
                    Err(err) => StyleResolution::masked(Some(format!("style embedding ignored ({err}); using masked style"))),
                },
            },
            StyleInput::Preset(name) => {
                let key = name.trim();
                match self.presets.iter().find(|(n, _)| n.eq_ignore_ascii_case(key)) {
                    Some((n, tokens)) => StyleResolution { tokens: *tokens, resolved_preset: Some((*n).to_owned()), warning: None },
                    None => StyleResolution::masked(Some(format!("unknown style preset '{key}'; using masked style"))),
                }
            }
            StyleInput::Text(text) => StyleResolution::masked(Some(format!(
                "text style prompt '{}' ignored: MusicCoCa assets not loaded; using masked style",
                text.trim()
            ))),
            StyleInput::AudioRef { .. } => StyleResolution::masked(Some(
                "audio reference style ignored: MusicCoCa assets not loaded; using masked style".into(),
            )),
            StyleInput::WeightedBlend(_) => StyleResolution::masked(Some(
                "weighted style blend ignored: MusicCoCa assets not loaded; using masked style".into(),
            )),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mrt3::ops::splitmix64;

    #[test]
    fn style_conditioner_tokens_masked_presets_and_mulan_rvq_quantizer() {
        let (cb, dim) = (32usize, 32usize);
        // Dequantizer table with RVQ-like geometry: each level's entries shrink by 0.3x.
        let mut rng = 13u64;
        let mut table = vec![0.0f32; MRT3_MULAN_CHANNELS * (7 + cb) * dim];
        for i in 0..MRT3_MULAN_CHANNELS {
            let scale = 0.3f32.powi(i as i32);
            for v in &mut table[i * (7 + cb) * dim..(i + 1) * (7 + cb) * dim] {
                *v = ((splitmix64(&mut rng) >> 40) as f32 / (1u64 << 23) as f32 - 1.0) * scale;
            }
        }
        let quant = MulanRvqQuantizer::from_embedding_table(&table, cb, dim).unwrap();
        let want: [i32; 12] = [3, 31, 0, 17, 9, 22, 5, 11, 28, 1, 14, 30];
        let mut embedding = vec![0.0f32; dim];
        for (i, &t) in want.iter().enumerate() {
            let row = &table[(i * (7 + cb) + 7 + t as usize) * dim..][..dim];
            embedding.iter_mut().zip(row).for_each(|(e, r)| *e += r);
        }
        assert_eq!(quant.quantize(&embedding).unwrap(), want, "exact recovery of a codebook sum across 12 levels");
        assert!(quant.quantize(&embedding[1..]).is_err(), "wrong embedding width is refused");

        let mut style = DefaultStyleConditioner::new(Some(quant));
        assert!(style.presets.is_empty(), "no invented preset tokens before the real-weight audit");
        assert_eq!(style.resolve(&StyleInput::Masked).unwrap(), StyleResolution::masked(None), "masked -> [-1; 12]");
        let tokens = [1, -1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];
        assert_eq!(style.resolve(&StyleInput::Tokens(tokens)).unwrap().tokens, tokens, "direct tokens");
        assert_eq!(style.resolve(&StyleInput::Embedding768(embedding.clone())).unwrap().tokens, want, "embedding quantized");
        let bad = style.resolve(&StyleInput::Embedding768(vec![f32::NAN; dim])).unwrap();
        assert!(bad.tokens == [-1; 12] && bad.warning.is_some(), "non-finite embedding falls back to masked with a warning");
        style.presets.push(("warm keys", want));
        let hit = style.resolve(&StyleInput::Preset(" Warm Keys ".into())).unwrap();
        assert_eq!((hit.tokens, hit.resolved_preset.as_deref(), hit.warning.as_deref()), (want, Some("warm keys"), None), "preset lookup");
        let miss = style.resolve(&StyleInput::Preset("polka".into())).unwrap();
        assert_eq!(miss.tokens, [-1; 12], "unknown preset falls back to masked");
        assert!(miss.warning.as_deref().is_some_and(|w| w.contains("polka")), "structured warning names the preset");
        let unquantized = DefaultStyleConditioner::new(None).resolve(&StyleInput::Embedding768(embedding)).unwrap();
        assert!(unquantized.tokens == [-1; 12] && unquantized.warning.is_some(), "no quantizer: masked with a warning");

        assert_eq!(style_input_from_prompt("tokens:1,-1,2,3,4,5,6,7,8,9,10,11"), StyleInput::Tokens(tokens), "tokens: prompt");
        assert_eq!(style_input_from_prompt("  "), StyleInput::Masked);
        assert_eq!(style_input_from_prompt("None"), StyleInput::Masked);
        assert_eq!(style_input_from_prompt("tokens:1,2"), StyleInput::Preset("tokens:1,2".into()), "short token list stays a (unknown) preset");
        assert_eq!(style_input_from_prompt("warm keys"), StyleInput::Preset("warm keys".into()));
    }
}
