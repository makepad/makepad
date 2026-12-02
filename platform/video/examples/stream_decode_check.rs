//! stream_decode_check <in.h264|in.h265>... [--cpu]: the platform's stream decoder (as the Desk Link
//! viewer drives it: GPU pictures, one access unit per push) over Annex-B files, without a
//! window. Prints the pictures decoded, their size and chroma, whether the session runs on the
//! hardware decoder and the decode time per picture; exits 1 unless every picture decoded.
//! `.h265` / `.hevc` (or `--hevc`): H.265, else H.264.
//!
//! Several files (a file may repeat): each decodes on its own thread at once, as the viewer
//! decodes a banded stream (a decoder thread per stream); the last line is the wall time per
//! picture of them all together, what bounds the viewer's picture rate.
//!
//! `--live` measures latency at `--fps N` (default 30). On Linux, `--engine <element>`
//! measures a single live decoder entry, including any settings in the same argument.

use makepad_video::{annex_b, DecodedFrame, StreamVideoCodec, VideoFileError, VideoStreamDecoder};
use std::time::{Duration, Instant};

struct Run {
    line: String,
    pictures: i64,
    ok: bool,
}

#[derive(Clone)]
struct Options {
    hevc: bool,
    cpu: bool,
    live: bool,
    fps: u32,
    #[cfg(target_os = "linux")]
    engine: Option<String>,
}

fn for_each_unit(data: &[u8], hevc: bool, mut push: impl FnMut(&[u8]) -> Result<(), VideoFileError>) -> Result<(), VideoFileError> {
    let mut unit = Vec::new();
    for nal in annex_b::split_annex_b(data) {
        unit.extend_from_slice(&[0, 0, 0, 1]);
        unit.extend_from_slice(nal);
        let vcl = if hevc { annex_b::hevc_nal_unit_type(nal) < 32 } else { matches!(annex_b::nal_unit_type(nal), 1 | 5) };
        if vcl {
            push(&unit)?;
            unit.clear();
        }
    }
    Ok(())
}

#[derive(Default)]
struct LiveTiming {
    // PTS is the picture's index. Take its timestamp once, even if output is reordered.
    pushed: Vec<Option<Instant>>,
    latencies: Vec<Duration>,
    decode_time: Duration,
}

impl LiveTiming {
    fn collect(&mut self, decoder: &mut VideoStreamDecoder, frames: &mut Vec<DecodedFrame>, started: Instant) -> Result<(), VideoFileError> {
        let arrived = Instant::now();
        self.decode_time += arrived - started;
        for frame in frames.drain(..) {
            let pushed = usize::try_from(frame.pts_100ns).ok()
                .and_then(|index| self.pushed.get_mut(index))
                .and_then(Option::take)
                .ok_or_else(|| VideoFileError::new(format!("unexpected output PTS {}", frame.pts_100ns)))?;
            self.latencies.push(arrived - pushed);
            decoder.recycle(frame.nv12);
        }
        Ok(())
    }

    fn poll_until(&mut self, decoder: &mut VideoStreamDecoder, frames: &mut Vec<DecodedFrame>, deadline: Instant) -> Result<(), VideoFileError> {
        while self.latencies.len() < self.pushed.len() && Instant::now() < deadline {
            let started = Instant::now();
            decoder.ready_into(frames)?;
            self.collect(decoder, frames, started)?;
            if self.latencies.len() < self.pushed.len() {
                std::thread::sleep(Duration::from_millis(1).min(deadline.saturating_duration_since(Instant::now())));
            }
        }
        Ok(())
    }
}

fn decode_live(path: &str, data: &[u8], hevc: bool, fps: u32, mut decoder: VideoStreamDecoder) -> Result<Run, VideoFileError> {
    let mut timing = LiveTiming::default();
    let mut frames = Vec::new();
    let mut first_push = None;
    for_each_unit(data, hevc, |unit| {
        let pictures = timing.pushed.len();
        let first = *first_push.get_or_insert_with(Instant::now);
        let due = first + Duration::from_secs_f64(pictures as f64 / f64::from(fps));
        timing.poll_until(&mut decoder, &mut frames, due)?;
        if let Some(remaining) = due.checked_duration_since(Instant::now()) {
            std::thread::sleep(remaining);
        }
        let started = Instant::now();
        timing.pushed.push(Some(started));
        decoder.push_packet_into(unit, pictures as i64, &mut frames)?;
        timing.collect(&mut decoder, &mut frames, started)
    })?;
    timing.poll_until(&mut decoder, &mut frames, Instant::now() + Duration::from_millis(500))?;

    let pictures = timing.pushed.len();
    let decoded = timing.latencies.len();
    timing.latencies.sort_unstable();
    let latency = if decoded == 0 {
        "p50 n/a, p95 n/a, max n/a".to_owned()
    } else {
        let ms = |percent: usize| timing.latencies[(decoded * percent).div_ceil(100) - 1].as_secs_f64() * 1000.0;
        format!("p50 {:.2} ms, p95 {:.2} ms, max {:.2} ms", ms(50), ms(95), ms(100))
    };
    let line = format!("{path}: {pictures} pictures, {decoded} decoded, {latency}, {:.2} ms decode per picture, decoder: {}, hardware: {:?}",
        timing.decode_time.as_secs_f64() * 1000.0 / pictures.max(1) as f64,
        decoder.name().as_deref().unwrap_or("not reported"), decoder.hardware());
    Ok(Run { line, pictures: pictures as i64, ok: decoded > 0 && decoded == pictures })
}

