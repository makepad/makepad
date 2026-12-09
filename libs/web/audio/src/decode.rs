//! Pure-Rust `decodeAudioData` pipeline supporting WAV, FLAC, Ogg Vorbis, Ogg Opus,
//! WebM (Opus/Vorbis), MP4/M4A/fMP4 (Opus, PCM, injectable AAC), MP3, and raw ADTS AAC,
//! with quota enforcement and windowed-sinc resampling to the context sample rate.

use crate::buffer::{sanitize_sample, AudioBufferData};
use crate::{AudioError, MAX_CHANNELS, MAX_SAMPLE_RATE, MIN_SAMPLE_RATE};
use makepad_audio_decode::{self as adec, AudioFormat, Limits as DecodeLimits, OggCodec};
use makepad_mp4_index::{
    self as mp4, MseMp4Parser, MseParseEvent, MseTrackCodec, PcmFormat,
};
use makepad_opus::{Channels as OpusChannels, Decoder as OpusDecoder, RATE as OPUS_RATE};
use makepad_webm_demux::{WebmCodec, WebmEvent, WebmStreamParser};
use std::f64::consts::PI;

/// Injectable platform/codec AAC packet decoder (implemented by `makepad-web-media-host`
/// on desktop; returns `None` / `Encoding` on platforms without AAC).
pub trait AacPacketDecoder: Send + Sync {
    fn decode_aac(
        &self,
        sample_rate: u32,
        channels: u8,
        audio_specific_config: &[u8],
        packets: &[&[u8]],
    ) -> Result<(u32, u8, Vec<f32>), AudioError>;
}

struct RawPcm {
    sample_rate: u32,
    channels: usize,
    interleaved: Vec<f32>,
}

/// Decode an encoded audio file/buffer and resample it to `target_sample_rate`, enforcing
/// `max_decoded_bytes` both before and after resampling.
///
/// W3C `decodeAudioData` rejects with `EncodingError` for data it cannot turn into an
/// `AudioBuffer`, so a result over the size limit or over `AudioBuffer.length` (an
/// `unsigned long`) is an `EncodingError` too.
pub fn decode_audio_data(
    bytes: &[u8],
    target_sample_rate: f32,
    max_decoded_bytes: usize,
    aac_decoder: Option<&dyn AacPacketDecoder>,
) -> Result<AudioBufferData, AudioError> {
    decode_to_buffer(bytes, target_sample_rate, max_decoded_bytes, aac_decoder).map_err(|e| match e {
        AudioError::QuotaExceeded(m) => AudioError::Encoding(m),
        e => e,
    })
}

