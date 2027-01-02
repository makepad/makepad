//! Real-weight FC duplex probe. Use `-` for the Thinker to time only the encoder.
//! Inputs are mono 16 kHz PCM16 WAV files or the word `silence`. Pass
//! `--compare-cpu` to check two streamed 250 ms slices against CPU.
//! Each clip starts from the same system snapshot and ends with a quiet unit.

// Keep the speech engine out of the LLM library's dependency graph. This
// standalone probe uses the very same encoder source and GPU dependencies.
#[path = "../../../models/speech/src/omni_audio_enc.rs"]
pub mod omni_audio_enc;
#[path = "../../../../../platform/src/test_alloc.rs"]
mod test_alloc;

use makepad_ai_llm::{slots::SharedPrefixSnapshot, LlamaSession, LlamaSessionConfig};
use makepad_ai_loader::quant::get_rows_ggml_bytes_cpu;
use omni_audio_enc::{AudioBackend, OmniAudioEncoder};
use std::{path::Path, time::Instant};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const SECOND: usize = 16_000;
const LOOKAHEAD: usize = 560;
const WIDTH: usize = 2048;
const LISTEN: i32 = 248102;
const SPEAK: i32 = 248103;
const TURN_END: i32 = 248143;
const SLOT_END: i32 = 248114;
const PAD: i32 = 248117;
const LISTEN_COMMIT: [i32; 6] = [LISTEN, 248160, 248161, 248163, 248162, 248095];
const UNIT: [i32; 14] = [
    248094, 248146,
    248096, 248096, 248096, 248096, 248096, 248096, 248096, 248096, 248096, 248096,
    248147, 248159,
];

fn read_clip(path: &str) -> Result<Vec<f32>> {
    if path == "silence" {
        return Ok(vec![0.; SECOND]);
    }
    let wav = std::fs::read(path)?;
    if wav.len() < 12 || &wav[..4] != b"RIFF" || &wav[8..12] != b"WAVE" {
        return Err("expected a RIFF/WAVE clip".into());
    }
    let mut chunks = &wav[12..];
    let mut pcm = None;
    let mut format = None;
    while chunks.len() >= 8 {
        let size = u32::from_le_bytes(chunks[4..8].try_into()?) as usize;
        let body = chunks[8..].get(..size).ok_or("truncated WAV chunk")?;
        match &chunks[..4] {
            b"fmt " => format = Some(body),
            b"data" => pcm = Some(body),
            _ => {}
        }
        chunks = chunks[8..].get(size + (size & 1)..).unwrap_or_default();
    }
    let fmt = format.ok_or("missing WAV format")?;
    let pcm = pcm.ok_or("missing WAV samples")?;
    if fmt.len() < 16 || fmt[..4] != [1, 0, 1, 0] || fmt[4..8] != 16_000u32.to_le_bytes()
        || fmt[12..16] != [2, 0, 16, 0] || pcm.is_empty() || pcm.len() % 2 != 0
    {
        return Err("expected nonempty mono 16 kHz PCM16 WAV".into());
    }
    Ok(pcm.chunks_exact(2).map(|p| i16::from_le_bytes([p[0], p[1]]) as f32 / 32768.).collect())
}

fn ms(start: Instant) -> f64 {
    start.elapsed().as_secs_f64() * 1000.
}

fn check_rows(rows: &[f32], expected: usize) -> Result<()> {
    if rows.len() != expected * WIDTH || !rows.iter().all(|v| v.is_finite()) {
        return Err(format!("invalid audio output ({} floats, expected {expected} finite rows)", rows.len()).into());
    }
    let min = rows.iter().copied().fold(f32::INFINITY, f32::min);
    let max = rows.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    let rms = (rows.iter().map(|x| x * x).sum::<f32>() / rows.len() as f32).sqrt();
    println!("rows={expected} min={min:.5} max={max:.5} rms={rms:.5}");
    if min == max {
        return Err("constant acoustic embeddings".into());
    }
    Ok(())
}

struct Thinker {
    session: LlamaSession,
    system: SharedPrefixSnapshot,
    position: usize,
    turn_open: bool,
}

