use crate::{
    flac::FlacDecoder, mp3::Mp3Decoder, ogg, sniff, vorbis::VorbisDecoder, wav,
    AudioError, AudioFormat, Limits,
};

/// Codec named by the first packet of an Ogg stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OggCodec {
    Vorbis,
    Opus,
    Other,
}

/// Identify the codec when the head contains the complete first packet.
pub fn ogg_codec(head: &[u8]) -> Option<OggCodec> {
    let prefix = first_packet_prefix(head)?;
    Some(if prefix.starts_with(b"\x01vorbis") {
        OggCodec::Vorbis
    } else if prefix.starts_with(b"OpusHead") {
        OggCodec::Opus
    } else {
        OggCodec::Other
    })
}

// The first segment contains the signature. Check the packet terminates,
// including across page boundaries, without assembling its contents.
fn first_packet_prefix(bytes: &[u8]) -> Option<&[u8]> {
    let mut page = ogg::parse_page(bytes, 0)?;
    let serial = page.serial;
    let mut prefix = None;
    if page.continued() {
        return None;
    }
    loop {
        if page.serial == serial {
            let lacing = &bytes[page.seg_table..page.body];
            if let Some(&len) = lacing.first() {
                prefix.get_or_insert(&bytes[page.body..page.body + usize::from(len)]);
                if lacing.iter().any(|&len| len < 255) {
                    return prefix;
                }
            }
            if page.end_of_stream() {
                return None;
            }
        }
        page = ogg::parse_page(bytes, page.end)?;
        if page.serial == serial && page.continued() != prefix.is_some() {
            return None;
        }
    }
}

const WAV_BLOCK: usize = 4096;
const MP3_BLOCK: usize = 1152;

struct WavStream<'a> {
    data: &'a [u8],
    at: usize,
    layout: wav::Layout,
    frame_bytes: usize,
    out: Vec<f32>,
}

impl<'a> WavStream<'a> {
    fn open(bytes: &'a [u8], limits: Limits) -> Result<Self, AudioError> {
        let layout = wav::layout(bytes)?;
        let channels = usize::from(layout.channels);
        if channels > limits.max_channels {
            return Err(AudioError::TooLarge("channel count"));
        }
        // Validate the sample format even for an empty data chunk.
        wav::decode_samples_into(&[], layout.format, layout.bits, &mut Vec::new())?;
        let frame_bytes = usize::from(layout.bits / 8) * channels;
        let data = &bytes[layout.start..layout.end];
        let frames = data.len() / frame_bytes;
        if frames > limits.max_frames {
            return Err(AudioError::TooLarge("frames"));
        }
        Ok(Self {
            data: &data[..frames * frame_bytes],
            at: 0,
            layout,
            frame_bytes,
            out: Vec::with_capacity(frames.min(WAV_BLOCK) * channels),
        })
    }

    fn next(&mut self) -> Result<Option<&[f32]>, AudioError> {
        let remaining = &self.data[self.at..];
        if remaining.is_empty() {
            return Ok(None);
        }
        let len = remaining.len().min(WAV_BLOCK * self.frame_bytes);
        wav::decode_samples_into(&remaining[..len], self.layout.format, self.layout.bits, &mut self.out)?;
        self.at += len;
        Ok(Some(&self.out))
    }
}

// MP3 has already trimmed the encoder delay at the front. Keep just the
// possible padding at the back until another frame proves it is audio.
struct Mp3Stream<'a> {
    decoder: Mp3Decoder<'a>,
    tail_samples: usize,
    buf: Vec<f32>,
    emitted: usize,
    deferred_error: Option<AudioError>,
}

impl<'a> Mp3Stream<'a> {
    fn new(decoder: Mp3Decoder<'a>) -> Self {
        let channels = usize::from(decoder.channels());
        let tail_samples = decoder.trim().1.min(4095) as usize * channels;
        let capacity = if tail_samples == 0 { 0 } else { tail_samples + MP3_BLOCK * channels };
        Self { decoder, tail_samples, buf: Vec::with_capacity(capacity), emitted: 0, deferred_error: None }
    }