fn decode_to_buffer(
    bytes: &[u8],
    target_sample_rate: f32,
    max_decoded_bytes: usize,
    aac_decoder: Option<&dyn AacPacketDecoder>,
) -> Result<AudioBufferData, AudioError> {
    if !target_sample_rate.is_finite()
        || !(MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&target_sample_rate)
    {
        return Err(AudioError::NotSupported(format!(
            "invalid target sampleRate {target_sample_rate}"
        )));
    }
    if bytes.is_empty() {
        return Err(AudioError::Encoding("empty audio buffer".into()));
    }

    let max_samples_total = max_decoded_bytes / std::mem::size_of::<f32>();
    if max_samples_total == 0 {
        return Err(AudioError::QuotaExceeded(
            "decoded audio buffer quota is 0 bytes".into(),
        ));
    }

    let raw = sniff_and_decode(bytes, max_decoded_bytes, aac_decoder)?;
    if raw.channels == 0 || raw.channels > MAX_CHANNELS || raw.sample_rate == 0 {
        return Err(AudioError::Encoding("invalid decoded stream parameters".into()));
    }
    let src_frames = raw.interleaved.len() / raw.channels;
    if src_frames == 0 {
        return Err(AudioError::Encoding("decoded audio contains 0 frames".into()));
    }

    let src_bytes = src_frames
        .checked_mul(raw.channels)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| AudioError::QuotaExceeded("decoded audio size overflow".into()))?;
    if src_bytes > max_decoded_bytes {
        return Err(AudioError::QuotaExceeded(format!(
            "decoded audio ({src_bytes} bytes) exceeds quota ({max_decoded_bytes} bytes)"
        )));
    }

    // Deinterleave to planar channels.
    let mut planar = vec![vec![0.0f32; src_frames]; raw.channels];
    for i in 0..src_frames {
        let base = i * raw.channels;
        for (c, ch_buf) in planar.iter_mut().enumerate() {
            ch_buf[i] = sanitize_sample(raw.interleaved[base + c]);
        }
    }

    // Resample to target_sample_rate per W3C §1.1.2.
    let final_channels = if ((raw.sample_rate as f32) - target_sample_rate).abs() <= 0.5 {
        planar
    } else {
        let dst_frames = ((src_frames as f64) * (target_sample_rate as f64)
            / (raw.sample_rate as f64))
            .round()
            .max(1.0) as usize;
        if dst_frames > u32::MAX as usize {
            return Err(AudioError::Encoding(format!(
                "resampled length {dst_frames} exceeds AudioBuffer.length"
            )));
        }
        let dst_bytes = dst_frames
            .checked_mul(raw.channels)
            .and_then(|n| n.checked_mul(4))
            .ok_or_else(|| AudioError::QuotaExceeded("resampled buffer size overflow".into()))?;
        if dst_bytes > max_decoded_bytes {
            return Err(AudioError::QuotaExceeded(format!(
                "resampled audio ({dst_bytes} bytes) exceeds quota ({max_decoded_bytes} bytes)"
            )));
        }
        planar
            .iter()
            .map(|ch| resample_windowed_sinc(ch, raw.sample_rate as f64, target_sample_rate as f64, dst_frames))
            .collect()
    };

    AudioBufferData::from_planar(target_sample_rate, final_channels)
}

fn sniff_and_decode(
    bytes: &[u8],
    max_decoded_bytes: usize,
    aac_decoder: Option<&dyn AacPacketDecoder>,
) -> Result<RawPcm, AudioError> {
    let max_frames = (max_decoded_bytes / 4).max(1);
    let dec_limits = DecodeLimits {
        max_frames,
        max_channels: MAX_CHANNELS,
    };

    // 1. WAV (RIFF....WAVE)
    if adec::wav::looks_like_wav(bytes) {
        return decode_via_adec(bytes, AudioFormat::Wav, dec_limits);
    }

    // 2. FLAC (fLaC or ID3v2 + fLaC)
    if adec::flac::looks_like_flac(bytes) {
        return decode_via_adec(bytes, AudioFormat::Flac, dec_limits);
    }

    // 3. Ogg (Vorbis or Opus)
    if bytes.len() >= 4 && &bytes[0..4] == b"OggS" {
        return match adec::ogg_codec(bytes) {
            Some(OggCodec::Vorbis) => decode_via_adec(bytes, AudioFormat::OggVorbis, dec_limits),
            Some(OggCodec::Opus) => decode_ogg_opus(bytes, max_decoded_bytes),
            _ => Err(AudioError::Encoding("unsupported Ogg codec".into())),
        };
    }

    // 4. WebM / Matroska (EBML magic 1A 45 DF A3)
    if bytes.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        return decode_webm(bytes, max_decoded_bytes, dec_limits);
    }

    // 5. MP4 / M4A / fMP4 (`ftyp` at offset 4)
    if bytes.len() >= 8 && &bytes[4..8] == b"ftyp" {
        return decode_mp4(bytes, max_decoded_bytes, aac_decoder);
    }

    // 6. Raw ADTS AAC (check before loose MP3 frame sync since both start with 0xFF 0xFx,
    //    ADTS has layer bits == 00 while MP3 Layer III has layer bits == 01)
    if looks_like_adts_aac(bytes) {
        return decode_adts_aac(bytes, aac_decoder);
    }

    // 7. MP3 (ID3v2 or MPEG Layer III frame sync)
    if adec::mp3::looks_like_mp3(bytes) {
        return decode_via_adec(bytes, AudioFormat::Mp3, dec_limits);
    }

    Err(AudioError::Encoding("unrecognized or unsupported audio format".into()))
}

