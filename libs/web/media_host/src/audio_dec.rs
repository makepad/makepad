#![forbid(unsafe_code)]

//! Host audio packet decoders normalizing Opus, AAC, Vorbis, MP3, FLAC, and PCM
//! to canonical 48 kHz interleaved stereo `f32` for [`crate::audio_mixer::BrowserAudioMixer`].
//! Web Audio keeps the original PCM format until it resamples to the context rate.

use makepad_audio_decode::flac::{frame::decode_frame, metadata::{parse_metadata, StreamInfo}};
use crate::audio_mixer::MIXER_SAMPLE_RATE;
use makepad_audio_decode::mp3::{FrameHeader, Mp3Decoder};
use makepad_audio_decode::ogg::PacketReader;
use makepad_audio_decode::vorbis::VorbisDecoder;
use makepad_audio_decode::{decode_audio, ogg_codec, AudioFormat, OggCodec};
use makepad_opus::{Channels as OpusChannels, Decoder as OpusDecoder};
use makepad_video::{AudioStreamDecoder, CloseRequest};
use makepad_web_audio::{AacPacketDecoder, AudioError};
use makepad_web_types::media::{
    AudioCodecConfig, AudioCodecKind, EncodedAudioPacket, MediaDecodeError,
};
use std::collections::VecDeque;
use std::sync::OnceLock;

/// Maximum Opus packet duration per RFC 6716 is 120 ms = 5760 frames at 48 kHz.
const OPUS_MAX_PACKET_FRAMES: usize = 5760;

/// One `decodeAudioData` job's budget. Each stream has its own decoder on the decode worker.
pub struct WebAudioAacDecoder {
    max_samples: usize,
}

impl WebAudioAacDecoder {
    pub fn new(max_decoded_bytes: usize) -> Self {
        Self { max_samples: max_decoded_bytes / std::mem::size_of::<f32>() }
    }
}

impl AacPacketDecoder for WebAudioAacDecoder {
    fn decode_aac(
        &self,
        sample_rate: u32,
        channels: u8,
        config: &[u8],
        packets: &[&[u8]],
    ) -> Result<(u32, u8, Vec<f32>), AudioError> {
        if !AudioStreamDecoder::decodes_aac() {
            return Err(AudioError::Encoding("AAC decoder not available on this platform".into()));
        }
        let [first, second, ..] = *config else {
            return Err(AudioError::Encoding("truncated AAC AudioSpecificConfig".into()));
        };
        if sample_rate == 0 || !(1..=8).contains(&channels) {
            return Err(AudioError::Encoding("invalid AAC stream configuration".into()));
        }
        if packets.is_empty() || packets.iter().any(|packet| packet.len() < 3) {
            return Err(AudioError::Encoding("missing or truncated AAC access unit".into()));
        }

        // The channel configuration follows the frequency index and any explicit 24-bit rate.
        // ADTS passes configuration index 7 for eight channels.
        let frequency_index = ((first & 7) << 1) | (second >> 7);
        let flags = if frequency_index == 15 {
            *config.get(4).ok_or_else(|| AudioError::Encoding("truncated AAC sample rate".into()))?
        } else {
            second
        };
        let layout = (flags >> 3) & 15;
        let channels = if channels == 7 && layout == 7 && config.len() == 2 { 8 } else { channels };
        let general_audio = matches!(first >> 3, 1..=4);
        let frames: usize = if general_audio && flags & 4 != 0 { 960 } else { 1024 };
        let quota = || AudioError::QuotaExceeded("decoded AAC exceeds buffer quota".into());
        // Bound the declared PCM before queuing packets. A decoder may hold all output until EOS.
        let samples = packets.len().checked_mul(frames * usize::from(channels)).ok_or_else(quota)?;
        if general_audio && layout != 0 && samples > self.max_samples {
            return Err(quota());
        }

        let mut decoder = AudioStreamDecoder::new_aac(config, sample_rate, channels, CloseRequest::default())
            .map_err(|e| AudioError::Encoding(format!("AAC configuration: {e}")))?;
        let mut pcm = Vec::new();
        // Leave room for the converter's last empty read without doubling the entire allocation.
        pcm.try_reserve_exact(samples.min(self.max_samples) + 1024 * usize::from(channels))
            .map_err(|_| quota())?;
        for (index, packet) in packets.iter().enumerate() {
            let pts = index as u128 * frames as u128 * 10_000_000 / u128::from(sample_rate);
            let pts = i64::try_from(pts).map_err(|_| AudioError::Encoding("AAC timestamp overflow".into()))?;
            decoder.push_packet_into(packet, pts, &mut pcm)
                .map_err(|e| AudioError::Encoding(format!("AAC packet {index}: {e}")))?;
            if pcm.len() > self.max_samples {
                return Err(quota());
            }
        }
        decoder.flush_into(&mut pcm).map_err(|e| AudioError::Encoding(format!("AAC flush: {e}")))?;
        if pcm.len() > self.max_samples {
            return Err(quota());
        }
        // SBR and parametric stereo can change both the rate and the number of channels.
        let (rate, channels) = decoder.output_format()
            .ok_or_else(|| AudioError::Encoding("AAC decoder produced no audio".into()))?;
        if pcm.is_empty() || pcm.len() % usize::from(channels) != 0 {
            return Err(AudioError::Encoding("missing or incomplete AAC output frame".into()));
        }
        Ok((rate, channels, pcm))
    }
}

