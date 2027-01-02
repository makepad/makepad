//! Run with token2wav_bench <thinker.bin> <output.wav> [model-root] [--cpu | --parity].
//! Each input record is a little-endian u32 text ID followed by its 2048
//! final hidden f32 activations. Capture belongs to the Thinker, outside TTFA.

use makepad_ai_speech::token2wav::{Backend, Token2WavPipeline, PACKET_SAMPLES, SAMPLES_PER_CODE, SAMPLE_RATE};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[path = "../../../../../../platform/src/test_alloc.rs"]
mod test_alloc;

struct Token {
    id: u32,
    hidden: [f32; 2048],
}

fn fixture(path: &Path) -> Result<Vec<Token>, String> {
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    const RECORD: usize = 4 + 2048 * 4;
    if bytes.is_empty() || bytes.len() % RECORD != 0 {
        return Err("expected whole records of u32 token + 2048 f32 activations".into());
    }
    Ok(bytes.chunks_exact(RECORD).map(|row| {
        let id = u32::from_le_bytes(row[..4].try_into().unwrap());
        let mut hidden = [0.; 2048];
        for (v, src) in hidden.iter_mut().zip(row[4..].chunks_exact(4)) {
            *v = f32::from_le_bytes(src.try_into().unwrap());
        }
        Token { id, hidden }
    }).collect())
}

fn wav(path: &Path, samples: &[f32]) -> std::io::Result<()> {
    let len = u32::try_from(samples.len() * 2).ok().filter(|n| *n <= u32::MAX - 36)
        .ok_or_else(|| std::io::Error::other("PCM exceeds RIFF size"))?;
    let mut out = std::io::BufWriter::new(std::fs::File::create(path)?);
    out.write_all(b"RIFF")?;
    out.write_all(&(36 + len).to_le_bytes())?;
    out.write_all(b"WAVEfmt \x10\0\0\0\x01\0\x01\0")?;
    out.write_all(&(SAMPLE_RATE as u32).to_le_bytes())?;
    out.write_all(&(SAMPLE_RATE as u32 * 2).to_le_bytes())?;
    out.write_all(b"\x02\0\x10\0data")?;
    out.write_all(&len.to_le_bytes())?;
    for s in samples {
        out.write_all(&((s * 32767.).round() as i16).to_le_bytes())?;
    }
    out.flush()
}

struct Times {
    first: Duration,
    total: Duration,
    first_samples: usize,
}

fn render(pipeline: &mut Token2WavPipeline, tokens: &[Token], audio: &mut Vec<f32>, block: usize) -> Result<Times, String> {
    let mut packet = [0.; PACKET_SAMPLES];
    audio.clear();
    pipeline.reset();
    let mut first = Duration::ZERO;
    let mut first_samples = 0;
    let start = Instant::now();
    for token in tokens.iter().map(Some).chain([None]) {
        if let Some(token) = token {
            pipeline.push_spoken_token(token.id, &token.hidden)?;
        } else {
            pipeline.finish_turn();
        }
        loop {
            let n = pipeline.read_pcm(&mut packet[..block])?;
            if n == 0 { break; }
            if audio.is_empty() {
                first = start.elapsed();
                first_samples = n;
            }
            audio.extend_from_slice(&packet[..n]);
        }
    }
    if audio.is_empty() { return Err("Talker produced no audio".into()); }
    Ok(Times { first, total: start.elapsed(), first_samples })
}

fn report(label: &str, times: &Times, audio: &[f32]) {
    let seconds = audio.len() as f64 / SAMPLE_RATE as f64;
    let rest = seconds - times.first_samples as f64 / SAMPLE_RATE as f64;
    let steady = if rest > 0. { (times.total - times.first).as_secs_f64() / rest } else { 0. };
    println!("{label} first_samples={} TTFA={:.3}ms total={:.3}ms audio={seconds:.3}s RTF={:.4} steady_RTF={steady:.4}",
        times.first_samples, times.first.as_secs_f64() * 1000., times.total.as_secs_f64() * 1000.,
        times.total.as_secs_f64() / seconds);
}

fn main() -> Result<(), String> {
    #[cfg(target_os = "macos")]
    return makepad_ai_metal::run_model_worker("token2wav_bench", benchmark);
    #[cfg(not(target_os = "macos"))]
    benchmark()
}