impl Thinker {
    fn load(path: &str) -> Result<Self> {
        let mut session = LlamaSession::load(path, LlamaSessionConfig {
            max_context: Some(4096),
            ..Default::default()
        })?;
        let vocab = session.vocab();
        if vocab.piece(248096) != Some("<|audio|>") || vocab.piece(248159) != Some("<ai_spoken_slot>")
            || vocab.piece(LISTEN) != Some("<|listen|>") || vocab.piece(SPEAK) != Some("<|speak|>")
        {
            return Err("wrong tokenizer for MiniCPM-o 5.5 FC duplex".into());
        }
        let mut ids = vec![248045];
        ids.extend(vocab.tokenize("system\n", false, false)?);
        ids.extend(vocab.tokenize(
            "You are a helpful voice assistant in a room with people. You hear conversations \
             even when nobody is talking to you. Listen silently to conversations between other \
             people. Respond only when you are being addressed. Wait for the user to finish, \
             then give a short answer in English. Do not output thinking.",
            false, false,
        )?);
        ids.push(248046);
        let position = ids.len();
        session.prefill_slot_chunk(0, 0, 0, 0, &ids)?;
        let system = session.capture_shared_prefix("system", 0, position, 0, ids, position as i64, true)?;
        println!("device={} system_tokens={position}", session.device_name());
        Ok(Self { session, system, position, turn_open: false })
    }

    // Warm both graph shapes. Replace the live KV and recurrent rows before
    // replay so equality cannot come from accidentally reusing the old state.
    fn verify_replay(&mut self, audio: &[f32]) -> Result<()> {
        let session = &mut self.session;
        session.restore_shared_prefix_to_slot(&self.system, 0, 0, 0)?;
        let mut ids = self.system.token_ids().to_vec();
        session.prefill_slot_audio_embeddings(0, 0, 0, ids.len(), &UNIT, audio, None)?;
        ids.extend(UNIT);
        let n = ids.len();
        let snapshot = session.capture_shared_prefix("audio", 0, n, 0, ids, n as i64, true)?;
        let mut hidden = [0.; WIDTH];
        let expected = session.prefill_slot_audio_embeddings(0, 0, 0, n, &[SPEAK], &[], Some(&mut hidden))?;
        session.reset()?;
        session.prefill_slot_chunk(0, 0, 0, 0, &vec![0; n])?;
        let start = Instant::now();
        session.restore_shared_prefix_to_slot(&snapshot, 0, 0, 0)?;
        let restore = ms(start);
        let mut replay = [0.; WIDTH];
        let actual = session.prefill_slot_audio_embeddings(0, 0, 0, n, &[SPEAK], &[], Some(&mut replay))?;
        if expected.len() != session.vocab().len() || actual.len() != expected.len()
            || !hidden.iter().any(|&v| v != 0.)
            || expected.iter().chain(&hidden).zip(actual.iter().chain(&replay))
                .any(|(a, b)| !a.is_finite() || a.to_bits() != b.to_bits())
        {
            return Err("audio prefix replay failed logits/hidden bit equality".into());
        }
        // Independently project a few rows of the LM head on CPU. Replay
        // alone would pass for a deterministic but pre-normalization tap.
        let gguf = &session.model().gguf;
        let head = gguf.require_tensor("output.weight")?;
        let ids = [0, 1, 2, 3];
        let row_bytes = head.size_bytes as usize / actual.len();
        let bytes = gguf.read_tensor_prefix("output.weight", row_bytes * ids.len())?;
        let rows = get_rows_ggml_bytes_cpu(&bytes, head.tensor_type.ggml_type(), WIDTH, ids.len(), &ids)
            .ok_or("cannot dequantize output rows")?;
        let head_error = rows.chunks_exact(WIDTH).zip(&actual).map(|(row, logit)| {
            let dot = row.iter().zip(&replay).map(|(w, x)| w * x).sum::<f32>();
            (dot - logit).abs()
        }).fold(0., f32::max);
        if !head_error.is_finite() || head_error > 0.02 {
            return Err(format!("hidden vector disagrees with output.weight by {head_error}").into());
        }
        println!("restore_ms={restore:.3} prefix_tokens={n} recurrent_bytes={} kv_bytes={} \
            logits={} hidden={WIDTH} replay=bit-exact head_max_abs_error={head_error:.6}",
            snapshot.recurrent_bytes(), snapshot.attention_kv_bytes(), actual.len());
        session.restore_shared_prefix_to_slot(&self.system, 0, 0, 0)?;
        self.position = self.system.kv_len();
        self.turn_open = false;
        Ok(())
    }