/// Unified host audio decoder owned by a media worker thread.
pub struct HostAudioDecoder {
    codec: Codec,
    resampler: StereoResampler,
    pre_skip_frames: u32,
    /// Encoder delay still to be dropped from the packets that follow.
    skip_frames: usize,
    /// The earliest packet time so far: only the start of a stream carries the encoder's delay.
    start_pts_ns: Option<i64>,
    /// No packet came since the decoder was opened, reset or flushed.
    idle: bool,
}

/// More than any AAC decoder keeps for its filterbank, spectral band replication included.
const AAC_DELAY_NS: i64 = 300_000_000;

/// A platform AAC push may yield no PCM, several earlier packets, or a partial
/// block. Date the samples by their output position in the contiguous segment.
struct AacPosition {
    origin_ns: i64,
    output_frames: u64,
    next_packet_ns: Option<i64>,
}

impl AacPosition {
    fn new(origin_ns: i64) -> Self {
        Self { origin_ns, output_frames: 0, next_packet_ns: None }
    }

    fn time_ns(&self) -> i64 {
        let offset = u128::from(self.output_frames) * 1_000_000_000 / u128::from(MIXER_SAMPLE_RATE);
        self.origin_ns.saturating_add(offset.min(i64::MAX as u128) as i64)
    }

    fn take(&mut self, packet: &EncodedAudioPacket, frames: usize) -> i64 {
        let start = self.time_ns();
        self.output_frames = self.output_frames.saturating_add(frames as u64);
        self.next_packet_ns = (packet.duration_ns > 0).then(|| packet.pts_ns.saturating_add(packet.duration_ns));
        start
    }

    /// Whether the packets so far are due more samples than a decoder's own delay explains.
    fn behind(&self) -> bool {
        self.next_packet_ns.is_some_and(|next| next.saturating_sub(self.time_ns()) > AAC_DELAY_NS)
    }

    fn discontinuity(&self, pts_ns: i64) -> bool {
        self.next_packet_ns.is_some_and(|next| next.abs_diff(pts_ns) > 1_000_000_000 / u64::from(MIXER_SAMPLE_RATE))
    }
}

#[test]
fn delayed_aac_batches_keep_the_first_unplayed_sample_time() {
    let origin = 2_500_000_000;
    let at = |frames: i64| origin + frames * 1_000_000_000 / 48_000;
    let mut position = AacPosition::new(origin);
    for (i, (frames, first)) in [(0, 0), (0, 0), (2048, 0), (408, 2048), (1390, 2456)].into_iter().enumerate() {
        let packet = EncodedAudioPacket {
            pts_ns: at(i as i64 * 1024), duration_ns: at(1024) - origin, discard_padding_ns: 0,
            config_gen: 1, bytes: Vec::new(),
        };
        assert!(!position.discontinuity(packet.pts_ns));
        assert_eq!(position.take(&packet, frames), at(first));
    }
    assert_eq!(position.time_ns(), at(3846), "start of the delayed tail");
    assert!(!position.behind(), "a packet or two late is a decoder's own delay");
    position.next_packet_ns = Some(at(3846) + AAC_DELAY_NS + 1);
    assert!(position.behind());
    position.next_packet_ns = Some(at(5120));
    assert!(position.discontinuity(at(8192)));
    assert!(position.discontinuity(origin));
}

