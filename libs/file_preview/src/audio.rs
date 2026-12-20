use makepad_audio_decode::{AudioStream, Limits};
use makepad_widgets::{AudioBuffer, Cx, CxMediaApi};
use std::{
    io,
    sync::{Arc, atomic::{AtomicU32, AtomicUsize, Ordering}},
};

pub const AUDIO_BYTES: usize = 8 * 1024 * 1024;
const PCM_FRAMES: usize = 32 * 1024 * 1024 / size_of::<[f32; 2]>();
pub const BINS: usize = 128;

pub struct Audio {
    pub rate: u32,
    pub channels: u16,
    pub waveform: [f32; BINS],
    pub samples: Vec<[f32; 2]>,
    pub partial: bool,
}

impl Audio {
    pub fn seconds(&self) -> f64 {
        self.samples.len() as f64 / self.rate as f64
    }

    pub(crate) fn decode(bytes: &[u8], len: u64, stale: &dyn Fn() -> bool) -> io::Result<Self> {
        let mut stream = AudioStream::open(bytes, Limits::default()).map_err(io::Error::other)?;
        let rate = stream.rate();
        let channels = stream.channels();
        let mut partial = len > bytes.len() as u64;
        let mut samples = Vec::new();
        loop {
            crate::check(stale)?;
            let block = match stream.next_block() {
                Ok(Some(block)) => block,
                Ok(None) => break,
                Err(_) if partial && !samples.is_empty() => break,
                Err(e) => return Err(io::Error::other(e)),
            };
            let room = PCM_FRAMES - samples.len();
            let frames = block.chunks_exact(channels as usize);
            let full = frames.len() > room;
            samples.extend(frames.take(room).map(|p| [p[0], p[1.min(p.len() - 1)]]));
            if full {
                partial = true;
                break;
            }
        }
        if samples.is_empty() {
            return Err(io::Error::other("No audio frames"));
        }
        let mut waveform = [0.0; BINS];
        for (i, bin) in waveform.iter_mut().enumerate() {
            crate::check(stale)?;
            let start = i * samples.len() / BINS;
            let end = ((i + 1) * samples.len() / BINS).max(start + 1);
            let power: f32 = samples[start..end].iter().map(|[l, r]| l * l + r * r).sum();
            *bin = (power / (2 * (end - start)) as f32).sqrt().min(1.0);
        }
        Ok(Self { rate, channels, waveform, samples, partial })
    }
}

// Single producer on the UI thread, single consumer in the audio callback.
// Only the short ring is shared. The decoded clip stays on the UI thread.
struct Ring {
    frames: Vec<[AtomicU32; 2]>,
    cursor: AtomicUsize,
    end: AtomicUsize,
}

impl Ring {
    fn new(rate: u32, start: usize) -> Self {
        // A quarter second of headroom for scheduling jitter. If the UI
        // pauses longer, the consumer emits silence until it catches up.
        let frames = (0..rate.div_ceil(4)).map(|_| [AtomicU32::new(0), AtomicU32::new(0)]).collect();
        Self { frames, cursor: AtomicUsize::new(start), end: AtomicUsize::new(start) }
    }

    fn fill(&self, samples: &[[f32; 2]]) -> f64 {
        let start = self.cursor.load(Ordering::Acquire).min(samples.len());
        let end = (start + self.frames.len()).min(samples.len());
        let written = self.end.load(Ordering::Relaxed);
        for i in written..end {
            let frame = &self.frames[i % self.frames.len()];
            frame[0].store(samples[i][0].to_bits(), Ordering::Relaxed);
            frame[1].store(samples[i][1].to_bits(), Ordering::Relaxed);
        }
        self.end.store(end, Ordering::Release);
        start as f64 / samples.len() as f64
    }

    fn render(&self, position: &mut f64, step: f64, out: &mut AudioBuffer) {
        out.zero();
        let end = self.end.load(Ordering::Acquire);
        for i in 0..out.frame_count() {
            let at = *position as usize;
            if at >= end { break; }
            let frame = &self.frames[at % self.frames.len()];
            for (channel, sample) in frame.iter().take(out.channel_count()).enumerate() {
                out.channel_mut(channel)[i] = f32::from_bits(sample.load(Ordering::Relaxed));
            }
            *position += step;
        }
        self.cursor.store(*position as usize, Ordering::Release);
    }
}

pub(crate) struct Playback(Arc<Ring>);

impl Playback {
    pub fn start(cx: &mut Cx, audio: &Audio, progress: f64) -> Self {
        let mut frame = if progress < 1. { (progress * audio.samples.len() as f64).floor() } else { 0. };
        let ring = Arc::new(Ring::new(audio.rate, frame as usize));
        ring.fill(&audio.samples);
        let source = ring.clone();
        let rate = audio.rate as f64;
        cx.audio_output(0, move |info, out| {
            source.render(&mut frame, rate / info.sample_rate.max(1.), out);
        });
        Self(ring)
    }

    pub fn advance(&self, audio: &Audio) -> f64 {
        self.0.fill(&audio.samples)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_wraps_and_silences_underruns_without_skipping_input() {
        let ring = Ring::new(8, 0);
        let samples = [[0.1, 0.5], [0.2, 0.4], [0.3, 0.6]];
        let mut buffer = AudioBuffer::new_with_size(3, 2);
        let mut position = 0.;
        assert_eq!(ring.fill(&samples), 0.);
        ring.render(&mut position, 1., &mut buffer);
        assert_eq!(buffer.channel(0), [0.1, 0.2, 0.]);
        assert_eq!(ring.fill(&samples), 2. / 3.);
        ring.render(&mut position, 0.5, &mut buffer);
        assert_eq!(buffer.channel(1), [0.6, 0.6, 0.]);
        assert_eq!(ring.fill(&samples), 1.);
    }

    #[test]
    fn wav_header_and_rms() {
        let mut wav = b"RIFF(\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0data\x04\0\0\0".to_vec();
        wav.extend_from_slice(&[0, 0, 0, 64]);
        let audio = Audio::decode(&wav, wav.len() as u64, &|| false).unwrap();
        assert_eq!((audio.rate, audio.channels), (8000, 1));
        assert_eq!(audio.waveform[0], 0.0);
        assert_eq!(audio.waveform[127], 0.5);
        assert_eq!(audio.samples[1], [0.5; 2]);
    }
}
