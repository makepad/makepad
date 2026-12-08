#![forbid(unsafe_code)]

//! Host audio packet decoders normalizing Opus, AAC, Vorbis, MP3, FLAC, and PCM
//! to canonical 48 kHz interleaved stereo `f32` for [`crate::audio_mixer::BrowserAudioMixer`].

use crate::audio_mixer::MIXER_SAMPLE_RATE;
use makepad_audio_decode::vorbis::VorbisDecoder;
use makepad_audio_decode::{decode_audio, AudioFormat};
use makepad_opus::{Channels as OpusChannels, Decoder as OpusDecoder};
use makepad_video::{AudioStreamDecoder, CloseRequest};
use makepad_web_types::media::{
    AudioCodecConfig, AudioCodecKind, EncodedAudioPacket, MediaDecodeError,
};
use std::sync::OnceLock;

/// Maximum Opus packet duration per RFC 6716 is 120 ms = 5760 frames at 48 kHz.
const OPUS_MAX_PACKET_FRAMES: usize = 5760;

/// Unified host audio decoder owned by a media worker thread.
pub enum HostAudioDecoder {
    Opus {
        decoder: OpusDecoder,
        pre_skip_remaining: u32,
        gain_linear: f32,
        scratch: Vec<f32>,
    },
    Aac {
        decoder: AudioStreamDecoder,
        declared_rate: u32,
        declared_channels: u8,
        pre_skip_remaining: u32,
        scratch: Vec<f32>,
    },
    Vorbis(VorbisPacketAdapter),
    Progressive {
        kind: AudioCodecKind,
        sample_rate: u32,
        channels: u8,
        pending_bytes: Vec<u8>,
        first_pts_ns: Option<i64>,
    },
}

impl HostAudioDecoder {
    pub fn open(config: &AudioCodecConfig, close: CloseRequest) -> Result<Self, MediaDecodeError> {
        match config.codec {
            AudioCodecKind::Opus => {
                let gain_linear = if config.output_gain_q8 == 0 {
                    1.0
                } else {
                    10.0_f32.powf(f32::from(config.output_gain_q8) / (256.0 * 20.0))
                };
                Ok(Self::Opus {
                    decoder: OpusDecoder::new(OpusChannels::Stereo),
                    pre_skip_remaining: config.pre_skip_frames,
                    gain_linear,
                    scratch: vec![0.0; OPUS_MAX_PACKET_FRAMES * 2],
                })
            }
            AudioCodecKind::Aac => {
                let decoder = AudioStreamDecoder::new_aac(
                    &config.extra_data,
                    config.sample_rate.max(8_000),
                    config.channels.clamp(1, 8),
                    close,
                )
                .map_err(|e| MediaDecodeError::UnsupportedCodec(format!("AAC: {e}")))?;
                Ok(Self::Aac {
                    decoder,
                    declared_rate: config.sample_rate.max(8_000),
                    declared_channels: config.channels.clamp(1, 8),
                    pre_skip_remaining: config.pre_skip_frames,
                    scratch: Vec::new(),
                })
            }
            AudioCodecKind::Vorbis => Ok(Self::Vorbis(VorbisPacketAdapter::new(&config.extra_data)?)),
            AudioCodecKind::Mp3 | AudioCodecKind::Flac | AudioCodecKind::Pcm => {
                Ok(Self::Progressive {
                    kind: config.codec,
                    sample_rate: config.sample_rate.max(8_000),
                    channels: config.channels.clamp(1, 8),
                    pending_bytes: Vec::new(),
                    first_pts_ns: None,
                })
            }
        }
    }

    /// Reset internal decoder state after a seek flush.
    pub fn reset(&mut self) {
        match self {
            Self::Opus {
                decoder,
                pre_skip_remaining,
                ..
            } => {
                decoder.reset();
                *pre_skip_remaining = 0;
            }
            Self::Aac { scratch, .. } => {
                scratch.clear();
            }
            Self::Vorbis(v) => v.reset(),
            Self::Progressive {
                pending_bytes,
                first_pts_ns,
                ..
            } => {
                pending_bytes.clear();
                *first_pts_ns = None;
            }
        }
    }