    fn read<'b>(
        decoder: &'b mut Mp3Decoder<'a>, rate: u32, channels: u16,
    ) -> Result<Option<&'b [f32]>, AudioError> {
        match decoder.next_frame()? {
            Some(frame) if frame.rate == rate && frame.channels == channels => Ok(Some(frame.pcm)),
            Some(_) => Err(AudioError::Unsupported("format change")),
            None => Ok(None),
        }
    }

    fn next(&mut self, rate: u32, channels: u16) -> Result<Option<&[f32]>, AudioError> {
        if self.tail_samples == 0 {
            return Self::read(&mut self.decoder, rate, channels);
        }
        if let Some(error) = self.deferred_error.take() {
            return Err(error);
        }
        self.buf.drain(..self.emitted);
        self.emitted = 0;
        loop {
            match Self::read(&mut self.decoder, rate, channels) {
                Ok(Some(pcm)) => self.buf.extend_from_slice(pcm),
                Ok(None) => return Ok(None),
                Err(error) if self.buf.is_empty() => return Err(error),
                Err(error) => {
                    // Only a clean end proves that the held samples are padding.
                    self.deferred_error = Some(error);
                    return Ok(Some(&self.buf));
                }
            }
            self.emitted = self.buf.len().saturating_sub(self.tail_samples);
            if self.emitted > 0 {
                return Ok(Some(&self.buf[..self.emitted]));
            }
        }
    }
}

// The Vorbis decoder stops at the end of its first logical stream. Look for
// a new BOS after its EOS so a multiplexed stream is not a format change.
fn changed_ogg_link(bytes: &[u8], rate: u32, channels: u16) -> Option<bool> {
    let first = ogg::first_page(bytes)?;
    let last = ogg::last_page(bytes, Some(first.serial))?;
    if !last.end_of_stream() {
        return None;
    }
    let rest = &bytes[last.end..];
    let next = ogg::first_page(rest)?;
    if !next.begin_of_stream() {
        return None;
    }
    let packet = first_packet_prefix(&rest[next.start..])?;
    if !packet.starts_with(b"\x01vorbis") {
        return Some(true);
    }
    let next_channels = u16::from(*packet.get(11)?);
    let next_rate = u32::from_le_bytes(packet.get(12..16)?.try_into().ok()?);
    Some((rate, channels) != (next_rate, next_channels))
}

enum Decoder<'a> {
    Wav(WavStream<'a>),
    Mp3(Box<Mp3Stream<'a>>),
    Vorbis(Box<VorbisDecoder<'a>>, &'a [u8]),
    Flac(FlacDecoder<'a>),
}

struct Blocks<'a> {
    decoder: Decoder<'a>,
    rate: u32,
    channels: u16,
    total: Option<u64>,
    done: bool,
}

impl Blocks<'_> {
    fn next(&mut self, position: u64, limits: Limits) -> Result<Option<&[f32]>, AudioError> {
        if self.done {
            return Ok(None);
        }
        self.done = true;
        let block = match &mut self.decoder {
            Decoder::Wav(wav) => wav.next()?,
            Decoder::Mp3(mp3) => mp3.next(self.rate, self.channels)?,
            Decoder::Vorbis(decoder, bytes) => match decoder.next_block()? {
                Some(pcm) => Some(pcm),
                None if changed_ogg_link(bytes, self.rate, self.channels) == Some(true) => {
                    return Err(AudioError::Unsupported("format change"));
                }
                None => None,
            },
            Decoder::Flac(decoder) => match decoder.next_frame() {
                Ok(frame) => frame.map(|f| f.pcm),
                Err(AudioError::Corrupt("flac frame channel count" | "flac frame format change")) => {
                    return Err(AudioError::Unsupported("format change"));
                }
                Err(error) => return Err(error),
            },
        };
        if let Some(pcm) = block {
            let frames = (pcm.len() / usize::from(self.channels)) as u64;
            if frames > (limits.max_frames as u64).saturating_sub(position) {
                return Err(AudioError::TooLarge("frames"));
            }
            self.done = false;
        }
        Ok(block)
    }
}

/// Progressive interleaved PCM with one sample rate and channel count.
pub struct AudioStream<'a> {
    bytes: &'a [u8],
    limits: Limits,
    blocks: Blocks<'a>,
    position: u64,
    // Only a seek that stops inside a compressed block copies samples.
    pending: Vec<f32>,
    pending_at: usize,
}

