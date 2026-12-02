//! Fuzz target for the audio files a peer can share (mp3, ogg/vorbis, flac, wav). Seeds are one
//! small file per format, built here with the in-repo encoders (a FLAC and a WAV by hand);
//! nothing is read from disk. Every input runs `ogg_codec` and `AudioStream::open` under tight
//! limits, reads every block into a `PeakFold`, and checks two differentials:
//! - a stream that reads to its end without error gives exactly the samples `decode_audio_limited`
//!   gives for the format the stream found, when that decode succeeds;
//! - after `seek(frame)`, on a fresh stream and on one that already read a block, the blocks that
//!   follow are the linear read's samples from the stream's position on, bit for bit, and the
//!   position is the frame clamped to the end. The frame is picked from the input's own hash.

use makepad_audio_decode::{decode_audio_limited, ogg_codec, AudioStream, Limits, PeakFold};
use makepad_audio_encode::{encode_vorbis, mp3::{encode_mp3, Mp3Options}, EncodeOptions};
use makepad_fuzz::{fnv1a64, Target};

const MAX_LEN: usize = 64 << 10;
const RATE: u32 = 48_000;
/// Small, so a forged header cannot make one input slow.
const LIMITS: Limits = Limits { max_frames: 48_000, max_channels: 8 };

/// Reads blocks to the end: the samples, or `None` when a block was an error (or the stream
/// never ended).
fn read_all(stream: &mut AudioStream<'_>, fold: Option<&mut PeakFold>) -> Option<Vec<f32>> {
    let channels = stream.channels();
    let mut fold = fold;
    let mut samples = Vec::new();
    for _ in 0..100_000 {
        match stream.next_block() {
            Ok(Some(block)) => {
                assert!(!block.is_empty() && block.len() % usize::from(channels) == 0, "a block is whole, nonempty frames");
                if let Some(fold) = fold.as_deref_mut() {
                    fold.push(block, channels);
                }
                samples.extend_from_slice(block);
            }
            Ok(None) => return Some(samples),
            Err(_) => return None,
        }
    }
    None
}

fn same_bits(what: &str, got: &[f32], want: &[f32]) {
    assert_eq!(got.len(), want.len(), "{what}: the sample count");
    if let Some(i) = got.iter().zip(want).position(|(a, b)| a.to_bits() != b.to_bits()) {
        panic!("{what}: sample {i} is {} and the reference has {}", got[i], want[i]);
    }
}

fn run(bytes: &[u8]) {
    let _ = ogg_codec(bytes);
    let Ok(mut stream) = AudioStream::open(bytes, LIMITS) else { return };
    let channels = usize::from(stream.channels());
    assert!(channels > 0 && channels <= LIMITS.max_channels, "an open stream has 1 to max_channels channels: {channels}");
    let format = stream.format();
    let mut fold = PeakFold::new(64);
    let Some(linear) = read_all(&mut stream, Some(&mut fold)) else { return };
    let frames = (linear.len() / channels) as u64;
    assert_eq!(stream.position(), frames, "the position is the frames read");
    let (peaks, folded) = fold.finish();
    assert_eq!(folded, frames, "the peak fold saw every frame");
    assert!(peaks.is_empty() == (frames == 0) && peaks.len() <= 64, "the fold gives at most one peak per bin");

    // (a) the stream reads what the whole-file decode reads.
    if let Ok(whole) = decode_audio_limited(bytes, format, LIMITS) {
        assert_eq!(whole.pcm_interleaved_f32.len() % usize::from(whole.channels.max(1)), 0, "the whole-file decode is whole interleaved frames");
        assert_eq!((whole.channels, whole.rate), (stream.channels(), stream.rate()), "the whole-file decode has the stream's layout");
        same_bits("stream against decode_audio_limited", &linear, &whole.pcm_interleaved_f32);
    }

    // (b) a seek's tail is the linear read's tail.
    let hash = fnv1a64(bytes);
    for (round, reread) in [false, true].into_iter().enumerate() {
        let Ok(mut seeked) = AudioStream::open(bytes, LIMITS) else { return };
        if reread {
            let _ = seeked.next_block();
        }
        let frame = (hash >> (round * 16)) % (frames + 2);
        if seeked.seek(frame).is_err() {
            continue;
        }
        let at = seeked.position();
        assert_eq!(at, frame.min(frames), "after seek({frame}) of {frames} frames the position is the frame, clamped to the end");
        let Some(tail) = read_all(&mut seeked, None) else { continue };
        same_bits(&format!("the tail after seek({frame})"), &tail, &linear[at as usize * channels..]);
    }
}

// ---------------------------------------------------------------------------------------------
// Seeds.