    /// Decode one compressed packet, appending normalized 48 kHz interleaved stereo PCM into `out`
    /// and returning the adjusted starting PTS in nanoseconds.
    pub fn decode_packet(
        &mut self,
        pkt: &EncodedAudioPacket,
        out: &mut Vec<f32>,
    ) -> Result<i64, MediaDecodeError> {
        out.clear();
        match self {
            Self::Opus {
                decoder,
                pre_skip_remaining,
                gain_linear,
                scratch,
            } => {
                let frames = decoder
                    .decode(&pkt.bytes, scratch)
                    .map_err(|e| MediaDecodeError::DecodeFailed(format!("opus: {e:?}")))?;
                let mut start_frame = 0usize;
                let mut pts_ns = pkt.pts_ns;
                if *pre_skip_remaining > 0 {
                    let skip = (*pre_skip_remaining as usize).min(frames);
                    *pre_skip_remaining -= skip as u32;
                    start_frame = skip;
                    pts_ns = pts_ns.saturating_add(
                        ((skip as i128 * 1_000_000_000) / i128::from(MIXER_SAMPLE_RATE)) as i64,
                    );
                }
                let mut end_frame = frames;
                if pkt.discard_padding_ns > 0 {
                    let trim = ((pkt.discard_padding_ns as i128 * i128::from(MIXER_SAMPLE_RATE))
                        / 1_000_000_000) as usize;
                    end_frame = end_frame.saturating_sub(trim).max(start_frame);
                }
                if end_frame > start_frame {
                    let slice = &scratch[start_frame * 2..end_frame * 2];
                    if (*gain_linear - 1.0).abs() < 1e-6 {
                        out.extend_from_slice(slice);
                    } else {
                        let g = *gain_linear;
                        out.extend(slice.iter().map(|&s| s * g));
                    }
                }
                Ok(pts_ns)
            }
            Self::Aac {
                decoder,
                declared_rate,
                declared_channels,
                pre_skip_remaining,
                scratch,
            } => {
                scratch.clear();
                decoder
                    .push_packet_into(&pkt.bytes, pkt.pts_ns / 100, scratch)
                    .map_err(|e| MediaDecodeError::DecodeFailed(format!("aac: {e}")))?;
                let (rate, channels) = decoder
                    .output_format()
                    .unwrap_or((*declared_rate, *declared_channels));
                let mut normalized = Vec::new();
                resample_to_48k_stereo(scratch, rate, channels, &mut normalized);
                let total_frames = normalized.len() / 2;
                let skip = (*pre_skip_remaining as usize).min(total_frames);
                *pre_skip_remaining -= skip as u32;
                if skip < total_frames {
                    out.extend_from_slice(&normalized[skip * 2..]);
                }
                let pts_ns = pkt.pts_ns.saturating_add(
                    ((skip as i128 * 1_000_000_000) / i128::from(MIXER_SAMPLE_RATE)) as i64,
                );
                Ok(pts_ns)
            }
            Self::Vorbis(adapter) => {
                adapter.decode_packet(&pkt.bytes, out)?;
                Ok(pkt.pts_ns)
            }
            Self::Progressive {
                kind,
                sample_rate,
                channels,
                pending_bytes,
                first_pts_ns,
            } => {
                if *kind == AudioCodecKind::Pcm {
                    // Interleaved little-endian 16-bit PCM.
                    let mut raw = Vec::with_capacity(pkt.bytes.len() / 2);
                    for pair in pkt.bytes.chunks_exact(2) {
                        let s = i16::from_le_bytes([pair[0], pair[1]]);
                        raw.push(f32::from(s) / 32768.0);
                    }
                    resample_to_48k_stereo(&raw, *sample_rate, *channels, out);
                    return Ok(pkt.pts_ns);
                }
                if first_pts_ns.is_none() {
                    *first_pts_ns = Some(pkt.pts_ns);
                }
                pending_bytes.extend_from_slice(&pkt.bytes);
                Ok(pkt.pts_ns)
            }
        }
    }

    /// Flush any buffered samples at end-of-stream into `out`, returning optional start PTS.
    pub fn flush(&mut self, out: &mut Vec<f32>) -> Result<Option<i64>, MediaDecodeError> {
        out.clear();
        match self {
            Self::Aac {
                decoder,
                declared_rate,
                declared_channels,
                scratch,
                ..
            } => {
                scratch.clear();
                decoder
                    .flush_into(scratch)
                    .map_err(|e| MediaDecodeError::DecodeFailed(format!("aac flush: {e}")))?;
                if !scratch.is_empty() {
                    let (rate, channels) = decoder
                        .output_format()
                        .unwrap_or((*declared_rate, *declared_channels));
                    resample_to_48k_stereo(scratch, rate, channels, out);
                }
                Ok(None)
            }
            Self::Progressive {
                kind,
                pending_bytes,
                first_pts_ns,
                ..
            } => {
                if pending_bytes.is_empty() {
                    return Ok(None);
                }
                let fmt = match kind {
                    AudioCodecKind::Mp3 => AudioFormat::Mp3,
                    AudioCodecKind::Flac => AudioFormat::Flac,
                    _ => return Ok(None),
                };
                let decoded = decode_audio(pending_bytes, fmt)
                    .map_err(|e| MediaDecodeError::DecodeFailed(format!("progressive audio: {e:?}")))?;
                pending_bytes.clear();
                resample_to_48k_stereo(
                    &decoded.pcm_interleaved_f32,
                    decoded.rate,
                    decoded.channels.min(8) as u8,
                    out,
                );
                Ok(*first_pts_ns)
            }
            Self::Opus { .. } | Self::Vorbis(_) => Ok(None),
        }
    }
}