impl<'a> AudioStream<'a> {
    /// Identify the container and open its decoder without collecting PCM.
    pub fn open(bytes: &'a [u8], limits: Limits) -> Result<Self, AudioError> {
        let (decoder, rate, channels, total) = match sniff(bytes).ok_or(AudioError::UnknownFormat)? {
            AudioFormat::Wav => {
                let wav = WavStream::open(bytes, limits)?;
                let total = Some((wav.data.len() / wav.frame_bytes) as u64);
                let (rate, ch) = (wav.layout.rate, wav.layout.channels);
                (Decoder::Wav(wav), rate, ch, total)
            }
            AudioFormat::Mp3 => {
                let mp3 = Mp3Decoder::with_limits(bytes, limits)?;
                let (rate, ch) = (mp3.rate(), mp3.channels());
                if usize::from(ch) > limits.max_channels {
                    return Err(AudioError::TooLarge("channel count"));
                }
                // MPEG-1 uses 1152 samples per frame, the lower rates use 576.
                let per_frame = if rate >= 32_000 { 1152 } else { 576 };
                let (front, back) = mp3.trim();
                let total = mp3.declared_frames().filter(|&n| n != 0).map(|n| {
                    (u64::from(n) * per_frame).saturating_sub(front + back)
                });
                (Decoder::Mp3(Box::new(Mp3Stream::new(mp3))), rate, ch, total)
            }
            AudioFormat::Flac => {
                let flac = FlacDecoder::with_limits(bytes, limits)?;
                let (rate, ch, total) = (flac.rate(), flac.channels(), flac.total_frames());
                (Decoder::Flac(flac), rate, ch, total)
            }
            AudioFormat::OggVorbis => {
                let vorbis = VorbisDecoder::with_limits(bytes, limits)?;
                let (rate, ch, total) = (vorbis.rate(), vorbis.channels(), vorbis.total_frames());
                if total.is_some_and(|n| n > limits.max_frames as u64) {
                    return Err(AudioError::TooLarge("frames"));
                }
                (Decoder::Vorbis(Box::new(vorbis), bytes), rate, ch, total)
            }
        };
        // Reserve one possible remainder. MP3 frame counts in tags are only
        // hints. FLAC and Vorbis enforce their declared total on every block.
        let block_bound = match &decoder {
            Decoder::Wav(_) => 0, // direct byte seek
            Decoder::Mp3(mp3) => MP3_BLOCK.max(mp3.tail_samples / usize::from(channels)),
            Decoder::Flac(_) => total.unwrap_or(u64::MAX).min(u64::from(u16::MAX)) as usize,
            Decoder::Vorbis(..) => total.unwrap_or(u64::MAX).min(2 * 8192) as usize,
        };
        Ok(Self {
            bytes,
            limits,
            blocks: Blocks { decoder, rate, channels, total, done: false },
            position: 0,
            pending: Vec::with_capacity(block_bound * usize::from(channels)),
            pending_at: 0,
        })
    }

    /// The container and codec found in the input.
    pub fn format(&self) -> AudioFormat {
        match self.blocks.decoder {
            Decoder::Mp3(_) => AudioFormat::Mp3,
            Decoder::Vorbis(..) => AudioFormat::OggVorbis,
            Decoder::Flac(_) => AudioFormat::Flac,
            Decoder::Wav(_) => AudioFormat::Wav,
        }
    }

    /// Samples per second in each channel.
    pub fn rate(&self) -> u32 { self.blocks.rate }

    /// Interleaved samples per frame.
    pub fn channels(&self) -> u16 { self.blocks.channels }

    /// The input's claimed length in PCM frames, when known.
    pub fn total_frames(&self) -> Option<u64> { self.blocks.total }

    /// Frame at which the next block will start.
    pub fn position(&self) -> u64 { self.position }

    /// Return the next nonempty block, or `None` at the end.
    pub fn next_block(&mut self) -> Result<Option<&[f32]>, AudioError> {
        let ch = usize::from(self.channels());
        if self.pending_at < self.pending.len() {
            let pcm = &self.pending[self.pending_at..];
            self.pending_at = self.pending.len();
            self.position += (pcm.len() / ch) as u64;
            return Ok(Some(pcm));
        }
        let block = self.blocks.next(self.position, self.limits)?;
        if let Some(pcm) = block {
            self.position += (pcm.len() / ch) as u64;
        }
        Ok(block)
    }