fn decode_via_adec(
    bytes: &[u8],
    format: AudioFormat,
    limits: DecodeLimits,
) -> Result<RawPcm, AudioError> {
    let decoded = adec::decode_audio_limited(bytes, format, limits).map_err(|e| match e {
        adec::AudioError::TooLarge(m) => AudioError::QuotaExceeded(format!("audio decode limit: {m}")),
        other => AudioError::Encoding(format!("{other:?}")),
    })?;
    Ok(RawPcm {
        sample_rate: decoded.rate,
        channels: decoded.channels as usize,
        interleaved: decoded.pcm_interleaved_f32,
    })
}

/// Parse RFC 7845 `OpusHead`: `(channels, pre_skip, output_gain_linear)`.
fn parse_opus_head(pkt: &[u8]) -> Result<(usize, usize, f32), AudioError> {
    if pkt.len() < 19 || &pkt[0..8] != b"OpusHead" {
        return Err(AudioError::Encoding("invalid OpusHead header".into()));
    }
    let version = pkt[8];
    if version > 15 {
        return Err(AudioError::Encoding("unsupported OpusHead version".into()));
    }
    let ch = pkt[9] as usize;
    if ch == 0 || ch > 2 {
        return Err(AudioError::Encoding(format!(
            "unsupported Opus channel count {ch} (only mono/stereo supported)"
        )));
    }
    let pre_skip = u16::from_le_bytes([pkt[10], pkt[11]]) as usize;
    let gain_q8 = i16::from_le_bytes([pkt[16], pkt[17]]);
    let gain = if gain_q8 == 0 {
        1.0
    } else {
        10.0f64.powf(gain_q8 as f64 / (20.0 * 256.0)) as f32
    };
    Ok((ch, pre_skip, gain))
}

fn decode_ogg_opus(bytes: &[u8], max_decoded_bytes: usize) -> Result<RawPcm, AudioError> {
    let mut reader = adec::ogg::PacketReader::new(bytes);
    let head_pkt = reader
        .next_packet()
        .map_err(|e| AudioError::Encoding(format!("Ogg read error: {e:?}")))?
        .ok_or_else(|| AudioError::Encoding("missing OpusHead packet".into()))?;
    let (ch, pre_skip, gain) = parse_opus_head(head_pkt.data)?;

    // Second packet must be OpusTags.
    let tags_pkt = reader
        .next_packet()
        .map_err(|e| AudioError::Encoding(format!("Ogg read error: {e:?}")))?
        .ok_or_else(|| AudioError::Encoding("missing OpusTags packet".into()))?;
    if tags_pkt.data.len() < 8 || &tags_pkt.data[0..8] != b"OpusTags" {
        return Err(AudioError::Encoding("expected OpusTags packet".into()));
    }

    let opus_ch = if ch == 1 {
        OpusChannels::Mono
    } else {
        OpusChannels::Stereo
    };
    let mut dec = OpusDecoder::new(opus_ch);
    let mut pkt_pcm = vec![0.0f32; 5760 * ch];
    let mut all_pcm: Vec<f32> = Vec::new();
    let max_samples = max_decoded_bytes / 4;
    let mut final_granule: Option<u64> = None;

    while let Some(pkt) = reader
        .next_packet()
        .map_err(|e| AudioError::Encoding(format!("Ogg packet error: {e:?}")))?
    {
        if pkt.data.is_empty() {
            continue;
        }
        let frames = dec
            .decode(pkt.data, &mut pkt_pcm)
            .map_err(|e| AudioError::Encoding(format!("Opus decode error: {e:?}")))?;
        let n_samp = frames * ch;
        if all_pcm.len() + n_samp > max_samples.saturating_add(pre_skip * ch) {
            return Err(AudioError::QuotaExceeded(
                "decoded Ogg Opus exceeds buffer quota".into(),
            ));
        }
        if (gain - 1.0).abs() > 1e-6 {
            for s in &mut pkt_pcm[..n_samp] {
                *s *= gain;
            }
        }
        all_pcm.extend_from_slice(&pkt_pcm[..n_samp]);
        if pkt.end_of_stream {
            final_granule = pkt.granule;
            break;
        }
        if let Some(g) = pkt.granule {
            final_granule = Some(g);
        }
    }

    let total_decoded_frames = all_pcm.len() / ch;
    let trim_front = pre_skip.min(total_decoded_frames);
    let mut end_frame = total_decoded_frames;
    if let Some(granule) = final_granule {
        if (granule as usize) < end_frame {
            end_frame = (granule as usize).max(trim_front);
        }
    }
    let trimmed = all_pcm[trim_front * ch..end_frame * ch].to_vec();
    Ok(RawPcm {
        sample_rate: OPUS_RATE,
        channels: ch,
        interleaved: trimmed,
    })
}

