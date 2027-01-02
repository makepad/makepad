//! MiniCPM-o speech synthesis. Own one pipeline on the synthesis worker.
//! After each text token, `flush_chunk` or `finish_turn`, drain `read_pcm` until
//! it returns zero. The same packet buffer can be reused for the entire call.

mod causal_hift;
mod conformer_dit;
mod talker;

use makepad_ai_loader::formats::gguf::{GgufFile, GgufTensorInfo};
use makepad_ai_loader::quant::TensorType;
#[cfg(unix)]
use makepad_ai_loader::MappedRegion;
use std::path::Path;
#[cfg(target_os = "macos")]
use makepad_objc_sys::rc::autoreleasepool;

#[cfg(not(target_os = "macos"))]
fn autoreleasepool<T>(f: impl FnOnce() -> T) -> T { f() }

use causal_hift::HiFt;
use conformer_dit::Flow;
use talker::Talker;

pub const ACOUSTIC_EOS: u32 = 6561;
pub const TEXT_VOCAB: u32 = 248144;
pub const SAMPLE_RATE: usize = 24000;
pub const SAMPLES_PER_CODE: usize = SAMPLE_RATE / 25;
pub const PACKET_SAMPLES: usize = 8 * SAMPLES_PER_CODE;

const TALKER: &str = "tts/MiniCPM-o-5_5-tts-F16.gguf";
const PROJECTOR: &str = "tts/MiniCPM-o-5_5-projector-F16.gguf";
const PROMPT: &str = "token2wav-gguf/prompt_cache.gguf";
const ENCODER: &str = "token2wav-gguf/encoder.gguf";
const DIT: &str = "token2wav-gguf/flow_matching.gguf";
const EXTRA: &str = "token2wav-gguf/flow_extra.gguf";
const HIFT: &str = "token2wav-gguf/causal_hift.gguf";

type Result<T> = std::result::Result<T, String>;

struct Weights {
    file: GgufFile,
    #[cfg(unix)]
    data: MappedRegion,
    #[cfg(not(unix))]
    data: Vec<u8>,
}

impl Weights {
    fn open(path: &Path, arch: &str) -> Result<Self> {
        let file = GgufFile::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let name = file.get_value("general.architecture").and_then(|v| v.as_string());
        if file.shards.len() != 1 || name.map(|n| n.as_bytes()) != Some(arch.as_bytes()) {
            return Err(format!("{}: expected a single {arch} GGUF, found {name:?}", path.display()));
        }
        #[cfg(unix)]
        let data = MappedRegion::map_file(path)?;
        #[cfg(not(unix))]
        let data = std::fs::read(path).map_err(|e| e.to_string())?;
        if (data.len() as u64) < file.file_size || cfg!(target_endian = "big") {
            return Err("Token2Wav requires complete little-endian GGUF mappings".into());
        }
        Ok(Self { file, data })
    }

    fn scalar(&self, key: &str) -> Result<f32> {
        self.file.get_value(key).and_then(|v| v.as_f32()).filter(|v| v.is_finite())
            .ok_or_else(|| format!("expected finite F32 metadata {key}"))
    }

    fn bytes(&self) -> &[u8] {
        self.data.as_slice()
    }

    fn checked_offset(&self, name: &str, dims: &[usize], kind: TensorType) -> Result<usize> {
        let t = self.file.require_tensor(name).map_err(|e| e.to_string())?;
        Self::tensor_offset(t, dims, kind, self.file.data_offset, self.file.file_size)
    }