    // Measure the ten-row graph independently of the four FC delimiters.
    // The following fixed IDs exercise six separate one-token graphs.
    fn benchmark_audio(&mut self, audio: &[f32]) -> Result<()> {
        let session = &mut self.session;
        let start = self.system.kv_len();
        for tap in [false, true] {
            for warmup in [true, false] {
                session.restore_shared_prefix_to_slot(&self.system, 0, 0, 0)?;
                session.prefill_slot_chunk(0, 0, 0, start, &UNIT[..2])?;
                let mut hidden = [0.; WIDTH];
                let clock = Instant::now();
                session.prefill_slot_audio_embeddings(0, 0, 0, start + 2, &UNIT[2..12], audio, None)?;
                let prefill = ms(clock);
                for (i, id) in [248147, 248159, LISTEN, 248160, 248161, 248163].into_iter().enumerate() {
                    session.prefill_slot_audio_embeddings(0, 0, 0, start + 12 + i, &[id], &[],
                        tap.then_some(&mut hidden[..]))?;
                }
                if !warmup {
                    println!("ten_rows_ms={prefill:.3} ten_plus_six_ms={:.3} hidden_tap={tap}", ms(clock));
                }
            }
        }
        // On a no-tools listen unit all six IDs after the decision are
        // known. Time that case separately from autoregressive decoding.
        for warmup in [true, false] {
            session.restore_shared_prefix_to_slot(&self.system, 0, 0, 0)?;
            let clock = Instant::now();
            session.prefill_slot_audio_embeddings(0, 0, 0, start, &UNIT, audio, None)?;
            session.prefill_slot_chunk(0, 0, 0, start + UNIT.len(), &LISTEN_COMMIT)?;
            if !warmup {
                println!("forced_listen_unit_ms={:.3} batches=2 tokens=20", ms(clock));
            }
        }
        Ok(())
    }