fn decode_webm(
    bytes: &[u8],
    max_decoded_bytes: usize,
    dec_limits: DecodeLimits,
) -> Result<RawPcm, AudioError> {
    let mut parser = WebmStreamParser::new();
    let events = parser
        .push(bytes)
        .map_err(|e| AudioError::Encoding(format!("WebM demux error: {e}")))?;

    let mut audio_track = None;
    let mut packets = Vec::new();
    for ev in events {
        match ev {
            WebmEvent::InitSegment(init) => {
                if audio_track.is_none() {
                    audio_track = init.tracks.into_iter().find(|t| t.track_type == 2);
                }
            }
            WebmEvent::Packet(pkt) => packets.push(pkt),
        }
    }

    let track = audio_track.ok_or_else(|| AudioError::Encoding("WebM has no audio track".into()))?;
    let track_no = track.track_number;
    let track_pkts: Vec<_> = packets
        .into_iter()
        .filter(|p| p.track_number == track_no)
        .collect();

    match track.codec {
        WebmCodec::Opus => {
            let (ch, pre_skip, gain) = if track.codec_private.len() >= 19 {
                parse_opus_head(&track.codec_private)?
            } else {
                let ch = (track.channels as usize).clamp(1, 2);
                let skip = ((track.codec_delay_ns as u128 * OPUS_RATE as u128) / 1_000_000_000) as usize;
                (ch, skip, 1.0)
            };
            let opus_ch = if ch == 1 {
                OpusChannels::Mono
            } else {
                OpusChannels::Stereo
            };
            let mut dec = OpusDecoder::new(opus_ch);
            let mut pkt_pcm = vec![0.0f32; 5760 * ch];
            let mut all_pcm: Vec<f32> = Vec::new();
            let max_samples = max_decoded_bytes / 4;

            for pkt in &track_pkts {
                if pkt.bytes.is_empty() {
                    continue;
                }
                let frames = dec
                    .decode(&pkt.bytes, &mut pkt_pcm)
                    .map_err(|e| AudioError::Encoding(format!("WebM Opus decode error: {e:?}")))?;
                let discard_frames = if pkt.discard_padding_ns > 0 {
                    ((pkt.discard_padding_ns as u128 * OPUS_RATE as u128) / 1_000_000_000) as usize
                } else {
                    0
                };
                let keep_frames = frames.saturating_sub(discard_frames);
                let n_samp = keep_frames * ch;
                if all_pcm.len() + n_samp > max_samples.saturating_add(pre_skip * ch) {
                    return Err(AudioError::QuotaExceeded(
                        "decoded WebM Opus exceeds buffer quota".into(),
                    ));
                }
                if (gain - 1.0).abs() > 1e-6 {
                    for s in &mut pkt_pcm[..n_samp] {
                        *s *= gain;
                    }
                }
                all_pcm.extend_from_slice(&pkt_pcm[..n_samp]);
            }

            let total_frames = all_pcm.len() / ch;
            let trim = pre_skip.min(total_frames);
            Ok(RawPcm {
                sample_rate: OPUS_RATE,
                channels: ch,
                interleaved: all_pcm[trim * ch..].to_vec(),
            })
        }
        WebmCodec::Vorbis => {
            // Unpack Xiph-laced 3 Vorbis headers from CodecPrivate, wrap into synthetic Ogg stream.
            let headers = unpack_xiph_vorbis_headers(&track.codec_private)?;
            let mut ogg_bytes = Vec::new();
            let mut seq = 0u32;
            write_ogg_page(&mut ogg_bytes, 0x02, 0, 1, seq, &[headers[0]]);
            seq += 1;
            write_ogg_page(&mut ogg_bytes, 0x00, 0, 1, seq, &[headers[1], headers[2]]);
            seq += 1;
            for (idx, pkt) in track_pkts.iter().enumerate() {
                let flags = if idx + 1 == track_pkts.len() { 0x04 } else { 0x00 };
                let granule = u64::MAX; // unknown per-page granule; decoder uses all blocks
                write_ogg_page(&mut ogg_bytes, flags, granule, 1, seq, &[&pkt.bytes]);
                seq += 1;
            }
            decode_via_adec(&ogg_bytes, AudioFormat::OggVorbis, dec_limits)
        }
        _ => Err(AudioError::Encoding(format!(
            "unsupported WebM audio codec: {}",
            track.codec_id
        ))),
    }
}