    /// Start the next block at `frame`, clamping to the actual end.
    /// Compressed audio is decoded forward to preserve decoder history.
    pub fn seek(&mut self, frame: u64) -> Result<(), AudioError> {
        if let Decoder::Wav(wav) = &mut self.blocks.decoder {
            self.position = frame.min((wav.data.len() / wav.frame_bytes) as u64);
            wav.at = self.position as usize * wav.frame_bytes;
            self.blocks.done = wav.at == wav.data.len();
            return Ok(());
        }
        if frame < self.position {
            *self = Self::open(self.bytes, self.limits)?;
        }
        let ch = usize::from(self.channels());
        let available = ((self.pending.len() - self.pending_at) / ch) as u64;
        let skip = (frame - self.position).min(available);
        self.pending_at += skip as usize * ch;
        self.position += skip;
        while self.position < frame {
            let Some(pcm) = self.blocks.next(self.position, self.limits)? else {
                break;
            };
            let frames = (pcm.len() / ch) as u64;
            let take = (frame - self.position).min(frames);
            self.position += take;
            if take < frames {
                self.pending.clear();
                self.pending.extend_from_slice(&pcm[take as usize * ch..]);
                self.pending_at = 0;
            }
        }
        Ok(())
    }
}

const FINE_BINS: usize = 4096;

/// A fixed-memory waveform accumulator for audio of unknown length.
pub struct PeakFold {
    bins: usize,
    peaks: Vec<f32>,
    frames: u64,
    span: u64,
}

impl PeakFold {
    /// Accumulate peaks for a waveform of `bins` pixels.
    pub fn new(bins: usize) -> Self {
        Self { bins, peaks: Vec::with_capacity(if bins == 0 { 0 } else { FINE_BINS }), frames: 0, span: 1 }
    }

    /// Fold complete frames, taking the loudest sample across channels.
    pub fn push(&mut self, interleaved: &[f32], channels: u16) {
        let ch = usize::from(channels);
        if ch == 0 {
            return;
        }
        let count = interleaved.len() / ch;
        if self.bins == 0 {
            self.frames = self.frames.saturating_add(count as u64);
            return;
        }
        let mut samples = &interleaved[..count * ch];
        while !samples.is_empty() {
            let mut index = (self.frames / self.span) as usize;
            if index == FINE_BINS {
                for i in 0..FINE_BINS / 2 {
                    self.peaks[i] = self.peaks[2 * i].max(self.peaks[2 * i + 1]);
                }
                self.peaks.truncate(FINE_BINS / 2);
                self.span *= 2;
                index = FINE_BINS / 2;
            }
            if index == self.peaks.len() {
                self.peaks.push(0.0);
            }
            let room = self.span - self.frames % self.span;
            let take = room.min((samples.len() / ch) as u64);
            let (part, rest) = samples.split_at(take as usize * ch);
            self.peaks[index] = part.iter().fold(self.peaks[index], |peak, s| peak.max(s.abs()));
            self.frames = self.frames.saturating_add(take);
            samples = rest;
        }
    }