    fn unit(&mut self, audio: &[f32]) -> Result<()> {
        let start = Instant::now();
        let logits = self.session.prefill_slot_audio_embeddings(0, 0, 0, self.position, &UNIT, audio, None)?;
        self.position += UNIT.len();
        let listen = logits[LISTEN as usize];
        let speak = logits[SPEAK as usize];
        if !listen.is_finite() || !speak.is_finite() {
            return Err("nonfinite FC decision logits".into());
        }
        let p = 1. / (1. + (f64::from(listen) - f64::from(speak)).exp());
        let speaking = self.turn_open || p > 0.3;
        let prefill = ms(start);
        let mut hidden = [0.; WIDTH];
        let mut count = 0;
        let mut six = 0.;
        let mut step = |id| -> makepad_ai_llm::Result<Vec<f32>> {
            let result = self.session.prefill_slot_audio_embeddings(
                0, 0, 0, self.position, &[id], &[], Some(&mut hidden),
            )?;
            self.position += 1;
            count += 1;
            if count == 6 {
                six = ms(start);
            }
            Ok(result)
        };
        let mut next = step(if speaking { SPEAK } else { LISTEN })?;
        let first = ms(start);
        let mut text = [0; 24];
        let mut used = 0;
        if speaking {
            // Constrain the greedy spoken slot to ordinary BPE, a legal
            // terminator, or a pad at the start of a continuing turn.
            let continuing = self.turn_open;
            self.turn_open = true;
            while used < text.len() {
                let mut id = TURN_END;
                if used > 0 && next[SLOT_END as usize] > next[id as usize] {
                    id = SLOT_END;
                }
                if used == 0 && continuing && next[PAD as usize] > next[id as usize] {
                    id = PAD;
                }
                for (i, &v) in next[..248044].iter().enumerate() {
                    if v > next[id as usize] {
                        id = i as i32;
                    }
                }
                if id == SLOT_END {
                    break;
                }
                next = step(id)?;
                if matches!(id, TURN_END | PAD) {
                    self.turn_open = id != TURN_END;
                    break;
                }
                text[used] = id;
                used += 1;
            }
            step(SLOT_END)?;
        }
        // No tools in this probe. Commit a no-action slot even for listen.
        for &id in &LISTEN_COMMIT[1..] {
            step(id)?;
        }
        println!("prefill_ms={prefill:.3} prefill_first_ms={first:.3} prefill_six_ms={six:.3} \
            listen_logit={listen:.5} speak_logit={speak:.5} p_listen={:.7} p_speak={p:.7} decision={} text={:?}",
            1. - p, if speaking { "speak" } else { "listen" }, self.session.vocab().decode_tokens(&text[..used])?);
        Ok(())
    }
}

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1).peekable();
    let compare = args.next_if(|s| s == "--compare-cpu").is_some();
    let args: Vec<_> = args.collect();
    if args.len() < 3 {
        return Err("usage: omni_audio_probe [--compare-cpu] <thinker.gguf|-> <audio.gguf> <clip.wav|silence>...".into());
    }
    let default = if cfg!(target_os = "macos") { "metal" } else { "cuda" };
    let name = std::env::var("MAKEPAD_WHISPER_BACKEND").unwrap_or_else(|_| default.into());
    let backend = match name.as_str() {
        "metal" => AudioBackend::Metal,
        "cuda" => AudioBackend::Cuda,
        "cpu" => AudioBackend::Cpu,
        _ => return Err("expected MAKEPAD_WHISPER_BACKEND=metal|cuda|cpu".into()),
    };
    let encoder = OmniAudioEncoder::load(Path::new(&args[1]), backend)?;
    let mut scratch = encoder.scratch()?;
    if compare {
        let pcm = read_clip(&args[2])?;
        let cpu = OmniAudioEncoder::load(Path::new(&args[1]), AudioBackend::Cpu)?;
        let mut cpu_work = cpu.scratch()?;
        let mut cpu_stream = cpu.stream_state_for(25)?;
        let mut gpu_stream = encoder.stream_state_for(25)?;
        for chunk in pcm.get(..8000).ok_or("CPU comparison needs at least 500 ms")?.chunks_exact(4000) {
            let a = cpu.encode(chunk, Some(&mut cpu_stream), &mut cpu_work)?;
            let b = encoder.encode(chunk, Some(&mut gpu_stream), &mut scratch)?;
            if a.len() != b.len() || a.is_empty() {
                return Err("CPU/GPU row count mismatch".into());
            }
            let dot = |x: &[f32], y: &[f32]| x.iter().zip(y).map(|(l,r)| f64::from(*l) * f64::from(*r)).sum::<f64>();
            let cosine = dot(a,b) / (dot(a,a) * dot(b,b)).sqrt();
            println!("cpu_reference position={} rows={} cosine={cosine:.8}", cpu_stream.position(), a.len()/WIDTH);
            if !cosine.is_finite() || cosine < 0.99 {
                return Err("CPU/GPU acoustic embeddings disagree".into());
            }
        }
    }
    let mut thinker = if args[0] == "-" { None } else { Some(Thinker::load(&args[0])?) };
    for (index, path) in args[2..].iter().enumerate() {
        let mut pcm = read_clip(path)?;
        let units = pcm.len().div_ceil(SECOND) + 1;
        let mut stream = encoder.stream_state_for(units * 50)?;
        println!("clip={path} samples={} audio_backend={name}", pcm.len());
        pcm.resize(units * SECOND + LOOKAHEAD, 0.);
        for (samples, rows) in [(4000, 2), (8000, 5), (SECOND, 10)] {
            let start = Instant::now();
            let audio = encoder.encode(&pcm[..samples], None, &mut scratch)?;
            print!("standalone samples={samples} encode_ms={:.3} ", ms(start));
            check_rows(audio, rows)?;
        }
        stream.reset();
        let first = &pcm[..SECOND + LOOKAHEAD];
        let reference = encoder.encode(first, Some(&mut stream), &mut scratch)?.to_vec();
        stream.reset();
        if let Some(t) = &mut thinker {
            if index == 0 {
                t.benchmark_audio(&reference)?;
            }
            t.verify_replay(&reference)?;
        }
        for i in 0..units {
            let from = if i == 0 { 0 } else { i * SECOND + LOOKAHEAD };
            let chunk = &pcm[from..(i + 1) * SECOND + LOOKAHEAD];
            let start = Instant::now();
            let mut result = None;
            let allocations = test_alloc::measured(|| {
                result = Some(encoder.encode(chunk, Some(&mut stream), &mut scratch));
            });
            let audio = result.unwrap()?;
            print!("unit={i} samples={} encode_ms={:.3} allocations={allocations} ", chunk.len(), ms(start));
            if allocations != 0 {
                return Err("warmed audio encoding allocated scratch".into());
            }
            check_rows(audio, 10)?;
            if i == 0 && !audio.iter().map(|v| v.to_bits()).eq(reference.iter().map(|v| v.to_bits())) {
                return Err("stream reset changed acoustic embeddings".into());
            }
            if let Some(t) = &mut thinker {
                t.unit(audio)?;
            }
        }
    }
    Ok(())
}