    fn tensor_offset(t: &GgufTensorInfo, dims: &[usize], kind: TensorType, data: u64, size: u64) -> Result<usize> {
        let name = &t.name;
        if t.tensor_type != kind || !t.dimensions.iter().copied().eq(dims.iter().map(|&n| n as u64)) {
            return Err(format!("{name}: expected {kind:?} {dims:?}, got {:?} {:?}", t.tensor_type, t.dimensions));
        }
        let start = t.absolute_offset(data).map_err(|e| e.to_string())?;
        let width = if kind == TensorType::F32 { 4u64 } else { 2u64 };
        let bytes = t.dimensions.iter().try_fold(width, |n, &axis| n.checked_mul(axis));
        if bytes != Some(t.size_bytes) || start % width != 0 || start > size || t.size_bytes > size - start {
            return Err(format!("invalid GGUF range for {name}"));
        }
        usize::try_from(start).map_err(|_| format!("GGUF offset too large for {name}"))
    }

    fn offset(&self, name: &str, dims: &[usize]) -> Result<usize> {
        self.checked_offset(name, dims, TensorType::F32)
    }

    fn offset16(&self, name: &str, dims: &[usize]) -> Result<usize> {
        self.checked_offset(name, dims, TensorType::F16)
    }

    fn f32(&self, name: &str, dims: &[usize]) -> Result<&[f32]> {
        let start = self.offset(name, dims)?;
        let bytes = &self.bytes()[start..start + dims.iter().product::<usize>() * 4];
        // SAFETY: all F32 bit patterns are valid and the immutable view borrows the mapping.
        match unsafe { bytes.align_to::<f32>() } {
            ([], values, []) => Ok(values),
            _ => Err(format!("unaligned F32 tensor {name}")),
        }
    }

    fn f16(&self, name: &str, dims: &[usize]) -> Result<&[u16]> {
        let start = self.offset16(name, dims)?;
        self.f16_at(start, dims.iter().product())
    }

    fn f16_at(&self, start: usize, count: usize) -> Result<&[u16]> {
        let bytes = self.bytes().get(start..)
            .and_then(|b| b.get(..count.checked_mul(2)?))
            .ok_or_else(|| format!("invalid F16 tensor range at offset {start}"))?;
        // SAFETY: u16 accepts every bit pattern. Check alignment and length
        // before exposing a read-only view tied to the weight mapping.
        match unsafe { bytes.align_to::<u16>() } {
            ([], values, []) => Ok(values),
            _ => Err(format!("unaligned F16 tensor at offset {start}")),
        }
    }
}