    /// Return the peak bytes and the number of complete frames seen.
    pub fn finish(self) -> (Vec<u8>, u64) {
        if self.bins == 0 || self.frames == 0 {
            return (Vec::new(), self.frames);
        }
        // Round boundaries to fine bins. The last one may be only partly full.
        let boundary = |i: usize| {
            (i as u128 * self.frames as u128 / self.bins as u128 / self.span as u128) as usize
        };
        let mut start = 0;
        let mut out = Vec::with_capacity(self.bins);
        for i in 1..=self.bins {
            let end = if i == self.bins { self.peaks.len() } else { boundary(i) };
            let peak = self.peaks[start..end.max(start + 1)].iter().copied().fold(0.0, f32::max);
            out.push((peak.min(1.0) * 255.0).round() as u8);
            start = end;
        }
        (out, self.frames)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{decode_audio, flac, mp3, ogg};
    use makepad_audio_encode::{
        encode_vorbis, mp3::{encode_mp3, Mp3Options}, ogg::OggWriter, EncodeOptions,
    };
    use std::sync::OnceLock;

    const RATE: u32 = 48_000;
    // One sample beyond a Vorbis hop leaves a playable block before the damaged last page.
    const FRAMES: usize = makepad_audio_encode::setup::HOP + 1;

    fn stereo_wav(pcm: &[f32]) -> Vec<u8> {
        let size = (pcm.len() * 4) as u32;
        let mut file = b"RIFF".to_vec();
        file.extend_from_slice(&(36 + size).to_le_bytes());
        file.extend_from_slice(b"WAVEfmt \x10\0\0\0\x01\0\x02\0");
        file.extend_from_slice(&RATE.to_le_bytes());
        file.extend_from_slice(&(RATE * 4).to_le_bytes());
        file.extend_from_slice(b"\x04\0\x10\0data");
        file.extend_from_slice(&size.to_le_bytes());
        for &value in pcm {
            let sample = (value * 32767.0) as i16;
            file.extend_from_slice(&sample.to_le_bytes());
            file.extend_from_slice(&(-sample).to_le_bytes());
        }
        file
    }

    fn verbatim_flac(pcm: &[f32]) -> Vec<u8> {
        let mut file = b"fLaC\x80\0\0\x22".to_vec();
        file.extend_from_slice(&flac::tests::streaminfo_body(RATE, 1, 16, pcm.len() as u64, 200, [0; 16]));
        for (i, block) in pcm.chunks(200).enumerate() {
            let start = file.len();
            file.extend_from_slice(&[0xff, 0xf8, 0x60, 0]);
            flac::bits::write_utf8_uint(&mut file, i as u64);
            file.push((block.len() - 1) as u8);
            file.push(flac::frame::crc8(&file[start..]));
            file.push(2); // VERBATIM, no wasted bits
            for &sample in block {
                file.extend_from_slice(&((sample * 32767.0) as i16).to_be_bytes());
            }
            let crc = flac::frame::crc16(&file[start..]);
            file.extend_from_slice(&crc.to_be_bytes());
        }
        file
    }

    fn fixtures() -> &'static [(AudioFormat, Vec<u8>)] {
        static FILES: OnceLock<Vec<(AudioFormat, Vec<u8>)>> = OnceLock::new();
        FILES.get_or_init(|| {
            let pcm: Vec<_> = (0..FRAMES).map(|i| {
                let phase = i.saturating_sub(FRAMES / 2) as f32 * 440.0 / RATE as f32;
                0.5 * (phase * std::f32::consts::TAU).sin()
            }).collect();
            // Two independent two-frame clips give the multi-frame tail trim enough audio.
            let mp3 = encode_mp3(RATE, 1, &pcm, &Mp3Options { threads: 1, ..Default::default() }).unwrap();
            vec![
                (AudioFormat::Wav, stereo_wav(&pcm)),
                (AudioFormat::Mp3, mp3.repeat(2)),
                (AudioFormat::OggVorbis, encode_vorbis(RATE, 1, &pcm, &EncodeOptions { threads: 1, ..Default::default() }).unwrap()),
                (AudioFormat::Flac, verbatim_flac(&pcm)),
            ]
        })
    }

    fn with_lame_tag(mp3: &[u8]) -> Vec<u8> {
        let hdr = mp3::FrameHeader::parse(u32::from_be_bytes(mp3[..4].try_into().unwrap())).unwrap();
        let mut file = vec![0; hdr.frame_bytes];
        file[..4].copy_from_slice(&mp3[..4]);
        let info = 4 + hdr.side_info_bytes();
        file[info..info + 4].copy_from_slice(b"Info");
        file[info + 7] = 1; // audio frame count
        assert_eq!(mp3.len() % hdr.frame_bytes, 0); // 48 kHz CBR, no padding slots
        file[info + 8..info + 12].copy_from_slice(&((mp3.len() / hdr.frame_bytes) as u32).to_be_bytes());
        let lame = info + 12;
        file[lame..lame + 4].copy_from_slice(b"LAME");
        // Delay 576, padding 3000. The tail spans more than one MP3 frame.
        file[lame + 21..lame + 24].copy_from_slice(&[0x24, 0x0b, 0xb8]);
        file.extend_from_slice(mp3);
        assert_eq!(mp3::Mp3Decoder::new(&file).unwrap().gapless(), Some((576, 3000)));
        file
    }