/// Normalize interleaved `f32` PCM from `(src_rate, src_channels)` to 48 kHz interleaved stereo.
pub fn resample_to_48k_stereo(src: &[f32], src_rate: u32, src_channels: u8, dst: &mut Vec<f32>) {
    let ch = usize::from(src_channels.max(1));
    let in_frames = src.len() / ch;
    if in_frames == 0 || src_rate == 0 {
        return;
    }
    let read_stereo = |frame: usize| -> (f32, f32) {
        let base = frame * ch;
        let l = src[base];
        let r = if ch >= 2 { src[base + 1] } else { l };
        (l, r)
    };
    if src_rate == MIXER_SAMPLE_RATE {
        dst.reserve(in_frames * 2);
        for i in 0..in_frames {
            let (l, r) = read_stereo(i);
            dst.push(l);
            dst.push(r);
        }
        return;
    }
    let out_frames = ((in_frames as u128 * u128::from(MIXER_SAMPLE_RATE)) / u128::from(src_rate))
        .max(1) as usize;
    dst.reserve(out_frames * 2);
    let step = f64::from(src_rate) / f64::from(MIXER_SAMPLE_RATE);
    for i in 0..out_frames {
        let pos = i as f64 * step;
        let idx = (pos.floor() as usize).min(in_frames - 1);
        let frac = (pos - idx as f64) as f32;
        let (l0, r0) = read_stereo(idx);
        let (l1, r1) = read_stereo((idx + 1).min(in_frames - 1));
        dst.push(l0 + (l1 - l0) * frac);
        dst.push(r0 + (r1 - r0) * frac);
    }
}

/// WebM `A_VORBIS` packet decoder wrapping [`makepad_audio_decode::vorbis::VorbisDecoder`]
/// by encapsulating the Xiph-laced 3 header packets + `(prev_packet, cur_packet)` in Ogg pages.
pub struct VorbisPacketAdapter {
    header_pages: Vec<u8>,
    header_next_seq: u32,
    sample_rate: u32,
    channels: u8,
    prev_packet: Option<Vec<u8>>,
}