fn decode(path: &str, options: &Options) -> Result<Run, VideoFileError> {
    let data = std::fs::read(path).unwrap_or_else(|e| {
        eprintln!("{path}: {e}");
        std::process::exit(2)
    });
    let hevc = path.ends_with(".h265") || path.ends_with(".hevc") || options.hevc;
    let codec = if hevc { StreamVideoCodec::Hevc } else { StreamVideoCodec::H264 };
    if options.live {
        #[cfg(target_os = "linux")]
        let decoder = match &options.engine {
            Some(element) => VideoStreamDecoder::new_low_latency_engine(codec, element)?,
            None => VideoStreamDecoder::new_low_latency(codec)?,
        };
        #[cfg(not(target_os = "linux"))]
        let decoder = VideoStreamDecoder::new_low_latency(codec)?;
        return decode_live(path, &data, hevc, options.fps, decoder);
    }
    let mut decoder = (if options.cpu { VideoStreamDecoder::new(codec) } else { VideoStreamDecoder::new_gpu(codec) }).unwrap_or_else(|e| {
        eprintln!("decoder: {e:?}");
        std::process::exit(1)
    });
    let (mut pictures, mut decoded, mut failed, mut full_chroma) = (0i64, 0i64, 0u32, None);
    let mut size = (0, 0);
    let started = std::time::Instant::now();
    for_each_unit(&data, hevc, |unit| {
        match decoder.push_packet(unit, pictures) {
            Ok(frames) => {
                for f in frames {
                    decoded += 1;
                    size = (f.width, f.height);
                    if let Some(g) = &f.gpu {
                        full_chroma = Some(g.full_chroma);
                    }
                }
            }
            Err(e) => {
                failed += 1;
                if failed <= 3 {
                    eprintln!("picture {pictures}: {e:?}");
                }
            }
        }
        pictures += 1;
        Ok(())
    })?;
    if let Ok(frames) = decoder.flush() {
        decoded += frames.len() as i64;
    }
    // Linux's non-live decodebin does not identify the decoder it plugged.
    #[cfg(target_os = "linux")]
    let hardware = None;
    #[cfg(not(target_os = "linux"))]
    let hardware = decoder.hardware();
    let line = format!(
        "{} {}: {pictures} pictures, {decoded} decoded, {failed} failed, {}x{}, chroma {}, {:.2} ms per picture, hardware decoder: {}",
        if hevc { "H.265" } else { "H.264" },
        path,
        size.0,
        size.1,
        match full_chroma {
            Some(true) => "4:4:4",
            Some(false) => "4:2:0",
            None => "(cpu nv12)",
        },
        started.elapsed().as_secs_f64() * 1000.0 / pictures.max(1) as f64,
        match hardware {
            Some(true) => "yes",
            Some(false) => "NO (software)",
            None => "not reported",
        }
    );
    Ok(Run { line, pictures, ok: decoded > 0 && decoded == pictures })
}

fn usage() -> ! {
    eprintln!("usage: stream_decode_check <in.h264|in.h265>... [--hevc] [--cpu] [--live] [--fps N]");
    #[cfg(target_os = "linux")]
    eprintln!("       --engine <element> selects one GStreamer decoder and implies --live");
    std::process::exit(2)
}

fn main() {
    let mut args = std::env::args().skip(1);
    let mut files = Vec::new();
    let mut options = Options {
        hevc: false, cpu: false, live: false, fps: 30,
        #[cfg(target_os = "linux")]
        engine: None,
    };
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--hevc" => options.hevc = true,
            "--cpu" => options.cpu = true,
            "--live" => options.live = true,
            "--fps" => options.fps = args.next().and_then(|s| s.parse().ok()).filter(|&n| n > 0).unwrap_or_else(|| usage()),
            #[cfg(target_os = "linux")]
            "--engine" => {
                options.engine = Some(args.next().filter(|s| !s.starts_with("--")).unwrap_or_else(|| usage()));
                options.live = true;
            }
            flag if flag.starts_with("--") => usage(),
            _ => files.push(arg),
        }
    }
    if files.is_empty() {
        usage();
    }
    let started = std::time::Instant::now();
    let threads: Vec<_> = files.into_iter().map(|path| {
        let options = options.clone();
        std::thread::spawn(move || decode(&path, &options).unwrap_or_else(|e| {
            eprintln!("{path}: {e}");
            std::process::exit(1)
        }))
    }).collect();
    let runs: Vec<Run> = threads.into_iter().map(|t| t.join().unwrap()).collect();
    for r in &runs {
        println!("{}", r.line);
    }
    if !options.live && runs.len() > 1 {
        let most = runs.iter().map(|r| r.pictures).max().unwrap_or(0);
        println!("together ({} streams at once): {:.2} ms per picture", runs.len(), started.elapsed().as_secs_f64() * 1000.0 / most.max(1) as f64);
    }
    std::process::exit(if runs.iter().all(|r| r.ok) { 0 } else { 1 });
}