fn unpack_xiph_vorbis_headers(private: &[u8]) -> Result<[&[u8]; 3], AudioError> {
    if private.len() < 4 || private[0] != 2 {
        return Err(AudioError::Encoding("invalid Matroska Vorbis CodecPrivate".into()));
    }
    let mut pos = 1usize;
    let mut lens = [0usize; 2];
    for len_slot in &mut lens {
        let mut acc = 0usize;
        loop {
            let &b = private
                .get(pos)
                .ok_or_else(|| AudioError::Encoding("truncated Vorbis Xiph header".into()))?;
            pos += 1;
            acc = acc.saturating_add(b as usize);
            if b < 255 {
                break;
            }
        }
        *len_slot = acc;
    }
    let h0_end = pos
        .checked_add(lens[0])
        .ok_or_else(|| AudioError::Encoding("Vorbis header overflow".into()))?;
    let h1_end = h0_end
        .checked_add(lens[1])
        .ok_or_else(|| AudioError::Encoding("Vorbis header overflow".into()))?;
    if h1_end >= private.len() {
        return Err(AudioError::Encoding("truncated Vorbis headers".into()));
    }
    Ok([&private[pos..h0_end], &private[h0_end..h1_end], &private[h1_end..]])
}

fn decode_mp4(
    bytes: &[u8],
    max_decoded_bytes: usize,
    aac_decoder: Option<&dyn AacPacketDecoder>,
) -> Result<RawPcm, AudioError> {
    // Try unfragmented MP4 first via `locate_moov` + `tracks()`.
    if let Ok(moov_hdr) = mp4::locate_moov(bytes.len() as u64, &mut |off, len| {
        let start = (off as usize).min(bytes.len());
        let end = start.saturating_add(len).min(bytes.len());
        Ok(bytes[start..end].to_vec())
    }) {
        let moov_start = (moov_hdr.offset + moov_hdr.header_len) as usize;
        let moov_end = moov_hdr
            .size
            .map(|s| (moov_hdr.offset + s) as usize)
            .unwrap_or(bytes.len())
            .min(bytes.len());
        if moov_start < moov_end {
            let moov_payload = &bytes[moov_start..moov_end];
            match mp4::aac_track(moov_payload) {
                Ok(Some(aac)) => {
                    let mut pkts = Vec::with_capacity(aac.samples.len());
                    for s in &aac.samples {
                        let start = s.offset as usize;
                        let end = start.saturating_add(s.size as usize);
                        if end <= bytes.len() {
                            pkts.push(&bytes[start..end]);
                        }
                    }
                    return invoke_aac(aac.sample_rate, aac.channels, &aac.config, &pkts, aac_decoder);
                }
                Err(mp4::Mp4Error::Fragmented) => {
                    return decode_fmp4(bytes, max_decoded_bytes, aac_decoder);
                }
                _ => {}
            }
        }
    }

    // Fallback to streaming fMP4 (`MseMp4Parser`) for fragmented MP4 / Opus / PCM in MP4.
    decode_fmp4(bytes, max_decoded_bytes, aac_decoder)
}