enum Codec {
    Opus {
        decoder: OpusDecoder,
        gain_linear: f32,
        scratch: Vec<f32>,
    },
    Aac {
        decoder: AudioStreamDecoder,
        position: Option<AacPosition>,
        declared_rate: u32,
        declared_channels: u8,
        scratch: Vec<f32>,
        extra_data: Vec<u8>,
        close: CloseRequest,
        /// The platform decoder was ended and takes no more packets.
        ended: bool,
    },
    Vorbis(VorbisPacketAdapter),
    /// MP3, a frame a packet (MSE `audio/mpeg`) or one whole file.
    Mp3(Mp3PacketAdapter),
    /// MP4 FLAC: each packet is one frame of the stream `info` describes. Packets arrive from
    /// anywhere in it, so frame numbers are not checked against a running count.
    FlacFrames { info: StreamInfo, pcm: Vec<i64>, scratch: Vec<Vec<i64>> },
    /// Raw, frame-aligned WAVE data with the file's fmt chunk.
    Wave { header: Vec<u8> },
    Progressive {
        kind: AudioCodecKind,
        sample_rate: u32,
        channels: u8,
        pending_bytes: Vec<u8>,
        first_pts_ns: Option<i64>,
    },
}

impl Codec {
    fn open(config: &AudioCodecConfig, close: CloseRequest) -> Result<Self, MediaDecodeError> {
        match config.codec {
            AudioCodecKind::Opus => {
                if opus_stream_count(&config.extra_data) > 1 {
                    return Err(MediaDecodeError::UnsupportedCodec(format!("Opus with {} channels", config.channels)));
                }
                let gain_linear = if config.output_gain_q8 == 0 {
                    1.0
                } else {
                    10.0_f32.powf(f32::from(config.output_gain_q8) / (256.0 * 20.0))
                };
                Ok(Self::Opus {
                    decoder: OpusDecoder::new(OpusChannels::Stereo),
                    gain_linear,
                    scratch: vec![0.0; OPUS_MAX_PACKET_FRAMES * 2],
                })
            }
            AudioCodecKind::Aac => {
                let decoder = AudioStreamDecoder::new_aac(
                    &config.extra_data,
                    config.sample_rate.max(8_000),
                    config.channels.clamp(1, 8),
                    close.clone(),
                )
                .map_err(|e| MediaDecodeError::UnsupportedCodec(format!("AAC: {e}")))?;
                Ok(Self::Aac {
                    decoder,
                    position: None,
                    declared_rate: config.sample_rate.max(8_000),
                    declared_channels: config.channels.clamp(1, 8),
                    scratch: Vec::new(),
                    extra_data: config.extra_data.clone(),
                    close,
                    ended: false,
                })
            }
            AudioCodecKind::Vorbis if !config.extra_data.is_empty() => Ok(Self::Vorbis(VorbisPacketAdapter::new(&config.extra_data)?)),
            AudioCodecKind::Mp3 => Ok(Self::Mp3(Mp3PacketAdapter::default())),
            AudioCodecKind::Flac if !config.extra_data.is_empty() => {
                let info = parse_metadata(&config.extra_data, 8)
                    .map_err(|e| MediaDecodeError::UnsupportedCodec(format!("FLAC: {e:?}")))?.info;
                let (block, channels) = (usize::from(info.max_blocksize), usize::from(info.channels));
                Ok(Self::FlacFrames {
                    info,
                    pcm: Vec::with_capacity(block * channels),
                    scratch: (0..channels).map(|_| Vec::with_capacity(block)).collect(),
                })
            }
            AudioCodecKind::Pcm if !config.extra_data.is_empty() => {
                let mut header = b"RIFF\0\0\0\0WAVEfmt ".to_vec();
                header.extend_from_slice(&(config.extra_data.len() as u32).to_le_bytes());
                header.extend_from_slice(&config.extra_data);
                if header.len() % 2 != 0 { header.push(0); }
                header.extend_from_slice(b"data");
                Ok(Self::Wave { header })
            }
            // Without its setup headers the stream is a whole Ogg file.
            AudioCodecKind::Vorbis | AudioCodecKind::Flac | AudioCodecKind::Pcm => {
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

    fn reset(&mut self) {
        match self {
            Self::Opus { decoder, .. } => decoder.reset(),
            Self::Aac {
                decoder,
                position,
                declared_rate,
                declared_channels,
                scratch,
                extra_data,
                close,
                ended,
            } => {
                scratch.clear();
                *position = None;
                // The platform decoder takes no packets after end of stream,
                // so a seek starts a new one.
                if let Ok(fresh) = AudioStreamDecoder::new_aac(
                    extra_data,
                    *declared_rate,
                    *declared_channels,
                    close.clone(),
                ) {
                    *decoder = fresh;
                    *ended = false;
                }
            }
            Self::Vorbis(v) => v.reset(),
            Self::Mp3(mp3) => *mp3 = Mp3PacketAdapter::default(),
            Self::FlacFrames { .. } | Self::Wave { .. } => {}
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

    /// Appends the packet's PCM to `out` as 48 kHz stereo, by way of `resampler` unless the packet
    /// is a whole file.
    fn decode(
        &mut self,
        pkt: &EncodedAudioPacket,
        resampler: &mut StereoResampler,
        out: &mut Vec<f32>,
    ) -> Result<(), MediaDecodeError> {
        // A stream reopened after its end goes on in a new platform decoder.
        if matches!(self, Self::Aac { ended: true, .. }) {
            self.reset();
        }
        match self {
            Self::Opus { decoder, gain_linear, scratch } => {
                let frames = decoder
                    .decode(&pkt.bytes, scratch)
                    .map_err(|e| MediaDecodeError::DecodeFailed(format!("opus: {e:?}")))?;
                out.extend(scratch[..frames * 2].iter().map(|&s| s * *gain_linear));
            }
            Self::Aac {
                decoder,
                declared_rate,
                declared_channels,
                scratch,
                ..
            } => {
                scratch.clear();
                decoder
                    .push_packet_into(&pkt.bytes, pkt.pts_ns / 100, scratch)
                    .map_err(|e| MediaDecodeError::DecodeFailed(format!("aac: {e}")))?;
                let (rate, channels) = decoder
                    .output_format()
                    .unwrap_or((*declared_rate, *declared_channels));
                resampler.push(scratch, rate, u16::from(channels), ChannelOrder::Aac, out);
            }
            Self::Vorbis(adapter) => {
                adapter.decode_packet(&pkt.bytes, resampler, out)?;
            }
            Self::Mp3(mp3) => {
                mp3.decode_packet(pkt, resampler, out)?;
            }
            Self::FlacFrames { info, pcm, scratch } => {
                decode_frame(&pkt.bytes, info, pcm, scratch)
                    .map_err(|e| MediaDecodeError::DecodeFailed(format!("flac: {e:?}")))?;
                let scale = (1u64 << (info.bits_per_sample - 1)) as f32;
                let samples: Vec<f32> = pcm.iter().map(|&s| s as f32 / scale).collect();
                resampler.push(&samples, info.sample_rate, u16::from(info.channels), ChannelOrder::Wave, out);
            }
            Self::Wave { header } => {
                let start = header.len();
                header.extend_from_slice(&(pkt.bytes.len() as u32).to_le_bytes());
                header.extend_from_slice(&pkt.bytes);
                let len = (header.len() - 8) as u32;
                header[4..8].copy_from_slice(&len.to_le_bytes());
                let result = makepad_audio_decode::wav::decode_all(header);
                header.truncate(start);
                let decoded = result
                    .map_err(|e| MediaDecodeError::DecodeFailed(format!("WAVE: {e}")))?;
                resampler.push(&decoded.pcm_interleaved_f32, decoded.rate, decoded.channels, ChannelOrder::Wave, out);
            }
            Self::Progressive {
                kind,
                sample_rate,
                channels,
                pending_bytes,
                first_pts_ns,
            } => {
                if *kind == AudioCodecKind::Pcm {
                    // A whole WAV file names its own rate, channels and sample format.
                    if pkt.bytes.starts_with(b"RIFF") {
                        return decode_file(&pkt.bytes, AudioFormat::Wav, out);
                    }
                    // Interleaved little-endian 16-bit PCM.
                    let mut raw = Vec::with_capacity(pkt.bytes.len() / 2);
                    for pair in pkt.bytes.chunks_exact(2) {
                        let s = i16::from_le_bytes([pair[0], pair[1]]);
                        raw.push(f32::from(s) / 32768.0);
                    }
                    resampler.push(&raw, *sample_rate, u16::from(*channels), ChannelOrder::Wave, out);
                    return Ok(());
                }
                if first_pts_ns.is_none() {
                    *first_pts_ns = Some(pkt.pts_ns);
                }
                pending_bytes.extend_from_slice(&pkt.bytes);
            }
        }
        Ok(())
    }

    /// Appends what the decoder still holds at the end of the stream. The time is that of the first
    /// sample when it is not where the last packet ended.
    fn flush(&mut self, resampler: &mut StereoResampler, out: &mut Vec<f32>) -> Result<Option<i64>, MediaDecodeError> {
        match self {
            Self::Aac {
                decoder,
                declared_rate,
                declared_channels,
                scratch,
                ended,
                ..
            } => {
                scratch.clear();
                *ended = true;
                decoder
                    .flush_into(scratch)
                    .map_err(|e| MediaDecodeError::DecodeFailed(format!("aac flush: {e}")))?;
                if !scratch.is_empty() {
                    let (rate, channels) = decoder
                        .output_format()
                        .unwrap_or((*declared_rate, *declared_channels));
                    resampler.push(scratch, rate, u16::from(channels), ChannelOrder::Aac, out);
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
                let file = std::mem::take(pending_bytes);
                match kind {
                    AudioCodecKind::Vorbis if ogg_codec(&file) == Some(OggCodec::Opus) => decode_ogg_opus(&file, out)?,
                    AudioCodecKind::Vorbis => decode_file(&file, AudioFormat::OggVorbis, out)?,
                    _ => decode_file(&file, AudioFormat::Flac, out)?,
                }
                Ok(*first_pts_ns)
            }
            Self::Mp3(mp3) => {
                let Some((bytes, pts_ns)) = mp3.file.take() else { return Ok(None) };
                decode_file(&bytes, AudioFormat::Mp3, out)?;
                Ok(Some(pts_ns))
            }
            Self::Opus { .. } | Self::Vorbis(_) | Self::FlacFrames { .. } | Self::Wave { .. } => Ok(None),
        }
    }
}

impl HostAudioDecoder {
    pub fn open(config: &AudioCodecConfig, close: CloseRequest) -> Result<Self, MediaDecodeError> {
        Ok(Self {
            codec: Codec::open(config, close)?,
            resampler: StereoResampler::default(),
            pre_skip_frames: config.pre_skip_frames,
            skip_frames: 0,
            start_pts_ns: None,
            idle: true,
        })
    }

    /// Reset internal decoder state after a seek flush.
    pub fn reset(&mut self) {
        self.codec.reset();
        self.resampler = StereoResampler::default();
        self.idle = true;
    }

    /// Drain the preceding segment before admitting audio across a timestamp gap.
    pub(crate) fn discontinuity(&self, pts_ns: i64) -> bool {
        !self.idle && matches!(&self.codec, Codec::Aac { position: Some(position), .. } if position.discontinuity(pts_ns))
    }

    /// A platform decoder that works on its own threads has samples to come: ask with
    /// [`Self::collect`] before giving it more packets.
    pub(crate) fn behind(&self) -> bool {
        !self.idle && matches!(&self.codec, Codec::Aac { position: Some(position), .. } if position.behind())
    }

    /// Takes the samples that became ready since the last packet, and the time of the first.
    pub(crate) fn collect(&mut self, out: &mut Vec<f32>) -> Result<i64, MediaDecodeError> {
        // A push without bytes only collects.
        let nothing = EncodedAudioPacket { pts_ns: 0, duration_ns: 0, discard_padding_ns: 0, config_gen: 0, bytes: Vec::new() };
        out.clear();
        self.codec.decode(&nothing, &mut self.resampler, out)?;
        let Codec::Aac { position: Some(position), .. } = &mut self.codec else { return Ok(0) };
        let skip = self.skip_frames.min(out.len() / 2);
        self.skip_frames -= skip;
        out.drain(..skip * 2);
        position.output_frames = position.output_frames.saturating_add(skip as u64);
        let start_ns = position.time_ns();
        position.output_frames = position.output_frames.saturating_add((out.len() / 2) as u64);
        Ok(start_ns)
    }

    /// Decode one compressed packet into `out` as 48 kHz interleaved stereo, less the encoder delay
    /// at the start of the stream and the packet's own padding, and return the time of its first
    /// sample in nanoseconds.
    pub fn decode_packet(
        &mut self,
        pkt: &EncodedAudioPacket,
        out: &mut Vec<f32>,
    ) -> Result<i64, MediaDecodeError> {
        out.clear();
        if std::mem::take(&mut self.idle) {
            let at_start = self.start_pts_ns.is_none_or(|start| pkt.pts_ns <= start);
            if at_start { self.start_pts_ns = Some(pkt.pts_ns); }
            self.skip_frames = if at_start { self.pre_skip_frames as usize } else { 0 };
        }
        self.codec.decode(pkt, &mut self.resampler, out)?;
        let frames = out.len() / 2;
        let pts_ns = match &mut self.codec {
            Codec::Aac { position, .. } => position.get_or_insert_with(|| AacPosition::new(pkt.pts_ns)).take(pkt, frames),
            _ => pkt.pts_ns,
        };
        let skip = self.skip_frames.min(frames);
        self.skip_frames -= skip;
        // Positive padding is at the end of the packet, negative at its start.
        let padding = (u128::from(pkt.discard_padding_ns.unsigned_abs())
            * u128::from(MIXER_SAMPLE_RATE) / 1_000_000_000) as usize;
        let (lead, tail) = if pkt.discard_padding_ns < 0 { (padding, 0) } else { (0, padding) };
        let start = skip.saturating_add(lead).min(frames);
        let end = frames.saturating_sub(tail).max(start);
        out.truncate(end * 2);
        out.drain(..start * 2);
        Ok(pts_ns.saturating_add((start as u64 * 1_000_000_000 / u64::from(MIXER_SAMPLE_RATE)) as i64))
    }

    /// Flush any buffered samples at end-of-stream into `out`, returning optional start PTS.
    pub fn flush(&mut self, out: &mut Vec<f32>) -> Result<Option<i64>, MediaDecodeError> {
        out.clear();
        if std::mem::replace(&mut self.idle, true) { return Ok(None); }
        let start_pts_ns = self.codec.flush(&mut self.resampler, out)?;
        self.resampler.finish(out);
        if let Codec::Aac { position, .. } = &mut self.codec {
            if let Some(mut position) = position.take() {
                let skip = self.skip_frames.min(out.len() / 2);
                out.drain(..skip * 2);
                position.output_frames = position.output_frames.saturating_add(skip as u64);
                return Ok(Some(position.time_ns()));
            }
        }
        Ok(start_pts_ns)
    }
}

/// How many streams each Opus packet holds, from an `OpusHead` or the payload of a `dOps` box.
/// Surround Opus packs several, which the decoder cannot split.
fn opus_stream_count(header: &[u8]) -> u8 {
    let family = if header.starts_with(b"OpusHead") { 18 } else { 10 };
    match header.get(family..family + 2) {
        Some(&[1..=255, streams]) => streams,
        _ => 1,
    }
}

fn decode_file(bytes: &[u8], format: AudioFormat, out: &mut Vec<f32>) -> Result<(), MediaDecodeError> {
    let decoded = decode_audio(bytes, format)
        .map_err(|e| MediaDecodeError::DecodeFailed(format!("progressive audio: {e:?}")))?;
    let order = if format == AudioFormat::OggVorbis { ChannelOrder::Vorbis } else { ChannelOrder::Wave };
    let mut resampler = StereoResampler::default();
    resampler.push(&decoded.pcm_interleaved_f32, decoded.rate, decoded.channels, order, out);
    resampler.finish(out);
    Ok(())
}

/// Decodes a whole Ogg Opus file (RFC 7845), less the encoder delay its header tells and what lies
/// past the position of its last page.
fn decode_ogg_opus(bytes: &[u8], out: &mut Vec<f32>) -> Result<(), MediaDecodeError> {
    let failed = |e: &dyn std::fmt::Debug| MediaDecodeError::DecodeFailed(format!("Ogg Opus: {e:?}"));
    let mut packets = PacketReader::new(bytes);
    let head = match packets.next_packet().map_err(|e| failed(&e))? {
        Some(packet) if packet.data.len() >= 19 => packet.data.to_vec(),
        _ => return Err(failed(&"no header")),
    };
    // The second packet holds the tags.
    packets.next_packet().map_err(|e| failed(&e))?;
    let pre_skip = u16::from_le_bytes([head[10], head[11]]);
    let mut decoder = HostAudioDecoder::open(&AudioCodecConfig {
        codec: AudioCodecKind::Opus, sample_rate: MIXER_SAMPLE_RATE, channels: head[9], pre_skip_frames: u32::from(pre_skip),
        output_gain_q8: i16::from_le_bytes([head[16], head[17]]), extra_data: head,
    }, CloseRequest::default())?;
    let mut pcm = Vec::new();
    // The position of the first sample, which is not zero in a stream that was joined midway.
    let mut origin = None;
    while let Some(packet) = packets.next_packet().map_err(|e| failed(&e))? {
        let (granule, last) = (packet.granule, packet.end_of_stream);
        let packet = EncodedAudioPacket {
            pts_ns: 0, duration_ns: 0, discard_padding_ns: 0, config_gen: 0, bytes: packet.data.to_vec(),
        };
        decoder.decode_packet(&packet, &mut pcm)?;
        out.extend_from_slice(&pcm);
        let Some(granule) = granule else { continue };
        let decoded = (out.len() / 2 + usize::from(pre_skip) - decoder.skip_frames) as u64;
        let origin = *origin.get_or_insert(granule.saturating_sub(decoded));
        if last {
            out.truncate((granule - origin).saturating_sub(u64::from(pre_skip)) as usize * 2);
        }
    }
    Ok(())
}

/// Frames of history a Layer III frame may draw on: the bit reservoir reaches
/// 511 bytes back, several frames at low bit rates, and the filterbank one more.
const MP3_HISTORY_FRAMES: usize = 10;

/// Decodes MP3 frames as they arrive, each after the frames before it. A packet
/// that is not a single frame is a whole file, decoded at end of stream.
#[derive(Default)]
pub struct Mp3PacketAdapter {
    history: VecDeque<Vec<u8>>,
    file: Option<(Vec<u8>, i64)>,
}

impl Mp3PacketAdapter {
    fn decode_packet(&mut self, pkt: &EncodedAudioPacket, resampler: &mut StereoResampler, out: &mut Vec<f32>) -> Result<(), MediaDecodeError> {
        let single = pkt.bytes.get(..4)
            .and_then(|h| FrameHeader::parse(u32::from_be_bytes([h[0], h[1], h[2], h[3]])))
            .is_some_and(|h| h.frame_bytes == pkt.bytes.len());
        if !single {
            self.file.get_or_insert_with(|| (Vec::new(), pkt.pts_ns)).0.extend_from_slice(&pkt.bytes);
            return Ok(());
        }
        let mut stream = Vec::new();
        for frame in &self.history { stream.extend_from_slice(frame); }
        stream.extend_from_slice(&pkt.bytes);
        let failed = |e| MediaDecodeError::DecodeFailed(format!("mp3: {e:?}"));
        let mut decoder = Mp3Decoder::new(&stream).map_err(failed)?;
        // The timeline is the packets': nothing is trimmed here.
        decoder.set_gapless(false);
        let (mut rate, mut channels, mut last) = (0, 0, Vec::new());
        while let Some(frame) = decoder.next_frame().map_err(failed)? {
            (rate, channels) = (frame.rate, frame.channels);
            last.clear();
            last.extend_from_slice(frame.pcm);
        }
        resampler.push(&last, rate, channels, ChannelOrder::Wave, out);
        self.history.push_back(pkt.bytes.clone());
        if self.history.len() > MP3_HISTORY_FRAMES { self.history.pop_front(); }
        Ok(())
    }
}

/// The order a decoder gives the channels of a surround stream in. Mono and stereo are the same
/// in all of them.
#[derive(Clone, Copy)]
pub(crate) enum ChannelOrder {
    /// Front left, front right, centre, LFE, then the surrounds, as in WAV and FLAC.
    Wave,
    /// As [`Self::Wave`], but four channels are three in front and one behind.
    Aac,
    /// Front left, centre, front right, the surrounds, then LFE.
    Vorbis,
}

/// What one channel adds to the left and the right output.
type Gains = (f32, f32);

/// The gains that fold each channel into stereo, as Web Audio's `speakers` down-mix: centre and
/// surrounds 3 dB down, LFE left out. Channels beyond the table are left out too.
fn stereo_gains(order: ChannelOrder, channels: u16) -> &'static [Gains] {
    const G: f32 = std::f32::consts::FRAC_1_SQRT_2;
    const BOTH: Gains = (1.0, 1.0);
    const L: Gains = (1.0, 0.0);
    const R: Gains = (0.0, 1.0);
    const C: Gains = (G, G);
    const LFE: Gains = (0.0, 0.0);
    const SL: Gains = (G, 0.0);
    const SR: Gains = (0.0, G);
    const BACK: Gains = (0.5, 0.5);
    match (order, channels) {
        (_, 0 | 1) => &[BOTH],
        (_, 2) => &[L, R],
        (ChannelOrder::Vorbis, 3) => &[L, C, R],
        (ChannelOrder::Vorbis, 5) => &[L, C, R, SL, SR],
        (ChannelOrder::Vorbis, 6) => &[L, C, R, SL, SR, LFE],
        (ChannelOrder::Vorbis, 7) => &[L, C, R, SL, SR, BACK, LFE],
        (ChannelOrder::Vorbis, 8) => &[L, C, R, SL, SR, SL, SR, LFE],
        (ChannelOrder::Aac, 4) => &[L, R, C, BACK],
        (_, 3) => &[L, R, C],
        (_, 4) => &[L, R, SL, SR],
        (_, 5) => &[L, R, C, SL, SR],
        (_, 6) => &[L, R, C, LFE, SL, SR],
        (_, 7) => &[L, R, C, LFE, BACK, SL, SR],
        _ => &[L, R, C, LFE, SL, SR, SL, SR],
    }
}

/// Brings a stream's decoded packets to 48 kHz stereo as one signal: the last frame of a packet
/// waits for the first of the next, so nothing is lost or repeated where they meet.
#[derive(Default)]
pub(crate) struct StereoResampler {
    rate: u32,
    last: Option<(f32, f32)>,
    /// How far past `last` the next output frame is, in 1/48000 of a source frame.
    phase: u64,
}

impl StereoResampler {
    /// Appends the frames of interleaved `src` to `dst`, up to the last one.
    pub(crate) fn push(&mut self, src: &[f32], rate: u32, channels: u16, order: ChannelOrder, dst: &mut Vec<f32>) {
        const UNIT: u64 = MIXER_SAMPLE_RATE as u64;
        if rate == 0 || src.is_empty() { return; }
        if rate != self.rate {
            self.finish(dst);
            self.rate = rate;
        }
        let (step, width) = (u64::from(rate), usize::from(channels.max(1)));
        dst.reserve(((src.len() / width) as u64 * UNIT / step + 1) as usize * 2);
        let gains = stereo_gains(order, channels);
        for frame in src.chunks_exact(width) {
            let (l, r) = frame.iter().zip(gains).fold((0.0, 0.0), |(l, r), (&s, g)| (l + s * g.0, r + s * g.1));
            if step == UNIT {
                dst.extend([l, r]);
                continue;
            }
            if let Some((l0, r0)) = self.last {
                while self.phase < UNIT {
                    let t = self.phase as f32 / UNIT as f32;
                    dst.extend([l0 + (l - l0) * t, r0 + (r - r0) * t]);
                    self.phase += step;
                }
                self.phase -= UNIT;
            }
            self.last = Some((l, r));
        }
    }

    /// Appends the time of the last frame, which has none after it. The next push starts anew.
    pub(crate) fn finish(&mut self, dst: &mut Vec<f32>) {
        if let Some((l, r)) = self.last.take() {
            while self.phase < u64::from(MIXER_SAMPLE_RATE) {
                dst.extend([l, r]);
                self.phase += u64::from(self.rate);
            }
        }
        self.phase = 0;
    }
}

/// Normalize a whole clip of interleaved `f32` PCM from `(src_rate, src_channels)`, its channels in
/// WAV order, to 48 kHz interleaved stereo.
pub fn resample_to_48k_stereo(src: &[f32], src_rate: u32, src_channels: u16, dst: &mut Vec<f32>) {
    let mut resampler = StereoResampler::default();
    resampler.push(src, src_rate, src_channels, ChannelOrder::Wave, dst);
    resampler.finish(dst);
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
    fn decode_packet(&mut self, packet: &[u8], resampler: &mut StereoResampler, out: &mut Vec<f32>) -> Result<(), MediaDecodeError> {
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
        resampler.push(&raw, self.sample_rate, u16::from(self.channels), ChannelOrder::Vorbis, out);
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
pub(crate) fn append_ogg_packet(out: &mut Vec<u8>, packet: &[u8], first_flags: u8, granule: u64, seq: &mut u32) {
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