impl VorbisPacketAdapter {
    /// Parse Matroska/WebM Xiph-laced `CodecPrivate` (3 Vorbis header packets) and validate them.
    pub fn new(codec_private: &[u8]) -> Result<Self, MediaDecodeError> {
        let (ident, comment, setup) = split_xiph_vorbis_headers(codec_private)?;
        let mut header_pages = Vec::new();
        let mut seq = 0u32;
        append_ogg_packet(&mut header_pages, ident, 0x02, 0, &mut seq);
        append_ogg_packet(&mut header_pages, comment, 0x00, 0, &mut seq);
        append_ogg_packet(&mut header_pages, setup, 0x00, 0, &mut seq);
        let probe = VorbisDecoder::new(&header_pages)
            .map_err(|e| MediaDecodeError::DecodeFailed(format!("vorbis headers: {e:?}")))?;
        let sample_rate = probe.rate();
        let channels = probe.channels().clamp(1, 8) as u8;
        Ok(Self {
            header_pages,
            header_next_seq: seq,
            sample_rate,
            channels,
            prev_packet: None,
        })
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub fn channels(&self) -> u8 {
        self.channels
    }

    pub fn reset(&mut self) {
        self.prev_packet = None;
    }

    /// Decode one raw Vorbis audio packet, appending 48 kHz stereo PCM into `out`.
    pub fn decode_packet(&mut self, packet: &[u8], out: &mut Vec<f32>) -> Result<(), MediaDecodeError> {
        let Some(prev) = self.prev_packet.replace(packet.to_vec()) else {
            // Vorbis overlap-add requires two consecutive packets before the first samples complete.
            return Ok(());
        };
        let mut ogg = self.header_pages.clone();
        let mut seq = self.header_next_seq;
        append_ogg_packet(&mut ogg, &prev, 0x00, u64::MAX, &mut seq);
        append_ogg_packet(&mut ogg, packet, 0x00, u64::MAX, &mut seq);
        let mut dec = VorbisDecoder::new(&ogg)
            .map_err(|e| MediaDecodeError::DecodeFailed(format!("vorbis open: {e:?}")))?;
        let mut raw = Vec::new();
        while let Some(block) = dec
            .next_block()
            .map_err(|e| MediaDecodeError::DecodeFailed(format!("vorbis block: {e:?}")))?
        {
            raw.extend_from_slice(block);
        }
        resample_to_48k_stereo(&raw, self.sample_rate, self.channels, out);
        Ok(())
    }
}

/// Split WebM `A_VORBIS` `CodecPrivate` into `(ident, comment, setup)` packets.
pub fn split_xiph_vorbis_headers(data: &[u8]) -> Result<(&[u8], &[u8], &[u8]), MediaDecodeError> {
    if data.first().copied() != Some(2) {
        return Err(MediaDecodeError::DecodeFailed(
            "vorbis CodecPrivate must begin with Xiph packet count 2".into(),
        ));
    }
    let mut pos = 1usize;
    let mut read_xiph = || -> Result<usize, MediaDecodeError> {
        let mut total = 0usize;
        loop {
            let b = *data
                .get(pos)
                .ok_or_else(|| MediaDecodeError::DecodeFailed("truncated vorbis Xiph lace".into()))?;
            pos += 1;
            total = total
                .checked_add(usize::from(b))
                .ok_or_else(|| MediaDecodeError::DecodeFailed("vorbis Xiph overflow".into()))?;
            if b < 255 {
                return Ok(total);
            }
        }
    };
    let len0 = read_xiph()?;
    let len1 = read_xiph()?;
    let end0 = pos
        .checked_add(len0)
        .ok_or_else(|| MediaDecodeError::DecodeFailed("vorbis header 0 bounds".into()))?;
    let end1 = end0
        .checked_add(len1)
        .ok_or_else(|| MediaDecodeError::DecodeFailed("vorbis header 1 bounds".into()))?;
    if end1 > data.len() {
        return Err(MediaDecodeError::DecodeFailed(
            "vorbis CodecPrivate shorter than Xiph header lengths".into(),
        ));
    }
    Ok((&data[pos..end0], &data[end0..end1], &data[end1..]))
}

fn ogg_crc(bytes: &[u8]) -> u32 {
    static TABLE: OnceLock<[u32; 256]> = OnceLock::new();
    let table = TABLE.get_or_init(|| {
        let mut t = [0u32; 256];
        for (i, slot) in t.iter_mut().enumerate() {
            let mut r = (i as u32) << 24;
            for _ in 0..8 {
                r = if r & 0x8000_0000 != 0 {
                    (r << 1) ^ 0x04c1_1db7
                } else {
                    r << 1
                };
            }
            *slot = r;
        }
        t
    });
    let mut crc = 0u32;
    for &b in bytes {
        crc = (crc << 8) ^ table[(((crc >> 24) as u8) ^ b) as usize];
    }
    crc
}

/// Wrap one packet into one or more valid CRC-32 Ogg pages (handles packets > 65025 bytes).
fn append_ogg_packet(out: &mut Vec<u8>, packet: &[u8], first_flags: u8, granule: u64, seq: &mut u32) {
    // Each page carries up to 255 segments of 255 bytes each.
    let mut off = 0usize;
    let mut continued = false;
    loop {
        let remaining = packet.len() - off;
        let max_body = 255 * 255;
        let (chunk_len, finishes) = if remaining < max_body {
            (remaining, true)
        } else {
            (max_body, false)
        };
        let chunk = &packet[off..off + chunk_len];
        let mut lacing = Vec::new();
        let mut rem = chunk_len;
        while rem >= 255 {
            lacing.push(255u8);
            rem -= 255;
        }
        if finishes {
            lacing.push(rem as u8);
        }
        let page_start = out.len();
        let flags = if continued { 0x01 } else { first_flags };
        let page_granule = if finishes { granule } else { u64::MAX };
        out.extend_from_slice(b"OggS");
        out.push(0); // version
        out.push(flags);
        out.extend_from_slice(&page_granule.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes()); // serial
        out.extend_from_slice(&seq.to_le_bytes());
        *seq = seq.wrapping_add(1);
        out.extend_from_slice(&0u32.to_le_bytes()); // CRC placeholder
        out.push(lacing.len() as u8);
        out.extend_from_slice(&lacing);
        out.extend_from_slice(chunk);
        let crc = ogg_crc(&out[page_start..]);
        out[page_start + 22..page_start + 26].copy_from_slice(&crc.to_le_bytes());
        off += chunk_len;
        if finishes {
            break;
        }
        continued = true;
    }
}