fn benchmark() -> Result<(), String> {
    let mut args = std::env::args_os().skip(1);
    let usage = "usage: token2wav_bench <thinker.bin> <out.wav> [model-root] [--cpu | --parity]";
    let tokens = fixture(&PathBuf::from(args.next().ok_or(usage)?))?;
    let output = PathBuf::from(args.next().ok_or(usage)?);
    let mut root = None;
    let mut parity = false;
    let mut backend = if cfg!(target_os = "macos") { Backend::Metal } else { Backend::Cpu };
    for arg in args {
        if arg == "--cpu" { backend = Backend::Cpu; }
        else if arg == "--parity" { parity = true; }
        else if root.is_none() { root = Some(PathBuf::from(arg)); }
        else { return Err(usage.into()); }
    }
    if parity && backend != Backend::Metal { return Err("--parity needs Metal and CPU".into()); }
    let root = root.or_else(|| std::env::var_os("HOME").map(|p|
        PathBuf::from(p).join(".makepad/weights/omni/minicpm-o-5.5"))).ok_or(usage)?;
    let start = Instant::now();
    let mut pipeline = Token2WavPipeline::load(&root, backend)?;
    println!("{backend:?} load_and_setup={:.3}ms tokens={}", start.elapsed().as_secs_f64() * 1000., tokens.len());
    let mut reference = Vec::new();
    let cold = render(&mut pipeline, &tokens, &mut reference, PACKET_SAMPLES)?;
    report("initial", &cold, &reference);
    let mut audio = Vec::with_capacity(reference.len());
    for _ in 0..3 {
        let mut timings = None;
        let allocs = test_alloc::measured(|| {
            timings = Some(render(&mut pipeline, &tokens, &mut audio, PACKET_SAMPLES));
        });
        let times = timings.unwrap()?;
        report("warm", &times, &audio);
        let diff = audio.iter().zip(&reference).map(|(a, b)| (a - b).abs()).fold(0., f32::max);
        println!("Rust allocations={allocs} reset/replay max_abs={diff:.8}");
        if audio.len() != reference.len() || diff >= 1e-4 || allocs != 0 {
            return Err("warm replay mismatch or steady-state allocation".into());
        }
    }
    render(&mut pipeline, &tokens, &mut audio, SAMPLES_PER_CODE)?;
    let delta = audio.iter().zip(&reference).map(|(a, b)| (a - b).abs()).fold(0., f32::max);
    println!("40 ms vs 320 ms reads max_abs={delta:.8}");
    if audio.len() != reference.len() || delta >= 1e-4 {
        return Err("packet boundary mismatch".into());
    }
    drop(pipeline);
    if parity {
        let mut cpu = Token2WavPipeline::load(&root, Backend::Cpu)?;
        let times = render(&mut cpu, &tokens, &mut audio, PACKET_SAMPLES)?;
        report("CPU reference", &times, &audio);
        if audio.len() != reference.len() {
            return Err(format!("CPU and Metal lengths differ: {} vs {}", audio.len(), reference.len()));
        }
        let mut signal = 0f64;
        let mut noise = 0f64;
        let mut peak = 0f64;
        for (&a, &b) in audio.iter().zip(&reference) {
            let error = f64::from(a) - f64::from(b);
            peak = peak.max(error.abs());
            signal += f64::from(a).powi(2);
            noise += error * error;
        }
        println!("CPU vs Metal max_abs={peak:.8} SNR={:.2}dB", 10. * (signal / noise).log10());
    }
    let audio = reference;
    let rms = (audio.iter().map(|&v| f64::from(v).powi(2)).sum::<f64>() / audio.len() as f64).sqrt();
    let peak = audio.iter().map(|v| v.abs()).fold(0., f32::max);
    let bad = audio.iter().filter(|v| !v.is_finite()).count();
    let clips = audio.iter().filter(|v| v.abs() >= 1.).count();
    let seams = (PACKET_SAMPLES..audio.len()).step_by(PACKET_SAMPLES)
        .map(|i| (audio[i] - audio[i - 1]).abs()).fold(0., f32::max);
    println!("samples={} RMS={rms:.7} peak={peak:.7} nonfinite={bad} clipped={clips} max_packet_delta={seams:.7}", audio.len());
    if bad != 0 || clips != 0 || rms == 0. {
        return Err("invalid or silent speech output".into());
    }
    wav(&output, &audio).map_err(|e| e.to_string())
}