fn decode_fmp4(
    bytes: &[u8],
    max_decoded_bytes: usize,
    aac_decoder: Option<&dyn AacPacketDecoder>,
) -> Result<RawPcm, AudioError> {
    let mut parser = MseMp4Parser::new();
    let events = parser
        .push(bytes)
        .map_err(|e| AudioError::Encoding(format!("MP4 demux error: {e}")))?;

    let mut audio_track = None;
    let mut samples = Vec::new();
    for ev in events {
        match ev {
            MseParseEvent::InitSegment(init) => {
                if audio_track.is_none() {
                    audio_track = init.tracks.into_iter().find(|t| t.codec.is_audio());
                }
            }
            MseParseEvent::Samples(s) => samples.extend(s),
            MseParseEvent::Sidx { .. } => {}
        }
    }
    let track = audio_track.ok_or_else(|| AudioError::Encoding("MP4 has no supported audio track".into()))?;
    let tid = track.id;
    let pkts: Vec<&[u8]> = samples
        .iter()
        .filter(|s| s.track_id == tid)
        .map(|s| s.bytes.as_slice())
        .collect();

    match track.codec {
        MseTrackCodec::Opus(opus) => {
            let ch = (opus.channels as usize).clamp(1, 2);
            let opus_ch = if ch == 1 {
                OpusChannels::Mono
            } else {
                OpusChannels::Stereo
            };
            let mut dec = OpusDecoder::new(opus_ch);
            let mut pkt_pcm = vec![0.0f32; 5760 * ch];
            let mut all_pcm = Vec::new();
            let pre_skip = opus.pre_skip as usize;
            let max_samples = max_decoded_bytes / 4;
            for p in pkts {
                if p.is_empty() {
                    continue;
                }
                let frames = dec
                    .decode(p, &mut pkt_pcm)
                    .map_err(|e| AudioError::Encoding(format!("MP4 Opus decode error: {e:?}")))?;
                let n_samp = frames * ch;
                if all_pcm.len() + n_samp > max_samples.saturating_add(pre_skip * ch) {
                    return Err(AudioError::QuotaExceeded(
                        "decoded MP4 Opus exceeds buffer quota".into(),
                    ));
                }
                all_pcm.extend_from_slice(&pkt_pcm[..n_samp]);
            }
            let total_frames = all_pcm.len() / ch;
            let trim = pre_skip.min(total_frames);
            Ok(RawPcm {
                sample_rate: OPUS_RATE,
                channels: ch,
                interleaved: all_pcm[trim * ch..].to_vec(),
            })
        }
        MseTrackCodec::Aac(aac) => {
            invoke_aac(aac.sample_rate, aac.channels, &aac.config, &pkts, aac_decoder)
        }
        MseTrackCodec::Pcm(fmt) => decode_mp4_pcm(fmt, &pkts, max_decoded_bytes),
        _ => Err(AudioError::Encoding("unsupported MP4 audio track".into())),
    }
}