// Row-major activations times transposed row-major weights. The matrix
// library is optional in builds with neither CPU speech model enabled.
fn matmul(x: &[f32], w: &[f32], y: &mut [f32], m: usize, k: usize, n: usize) -> Result<()> {
    debug_assert_eq!(k % 8, 0);
    let (x, w, y) = (&x[..m * k], &w[..n * k], &mut y[..m * n]);
    #[cfg(any(feature = "moonshine", feature = "voiceprint"))]
    makepad_ai_cpu_matrix::gemm_f32(x, w, [m, n, k], y)
        .map_err(|e| format!("speech matrix product failed: {e:?}"))?;
    #[cfg(not(any(feature = "moonshine", feature = "voiceprint")))]
    for (row, dst) in x.chunks_exact(k).zip(y.chunks_exact_mut(n)) {
        for (out, col) in dst.iter_mut().zip(w.chunks_exact(k)) {
            let mut s = [0.; 8];
            for (a, b) in row.chunks_exact(8).zip(col.chunks_exact(8)) {
                for j in 0..8 { s[j] += a[j] * b[j]; }
            }
            *out = s.iter().sum();
        }
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Backend {
    Cpu,
    Metal,
}

// A worker shares one Metal command queue across all three stages.
enum Device {
    Cpu,
    #[cfg(target_os = "macos")]
    Metal(makepad_ai_metal::MetalRuntime),
}

#[cfg(target_os = "macos")]
fn bytes(data: &[f32]) -> &[u8] {
    // SAFETY: f32 has no padding and we only expose immutable bytes.
    unsafe { data.align_to::<u8>().1 }
}

// The first packet needs two extra codes for HiFT and three more
// for the lookahead convolution. Later packets reuse both suffixes.
const LOOKAHEAD: usize = 3;
const HIFT_LOOKAHEAD: usize = 4;
const MEL: usize = 80;
const FIRST_CODES: usize = PACKET_SAMPLES / SAMPLES_PER_CODE + HIFT_LOOKAHEAD / 2;

#[derive(Default)]
struct Codes {
    input: [u32; FIRST_CODES + LOOKAHEAD],
    len: usize,
    ended: bool,
}

impl Codes {
    fn push(&mut self, code: u32) -> Result<()> {
        if self.ended {
            return Err("acoustic stream already ended".into());
        }
        match code {
            ACOUSTIC_EOS => self.ended = true,
            0..ACOUSTIC_EOS if self.len < self.input.len() => {
                self.input[self.len] = code;
                self.len += 1;
            }
            _ => return Err(format!("invalid acoustic code or full packet: {code}")),
        }
        Ok(())
    }

    fn consume(&mut self, n: usize) {
        self.input.copy_within(n..self.len, 0);
        self.len -= n;
    }
}

pub struct Token2WavPipeline {
    talker: Talker,
    flow: Flow,
    hift: HiFt,
    codes: Codes,
    mel: [f32; (FIRST_CODES * 2 + HIFT_LOOKAHEAD) * MEL],
    buffered: usize,
    finishing: bool,
    flushing_chunk: bool,
}

impl Token2WavPipeline {
    /// Check for the complete file set. Loading validates the GGUF contents.
    pub fn is_installed(root: &Path) -> bool {
        [TALKER, PROJECTOR, PROMPT, ENCODER, DIT, EXTRA, HIFT]
            .iter().all(|file| root.join(file).is_file())
    }

    /// Load the seven GGUFs under the model root containing tts/ and token2wav-gguf/.
    /// Metal setup runs a BOS pass and one silence code through the acoustic
    /// stages to make the weights resident. Both histories start empty.
    pub fn load(root: &Path, backend: Backend) -> Result<Self> {
        autoreleasepool(|| Self::load_models(root, backend))
    }

    fn load_models(root: &Path, backend: Backend) -> Result<Self> {
        let device = match backend {
            Backend::Cpu => Device::Cpu,
            #[cfg(target_os = "macos")]
            Backend::Metal => Device::Metal(makepad_ai_metal::MetalRuntime::new()?),
            #[cfg(not(target_os = "macos"))]
            Backend::Metal => return Err("Token2Wav Metal requires macOS".into()),
        };
        let flow = Flow::load(root, &device)?;
        let hift = HiFt::load(root, &device)?;
        let talker = Talker::load(root, &device)?;
        let mut pipeline = Self::new(talker, flow, hift);
        if backend == Backend::Metal {
            const SILENCE_CODE: u32 = 4218;
            pipeline.codes.push(SILENCE_CODE)?;
            pipeline.codes.push(ACOUSTIC_EOS)?;
            pipeline.read_packet(&mut [0.; SAMPLES_PER_CODE])?;
            pipeline.reset();
        }
        Ok(pipeline)
    }

    fn new(talker: Talker, flow: Flow, hift: HiFt) -> Self {
        Self {
            talker, flow, hift,
            mel: [0.; (FIRST_CODES * 2 + HIFT_LOOKAHEAD) * MEL],
            codes: Codes::default(), buffered: 0, finishing: false, flushing_chunk: false,
        }
    }

    /// Discard all pending speech, including decoder KV and vocoder tails.
    pub fn reset(&mut self) {
        self.talker.reset();
        self.flow.reset();
        self.hift.reset();
        self.codes = Codes::default();
        self.buffered = 0;
        self.finishing = false;
        self.flushing_chunk = false;
    }

    /// Supply the Thinker's final hidden vector for a spoken text token.
    pub fn push_spoken_token(&mut self, token_id: u32, thinker_hidden_2048: &[f32]) -> Result<()> {
        if self.finishing {
            return Err("reset the pipeline before starting a new turn".into());
        }
        self.talker.push(token_id, thinker_hidden_2048)
    }

    /// Render a short spoken span now, keeping decoder and vocoder history for
    /// subsequent text in this turn. Drain with `read_pcm` before pushing again.
    pub fn flush_chunk(&mut self) {
        self.flushing_chunk = true;
    }

    /// Signal the final text token. Drain the last (possibly short) packet with read_pcm.
    pub fn finish_turn(&mut self) {
        self.finishing = true;
    }

    /// Return the number of 24 kHz samples written in whole 40 ms frames,
    /// up to 320 ms. Smaller reads subdivide a packet at the vocoder, keeping
    /// the encoder and DiT attention context independent of the consumer.
    /// Zero means more text is needed, or the finished turn has drained.
    pub fn read_pcm(&mut self, pcm: &mut [f32]) -> Result<usize> {
        // A long-lived worker may have no ambient Objective-C pool.
        autoreleasepool(|| self.read_packet(pcm))
    }

    fn read_packet(&mut self, pcm: &mut [f32]) -> Result<usize> {
        let capacity = pcm.len().min(PACKET_SAMPLES) / SAMPLES_PER_CODE;
        if capacity == 0 {
            return Err(format!("expected space for at least {SAMPLES_PER_CODE} samples"));
        }
        if self.buffered <= HIFT_LOOKAHEAD {
            let want = FIRST_CODES - self.buffered / 2;
            while !self.codes.ended && self.codes.len < want + LOOKAHEAD {
                let Some(code) = self.talker.next_code(self.finishing, self.flushing_chunk)? else {
                    // A short chunk may have fewer codes than the first packet
                    // needs. Pad missing lookahead without ending the stream.
                    if self.flushing_chunk { break }
                    return Ok(0);
                };
                self.codes.push(code)?;
            }
            let n = want.min(self.codes.len);
            if n != 0 {
                self.flow.decode(&self.codes.input[..self.codes.len], n,
                    &mut self.mel[self.buffered * MEL..(self.buffered + n * 2) * MEL])?;
                self.buffered += 2 * n;
                self.codes.consume(n);
            }
        }
        let ready = if (self.codes.ended || self.flushing_chunk) && self.codes.len == 0 {
            self.buffered
        } else {
            self.buffered - HIFT_LOOKAHEAD
        };
        let frames = ready.min(2 * capacity);
        if frames == 0 {
            self.flushing_chunk = false;
            return Ok(0);
        }
        let end = (frames + HIFT_LOOKAHEAD) * MEL;
        if self.buffered * MEL < end { self.mel[self.buffered * MEL..end].fill(0.); }
        let len = frames * SAMPLES_PER_CODE / 2;
        self.hift.synthesize(&self.mel[..end], &mut pcm[..len])?;
        self.mel.copy_within(frames * MEL..self.buffered * MEL, 0);
        self.buffered -= frames;
        if self.buffered == 0 { self.flushing_chunk = false; }
        Ok(len)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gguf_checks_embedding_dtype_shape_and_extent() {
        let embedding = GgufTensorInfo {
            name: "input_embedding.weight".into(),
            dimensions: vec![512, 6561],
            tensor_type: TensorType::F32,
            offset: 32,
            size_bytes: 512 * 6561 * 4,
        };
        let len = 96 + embedding.size_bytes;
        let check = |rows, kind, n| Weights::tensor_offset(&embedding, &[512, rows], kind, 64, n);
        assert_eq!(check(6561, TensorType::F32, len), Ok(96));
        assert!(check(6562, TensorType::F32, len).is_err());
        assert!(check(6561, TensorType::F16, len).is_err());
        assert!(check(6561, TensorType::F32, len - 1).is_err());
    }

    #[test]
    fn acoustic_eos_never_enters_the_embedding() {
        let mut codes = Codes::default();
        codes.push(0).unwrap();
        codes.push(6560).unwrap();
        assert!(codes.push(6562).is_err());
        codes.push(6561).unwrap();
        assert_eq!(&codes.input[..codes.len], &[0, 6560]);
        assert!(codes.ended);
        assert!(codes.push(1).is_err());
    }
}