    fn read_rest(stream: &mut AudioStream<'_>) -> Vec<f32> {
        let mut samples = Vec::new();
        let ch = stream.channels() as usize;
        let mut position = stream.position();
        while let Some(block) = stream.next_block().unwrap() {
            assert!(!block.is_empty());
            assert_eq!(block.len() % ch, 0);
            position += (block.len() / ch) as u64;
            samples.extend_from_slice(block);
            assert_eq!(stream.position(), position);
        }
        samples
    }

    fn assert_pcm(fmt: AudioFormat, actual: &[f32], expected: &[f32]) {
        assert_eq!(actual.len(), expected.len(), "{fmt:?} sample count");
        if let Some(index) = actual.iter().zip(expected).position(|(a, b)| a.to_bits() != b.to_bits()) {
            panic!("{fmt:?} sample {index}: got {}, expected {}", actual[index], expected[index]);
        }
    }

    fn compare_decode(fmt: AudioFormat, file: &[u8]) {
        let reference = decode_audio(file, fmt).unwrap();
        let mut stream = AudioStream::open(file, Limits::with_max_frames(usize::MAX)).unwrap();
        assert_eq!((stream.format(), stream.rate(), stream.channels()), (fmt, reference.rate, reference.channels));
        if fmt != AudioFormat::Mp3 {
            assert_eq!(stream.total_frames(), Some(reference.frames() as u64), "{fmt:?}");
        }
        assert_pcm(fmt, &read_rest(&mut stream), &reference.pcm_interleaved_f32);
        assert_eq!(stream.position(), reference.frames() as u64);
    }

    #[test]
    fn stream_matches_decode_all_for_every_format() {
        for (fmt, file) in fixtures() {
            compare_decode(*fmt, file);
            if *fmt == AudioFormat::Mp3 {
                let tagged = with_lame_tag(file);
                compare_decode(*fmt, &tagged);
                let mut stream = AudioStream::open(&tagged, Limits::default()).unwrap();
                let claimed = stream.total_frames();
                stream.seek(u64::MAX).unwrap();
                assert_eq!(claimed, Some(stream.position()));
            }
            let limits = Limits { max_channels: 0, ..Limits::default() };
            assert!(AudioStream::open(file, limits).is_err(), "{fmt:?} channel budget");
        }
    }

    #[test]
    fn seek_gives_the_tail_of_a_straight_decode() {
        for (fmt, file) in fixtures() {
            let mut stream = AudioStream::open(file, Limits::default()).unwrap();
            let ch = stream.channels() as usize;
            let boundary = (stream.next_block().unwrap().unwrap().len() / ch) as u64;
            stream.seek(0).unwrap();
            let full = read_rest(&mut stream);
            let end = (full.len() / ch) as u64;
            let inside = (FRAMES / 2 + 1) as u64;
            for n in [0, 1, boundary, inside, end - 1, end + 123, 1] {
                stream.seek(n).unwrap();
                stream.seek(n).unwrap(); // A seek within a pending block is idempotent.
                assert_eq!(stream.position(), n.min(end), "{fmt:?} seek {n}");
                assert_pcm(*fmt, &read_rest(&mut stream), &full[n.min(end) as usize * ch..]);
            }
            stream.seek(1).unwrap();
            stream.seek(inside).unwrap();
            assert_pcm(*fmt, &read_rest(&mut stream), &full[inside as usize * ch..]);
        }
    }

    // The encoder packs short clips onto one audio page. Give each packet a
    // page so the test can break the last page after a playable prefix.
    fn paged_vorbis(file: &[u8], rate: u32) -> Vec<u8> {
        let mut reader = ogg::PacketReader::new(file);
        let mut writer = OggWriter::new(rate);
        let mut i = 0usize;
        while let Some(packet) = reader.next_packet().unwrap() {
            let mut data = packet.data.to_vec();
            let mut granule = 0;
            if i == 0 {
                data[12..16].copy_from_slice(&rate.to_le_bytes());
            } else if i >= 3 {
                granule = ((i - 3) * makepad_audio_encode::setup::HOP).min(FRAMES) as u64;
            }
            writer.packet(&data, granule, packet.end_of_stream);
            writer.flush();
            i += 1;
        }
        writer.finish()
    }