fn pcm(frames: usize) -> Vec<f32> {
    (0..frames).map(|i| 0.5 * (i as f32 * 440.0 / RATE as f32 * std::f32::consts::TAU).sin()).collect()
}

fn wav(frames: usize) -> Vec<u8> {
    let pcm = pcm(frames);
    let size = (pcm.len() * 4) as u32;
    let mut file = b"RIFF".to_vec();
    file.extend_from_slice(&(36 + size).to_le_bytes());
    file.extend_from_slice(b"WAVEfmt \x10\0\0\0\x01\0\x02\0");
    file.extend_from_slice(&RATE.to_le_bytes());
    file.extend_from_slice(&(RATE * 4).to_le_bytes());
    file.extend_from_slice(b"\x04\0\x10\0data");
    file.extend_from_slice(&size.to_le_bytes());
    for value in pcm {
        let sample = (value * 32767.0) as i16;
        file.extend_from_slice(&sample.to_le_bytes());
        file.extend_from_slice(&(-sample).to_le_bytes());
    }
    file
}

fn crc8(data: &[u8]) -> u8 {
    let mut crc = 0u8;
    for &b in data {
        crc ^= b;
        for _ in 0..8 {
            crc = if crc & 0x80 != 0 { (crc << 1) ^ 0x07 } else { crc << 1 };
        }
    }
    crc
}

fn crc16(data: &[u8]) -> u16 {
    let mut crc = 0u16;
    for &b in data {
        crc ^= u16::from(b) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 { (crc << 1) ^ 0x8005 } else { crc << 1 };
        }
    }
    crc
}

/// Mono 16-bit FLAC of VERBATIM frames of 200 samples.
fn flac(frames: usize) -> Vec<u8> {
    let pcm = pcm(frames);
    let mut file = b"fLaC\x80\0\0\x22".to_vec();
    let mut info = [0u8; 34];
    info[0..2].copy_from_slice(&200u16.to_be_bytes());
    info[2..4].copy_from_slice(&200u16.to_be_bytes());
    let packed = (u64::from(RATE) << 44) | (15u64 << 36) | frames as u64;
    info[10..18].copy_from_slice(&packed.to_be_bytes());
    file.extend_from_slice(&info);
    for (i, block) in pcm.chunks(200).enumerate() {
        let start = file.len();
        file.extend_from_slice(&[0xff, 0xf8, 0x60, 0, i as u8, (block.len() - 1) as u8]);
        file.push(crc8(&file[start..]));
        file.push(2); // VERBATIM, no wasted bits
        for &sample in block {
            file.extend_from_slice(&((sample * 32767.0) as i16).to_be_bytes());
        }
        let crc = crc16(&file[start..]);
        file.extend_from_slice(&crc.to_be_bytes());
    }
    file
}

fn seeds(out: &mut Vec<Vec<u8>>) {
    out.push(wav(300));
    out.push(flac(500));
    out.push(encode_vorbis(RATE, 1, &pcm(600), &EncodeOptions { threads: 1, ..Default::default() }).expect("a Vorbis seed"));
    out.push(encode_mp3(RATE, 1, &pcm(1300), &Mp3Options { threads: 1, ..Default::default() }).expect("an MP3 seed"));
}

const DICT: &[&[u8]] = &[
    b"RIFF", b"WAVE", b"fmt ", b"data", b"fLaC", b"OggS", b"\x01vorbis", b"\x03vorbis", b"\x05vorbis", b"OpusHead",
    b"ID3", b"Xing", b"Info", b"LAME", &[0xff, 0xfb], &[0xff, 0xf8], &[0x80, 0, 0, 0x22], &[0, 2], &[1, 0], &[0x10, 0],
];

static AUDIO_STREAM: Target = Target { name: "audio_stream", run, seeds, dict: DICT, max_len: MAX_LEN, smoke_execs: AUDIO_STREAM_EXECS, ..Target::BASE };
const AUDIO_STREAM_REGRESS: &[(&str, &[u8])] = &[
    ("a 2-channel WAV whose data ends inside a frame (the whole-file decode kept a partial frame)",
     b"\x52\x49\x46\x46\xd4\x04\x00\x00\x57\x41\x56\x45\x66\x6d\x74\x20\x10\x00\x00\x00\x01\x00\x02\x00\x80\xbb\x00\x00\x00\xee\x02\x00\x04\x00\x10\x00\x64\x61\x74\x61\xb0\x04\x00\x00\x00\x00"),
];
/// A run decodes a file up to four times (linear, whole file, two seeks), and an MP3 or Vorbis
/// run costs the most; this count keeps the test inside the time budget under the JIT.
const AUDIO_STREAM_EXECS: u32 = 300;

#[test]
fn fuzz_audio_stream() {
    makepad_fuzz::run(&AUDIO_STREAM, AUDIO_STREAM_REGRESS)
}