fn decode_mp4_pcm(
    fmt: PcmFormat,
    pkts: &[&[u8]],
    max_decoded_bytes: usize,
) -> Result<RawPcm, AudioError> {
    let ch = fmt.channels as usize;
    let bps = (fmt.bits / 8) as usize;
    if ch == 0 || !matches!(bps, 2 | 3 | 4) {
        return Err(AudioError::Encoding("unsupported MP4 PCM bit depth".into()));
    }
    let max_samples = max_decoded_bytes / 4;
    let mut out = Vec::new();
    for p in pkts {
        for chunk in p.chunks_exact(bps) {
            if out.len() >= max_samples {
                return Err(AudioError::QuotaExceeded("MP4 PCM exceeds quota".into()));
            }
            let sample = match bps {
                2 => {
                    let v = if fmt.little_endian {
                        i16::from_le_bytes([chunk[0], chunk[1]])
                    } else {
                        i16::from_be_bytes([chunk[0], chunk[1]])
                    };
                    v as f32 / 32768.0
                }
                3 => {
                    let raw = if fmt.little_endian {
                        ((chunk[2] as i8 as i32) << 16)
                            | ((chunk[1] as i32) << 8)
                            | (chunk[0] as i32)
                    } else {
                        ((chunk[0] as i8 as i32) << 16)
                            | ((chunk[1] as i32) << 8)
                            | (chunk[2] as i32)
                    };
                    raw as f32 / 8_388_608.0
                }
                _ => {
                    let v = if fmt.little_endian {
                        i32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]])
                    } else {
                        i32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]])
                    };
                    (v as f64 / 2_147_483_648.0) as f32
                }
            };
            out.push(sample);
        }
    }
    Ok(RawPcm {
        sample_rate: fmt.rate,
        channels: ch,
        interleaved: out,
    })
}

fn looks_like_adts_aac(bytes: &[u8]) -> bool {
    if bytes.len() < 7 {
        return false;
    }
    if bytes[0] != 0xFF || (bytes[1] & 0xF6) != 0xF0 {
        return false;
    }
    let frame_len = (((bytes[3] & 0x03) as usize) << 11)
        | ((bytes[4] as usize) << 3)
        | ((bytes[5] as usize) >> 5);
    let sr_idx = (bytes[2] >> 2) & 0x0F;
    frame_len >= 7 && frame_len <= bytes.len() && sr_idx < 13
}

fn decode_adts_aac(
    bytes: &[u8],
    aac_decoder: Option<&dyn AacPacketDecoder>,
) -> Result<RawPcm, AudioError> {
    const ADTS_RATES: [u32; 13] = [
        96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
    ];
    let profile = (bytes[2] >> 6) + 1;
    let sr_idx = (bytes[2] >> 2) & 0x0F;
    let ch_cfg = ((bytes[2] & 1) << 2) | (bytes[3] >> 6);
    let sr = *ADTS_RATES
        .get(sr_idx as usize)
        .ok_or_else(|| AudioError::Encoding("invalid ADTS sample rate index".into()))?;
    let asc = [
        (profile << 3) | (sr_idx >> 1),
        ((sr_idx & 1) << 7) | (ch_cfg << 3),
    ];

    let mut pos = 0usize;
    let mut pkts = Vec::new();
    while pos + 7 <= bytes.len() {
        if bytes[pos] != 0xFF || (bytes[pos + 1] & 0xF6) != 0xF0 {
            break;
        }
        let hdr_len = if (bytes[pos + 1] & 1) == 0 { 9 } else { 7 };
        let frame_len = (((bytes[pos + 3] & 0x03) as usize) << 11)
            | ((bytes[pos + 4] as usize) << 3)
            | ((bytes[pos + 5] as usize) >> 5);
        if frame_len <= hdr_len || pos + frame_len > bytes.len() {
            break;
        }
        pkts.push(&bytes[pos + hdr_len..pos + frame_len]);
        pos += frame_len;
    }
    if pkts.is_empty() {
        return Err(AudioError::Encoding("no valid ADTS frames found".into()));
    }
    invoke_aac(sr, ch_cfg.max(1), &asc, &pkts, aac_decoder)
}