    #[test]
    fn a_stream_that_breaks_mid_file_keeps_what_came_before() {
        for (fmt, source) in fixtures() {
            let mut file = if *fmt == AudioFormat::OggVorbis { paged_vorbis(source, RATE) } else { source.clone() };
            let at = if *fmt == AudioFormat::OggVorbis {
                ogg::last_page(&file, None).unwrap().start
            } else { file.len() * 3 / 5 };
            let end = (at + 64).min(file.len());
            file[at..end].fill(0x55);
            for damaged in [&file[..at], &file[..]] {
                let mut stream = AudioStream::open(damaged, Limits::default()).unwrap();
                let mut blocks = 0;
                while let Ok(Some(block)) = stream.next_block() {
                    assert!(!block.is_empty());
                    blocks += 1;
                }
                assert!(blocks > 0, "{fmt:?} lost the intact prefix");
            }
            if *fmt == AudioFormat::Wav {
                let mut partial = AudioStream::open(&source[..source.len() - 1], Limits::default()).unwrap();
                assert_eq!(read_rest(&mut partial).len(), 2 * (FRAMES - 1));
            }
            let mut chain = source.clone();
            match fmt {
                AudioFormat::OggVorbis => chain.extend(paged_vorbis(source, RATE * 2)),
                AudioFormat::Mp3 => {
                    // Three mono MPEG-1 frames at 44.1 kHz after the 48 kHz clip.
                    let mut frame = [0; 417];
                    frame[..4].copy_from_slice(&0xfffb_90c0u32.to_be_bytes());
                    for _ in 0..3 { chain.extend_from_slice(&frame); }
                }
                _ => continue,
            }
            let mut stream = AudioStream::open(&chain, Limits::default()).unwrap();
            loop {
                match stream.next_block() {
                    Ok(Some(_)) => continue,
                    Err(AudioError::Unsupported("format change")) => break,
                    result => panic!("{fmt:?} format change: {result:?}"),
                }
            }
            assert_eq!(stream.position(), decode_audio(source, *fmt).unwrap().frames() as u64);
        }
        for size in [0, 1, 11, 4096] {
            assert!(AudioStream::open(&vec![0x55; size], Limits::default()).is_err());
        }
    }

    #[test]
    fn peak_fold_follows_the_envelope_at_any_length() {
        let mut expected = Vec::new();
        for frames in [100, 16_400] { // the long envelope crosses three fold boundaries
            let mut fold = PeakFold::new(5);
            let mut at = 0;
            let mut pcm = Vec::new();
            for chunk in [1, 7, 4096].into_iter().cycle() {
                let end = (at + chunk).min(frames);
                pcm.clear();
                for i in at..end {
                    let t = (i / (frames / 100)) as usize;
                    let sample = if t < 20 { 0.0 } else { [0.0, 0.5, 0.0, -0.5][t % 4] };
                    pcm.extend_from_slice(&[0.0, sample]);
                }
                fold.push(&pcm, 2);
                at = end;
                if at == frames { break; }
            }
            let (peaks, seen) = fold.finish();
            assert_eq!(seen, frames as u64);
            assert_eq!(peaks.len(), 5);
            assert_eq!(peaks[0], 0);
            assert!(peaks[1..].iter().all(|&p| p.abs_diff(128) <= 2));
            if !expected.is_empty() { assert_eq!(peaks, expected); }
            expected = peaks;
        }
        let mut none = PeakFold::new(0);
        none.push(&[1.0], 1);
        assert_eq!(none.finish(), (vec![], 1));
        let mut empty = PeakFold::new(10);
        empty.push(&[1.0], 0);
        assert_eq!(empty.finish(), (vec![], 0));
    }

    #[test]
    fn ogg_codec_names_vorbis_and_opus() {
        for (packet, codec) in [
            (&b"\x01vorbis"[..], OggCodec::Vorbis),
            (&b"OpusHead"[..], OggCodec::Opus),
            (&b"other"[..], OggCodec::Other),
        ] {
            let mut writer = OggWriter::new(1);
            writer.packet(packet, 0, true);
            let file = writer.finish();
            assert_eq!(ogg_codec(&file), Some(codec));
            assert_eq!(ogg_codec(&file[..file.len() - 1]), None);
        }
        assert_eq!(ogg_codec(b"not Ogg"), None);
        assert_eq!(ogg_codec(b"OggS"), None);
    }
}