fn invoke_aac(
    sample_rate: u32,
    channels: u8,
    asc: &[u8],
    packets: &[&[u8]],
    aac_decoder: Option<&dyn AacPacketDecoder>,
) -> Result<RawPcm, AudioError> {
    let dec = aac_decoder.ok_or_else(|| {
        AudioError::Encoding("AAC decoder not available on this platform".into())
    })?;
    let (sr, ch, pcm) = dec.decode_aac(sample_rate, channels, asc, packets)?;
    Ok(RawPcm {
        sample_rate: sr,
        channels: ch as usize,
        interleaved: pcm,
    })
}

/// Write one CRC-32-valid Ogg page containing `packets` (used to wrap WebM Vorbis packets).
pub(crate) fn write_ogg_page(
    out: &mut Vec<u8>,
    flags: u8,
    granule: u64,
    serial: u32,
    sequence: u32,
    packets: &[&[u8]],
) {
    let mut lacing = Vec::new();
    for pkt in packets {
        let mut rem = pkt.len();
        while rem >= 255 {
            lacing.push(255u8);
            rem -= 255;
        }
        lacing.push(rem as u8);
    }
    let page_start = out.len();
    out.extend_from_slice(b"OggS");
    out.push(0); // version
    out.push(flags);
    out.extend_from_slice(&granule.to_le_bytes());
    out.extend_from_slice(&serial.to_le_bytes());
    out.extend_from_slice(&sequence.to_le_bytes());
    let crc_pos = out.len();
    out.extend_from_slice(&[0, 0, 0, 0]);
    out.push(lacing.len() as u8);
    out.extend_from_slice(&lacing);
    for pkt in packets {
        out.extend_from_slice(pkt);
    }
    let crc = ogg_crc32(&out[page_start..]);
    out[crc_pos..crc_pos + 4].copy_from_slice(&crc.to_le_bytes());
}

fn ogg_crc32(data: &[u8]) -> u32 {
    let mut crc = 0u32;
    for &b in data {
        crc ^= (b as u32) << 24;
        for _ in 0..8 {
            crc = if crc & 0x8000_0000 != 0 {
                (crc << 1) ^ 0x04c1_1db7
            } else {
                crc << 1
            };
        }
    }
    crc
}

/// Anti-aliased Blackman-windowed sinc resampler (16-tap kernel) for arbitrary rate ratios.
fn resample_windowed_sinc(src: &[f32], src_sr: f64, dst_sr: f64, dst_len: usize) -> Vec<f32> {
    const RADIUS: isize = 8;
    let src_len = src.len();
    let mut out = vec![0.0f32; dst_len];
    if src_len == 0 || dst_len == 0 {
        return out;
    }
    let ratio = src_sr / dst_sr;
    // Scale sinc cutoff when downsampling to suppress aliasing above dst Nyquist.
    let cutoff = (dst_sr / src_sr).min(1.0);
    let r_f = RADIUS as f64;

    for (i, dst_slot) in out.iter_mut().enumerate() {
        let center = (i as f64) * ratio;
        let c_floor = center.floor() as isize;
        let mut sum = 0.0f64;
        let mut w_sum = 0.0f64;
        for k in (c_floor - RADIUS + 1)..=(c_floor + RADIUS) {
            if k < 0 || (k as usize) >= src_len {
                continue;
            }
            let x = center - (k as f64);
            if x.abs() >= r_f {
                continue;
            }
            let sx = x * cutoff;
            let sinc = if sx.abs() < 1e-12 {
                1.0
            } else {
                (PI * sx).sin() / (PI * sx)
            };
            // Symmetric Blackman window over [-RADIUS, +RADIUS].
            let u = (x + r_f) / (2.0 * r_f);
            let win = 0.42 - 0.5 * (2.0 * PI * u).cos() + 0.08 * (4.0 * PI * u).cos();
            let w = sinc * win * cutoff;
            sum += (src[k as usize] as f64) * w;
            w_sum += w;
        }
        *dst_slot = if w_sum.abs() > 1e-12 {
            sanitize_sample((sum / w_sum) as f32)
        } else {
            0.0
        };
    }
    out
}
