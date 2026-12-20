//! AAC-LC access units to interleaved float PCM on the decoder worker.

use crate::audio_stream_decoder::{admit_format, AAC_RATES};
use crate::{CloseRequest, VideoFileError};
use makepad_apple_sys::{AudioFormatId, CAudioStreamBasicDescription, LinearPcmFlags, OSStatus, _AudioBuffer};
use std::ffi::c_void;
use std::ptr;

pub(crate) type Converter = *mut c_void;

// AudioBufferList is variable-sized. Both sides of this converter use one buffer.
#[repr(C)]
pub(crate) struct BufferList {
    pub(crate) count: u32,
    pub(crate) buffer: _AudioBuffer,
}

#[repr(C)]
#[derive(Default)]
pub(crate) struct PacketDescription {
    pub(crate) offset: i64,
    pub(crate) variable_frames: u32,
    pub(crate) bytes: u32,
}

pub(crate) type InputProc = unsafe extern "C" fn(
    Converter, *mut u32, *mut BufferList, *mut *mut PacketDescription, *mut c_void,
) -> OSStatus;

#[link(name = "AudioToolbox", kind = "framework")]
extern "C" {
    pub(crate) fn AudioConverterNew(input: *const CAudioStreamBasicDescription, output: *const CAudioStreamBasicDescription, converter: *mut Converter) -> OSStatus;
    pub(crate) fn AudioConverterSetProperty(converter: Converter, property: u32, size: u32, data: *const c_void) -> OSStatus;
    pub(crate) fn AudioConverterFillComplexBuffer(converter: Converter, input: InputProc, context: *mut c_void,
        packets: *mut u32, output: *mut BufferList, descriptions: *mut PacketDescription) -> OSStatus;
    fn AudioConverterReset(converter: Converter) -> OSStatus;
    pub(crate) fn AudioConverterDispose(converter: Converter) -> OSStatus;
}

pub(crate) const NEED_INPUT: OSStatus = i32::from_be_bytes(*b"more");
const DECOMPRESSION_COOKIE: u32 = u32::from_be_bytes(*b"dmgc");

fn channel_count(layout: u8) -> Option<u8> {
    match layout {
        1..=6 => Some(layout),
        7 | 12 | 14 => Some(8),
        11 => Some(7),
        _ => None,
    }
}

// AudioToolbox expects the MPEG-4 ES_Descriptor, including the nested
// DecoderConfigDescriptor and DecoderSpecificInfo, without the MP4 box header.
fn magic_cookie(config: &[u8]) -> Result<Vec<u8>, VideoFileError> {
    let mut cookie = Vec::new();
    let descriptor = |out: &mut Vec<u8>, tag: u8, size: usize| {
        out.push(tag);
        for shift in [21, 14, 7, 0] {
            out.push(((size >> shift) & 127) as u8 | if shift > 0 { 128 } else { 0 });
        }
    };
    // Each descriptor uses four 7-bit length groups.
    let len = config.len();
    if len > 0x0fff_ffff - 29 {
        return Err(VideoFileError::new("AAC AudioSpecificConfig too large"));
    }
    descriptor(&mut cookie, 3, 29 + len);
    cookie.extend_from_slice(&[0, 1, 0]); // ES_ID, flags
    descriptor(&mut cookie, 4, 18 + len);
    cookie.extend_from_slice(&[0x40, 0x15]); // MPEG-4 audio
    cookie.extend_from_slice(&[0; 11]); // unknown buffer size and bit rates
    descriptor(&mut cookie, 5, len);
    cookie.extend_from_slice(config);
    cookie.extend_from_slice(&[6, 1, 2]); // SLConfigDescriptor
    Ok(cookie)
}

// The converter can retain both pointers until its next input callback, even
// across Fill calls. Refill this storage only from inside the callback.
#[derive(Default)]
struct Packet {
    bytes: Vec<u8>,
    description: Box<PacketDescription>,
}

struct Input<'a> {
    packet: &'a mut Packet,
    next: Option<&'a [u8]>,
    channels: u32,
    eof: bool,
}

unsafe extern "C" fn supply(
    _: Converter, count: *mut u32, buffers: *mut BufferList, descriptions: *mut *mut PacketDescription, context: *mut c_void,
) -> OSStatus {
    // SAFETY: Fill synchronously passes our live Input and provides writable
    // packet count, one interleaved buffer and an optional description slot.
    unsafe {
        let input = &mut *context.cast::<Input<'_>>();
        let Some(frame) = input.next.take() else {
            *count = 0;
            (*buffers).buffer.mDataByteSize = 0;
            return if input.eof { 0 } else { NEED_INPUT };
        };
        let packet = &mut input.packet;
        packet.bytes.clear();
        packet.bytes.extend_from_slice(frame);
        packet.description.bytes = frame.len() as u32;
        *count = 1;
        *buffers = BufferList {
            count: 1,
            buffer: _AudioBuffer {
                mNumberChannels: input.channels,
                mDataByteSize: packet.description.bytes,
                mData: packet.bytes.as_mut_ptr().cast(),
            },
        };
        if !descriptions.is_null() {
            *descriptions = &mut *packet.description;
        }
        0
    }
}

/// A worker-owned AudioToolbox decoder. One output frame contains one f32 per channel.
pub struct AudioStreamDecoder {
    converter: Converter,
    packet: Packet,
    rate: u32,
    channels: u8,
    adts: bool,
    started: bool,
    ended: bool,
    close: CloseRequest,
}

// SAFETY: The converter is exclusively owned and driven through &mut self.
// No callback runs outside Fill, and the packet allocations survive a move.
unsafe impl Send for AudioStreamDecoder {}

impl Drop for AudioStreamDecoder {
    fn drop(&mut self) {
        // SAFETY: This is the unique owner, and packet storage is still live.
        unsafe { AudioConverterDispose(self.converter); }
    }
}

impl AudioStreamDecoder {
    pub fn decodes_aac() -> bool {
        Self::new_aac(&[0x11, 0x90], 48_000, 2, CloseRequest::default()).is_ok()
    }

    /// Supply the MP4 AudioSpecificConfig, or an empty config for ADTS packets
    /// with the given rate and channel count.
    pub fn new_aac(config: &[u8], sample_rate: u32, channels: u8, close: CloseRequest) -> Result<Self, VideoFileError> {
        admit_format(None, (sample_rate, channels))?;
        let adts = config.is_empty();
        let asc;
        let config = if adts {
            let index = AAC_RATES.iter().position(|&rate| rate == sample_rate).unwrap() as u8;
            let layout = match channels {
                1..=6 => channels,
                8 => 7,
                _ => return Err(VideoFileError::new("unsupported ADTS channel layout")),
            };
            asc = [0x10 | (index >> 1), (index << 7) | (layout << 3)];
            &asc[..]
        } else {
            config
        };
        let [first, second, ..] = *config else {
            return Err(VideoFileError::new("truncated AAC AudioSpecificConfig"));
        };
        let index = ((first & 7) << 1) | (second >> 7);
        let (rate, flags) = if index == 15 {
            let [_, b, c, d, e, ..] = *config else {
                return Err(VideoFileError::new("truncated explicit AAC sample rate"));
            };
            (u32::from_be_bytes([b & 0x7f, c, d, e]) >> 7, e)
        } else {
            (AAC_RATES.get(index as usize).copied().unwrap_or(0), second)
        };
        let layout = (flags >> 3) & 15;
        if first >> 3 != 2 || rate != sample_rate || (layout != 0 && channel_count(layout) != Some(channels)) {
            return Err(VideoFileError::new("invalid or unsupported AAC-LC AudioSpecificConfig"));
        }
        let cookie = magic_cookie(config)?;
        let input = CAudioStreamBasicDescription {
            mSampleRate: f64::from(sample_rate), mFormatID: AudioFormatId::MPEG4AAC, mFormatFlags: 2,
            mBytesPerPacket: 0, mFramesPerPacket: if flags & 4 == 0 { 1024 } else { 960 },
            mBytesPerFrame: 0, mChannelsPerFrame: u32::from(channels), mBitsPerChannel: 0, mReserved: 0,
        };
        let bytes = u32::from(channels) * 4;
        let output = CAudioStreamBasicDescription {
            mSampleRate: input.mSampleRate, mFormatID: AudioFormatId::LinearPCM,
            mFormatFlags: LinearPcmFlags::IS_FLOAT as u32 | LinearPcmFlags::IS_PACKED as u32,
            mBytesPerPacket: bytes, mFramesPerPacket: 1, mBytesPerFrame: bytes,
            mChannelsPerFrame: input.mChannelsPerFrame, mBitsPerChannel: 32, mReserved: 0,
        };
        let mut converter = ptr::null_mut();
        // SAFETY: Both descriptions are initialized and the out slot is writable.
        let status = unsafe { AudioConverterNew(&input, &output, &mut converter) };
        if status != 0 || converter.is_null() {
            return Err(VideoFileError::with_code("AudioConverterNew(AAC)", status));
        }
        let decoder = Self {
            converter, packet: Packet::default(), rate: sample_rate, channels,
            adts, started: false, ended: false, close,
        };
        // SAFETY: SetProperty copies the supplied config during the call.
        let status = unsafe { AudioConverterSetProperty(converter, DECOMPRESSION_COOKIE, cookie.len() as u32, cookie.as_ptr().cast()) };
        if status != 0 {
            return Err(VideoFileError::with_code("AudioConverterSetProperty(AAC cookie)", status));
        }
        Ok(decoder)
    }

    pub fn output_format(&self) -> Option<(u32, u8)> {
        self.started.then_some((self.rate, self.channels))
    }

    fn check_open(&self) -> Result<(), VideoFileError> {
        if self.close.is_closed() { return Err(VideoFileError::new("AAC decoder closed")); }
        Ok(())
    }

    /// Discard pending PCM and filter history before seeking in the same stream.
    pub fn reset(&mut self) -> Result<(), VideoFileError> {
        self.check_open()?;
        // SAFETY: No Fill can be in progress with exclusive access to self.
        let status = unsafe { AudioConverterReset(self.converter) };
        if status != 0 {
            return Err(VideoFileError::with_code("AudioConverterReset(AAC)", status));
        }
        self.started = false;
        self.ended = false;
        Ok(())
    }

    pub fn push_packet_into(&mut self, frame: &[u8], _pts_100ns: i64, out: &mut Vec<f32>) -> Result<(), VideoFileError> {
        self.check_open()?;
        if self.ended { return Err(VideoFileError::new("AAC packet after end of stream")); }
        if frame.is_empty() { return Ok(()); }
        let frame = if self.adts || (frame[0] == 0xff && frame.get(1).is_some_and(|b| b & 0xf6 == 0xf0)) {
            let Some(header) = frame.get(..7) else {
                return Err(VideoFileError::new("truncated ADTS header"));
            };
            let start = if header[1] & 1 == 0 { 9 } else { 7 };
            let len = (usize::from(header[3] & 3) << 11) | (usize::from(header[4]) << 3) | usize::from(header[5] >> 5);
            let index = (header[2] >> 2) & 15;
            let layout = ((header[2] & 1) << 2) | (header[3] >> 6);
            if header[0] != 0xff || header[1] & 0xf6 != 0xf0 || header[2] >> 6 != 1
                || header[6] & 3 != 0 || len != frame.len() || len <= start
                || AAC_RATES.get(index as usize) != Some(&self.rate)
                || channel_count(layout) != Some(self.channels)
            {
                return Err(VideoFileError::new("invalid or incompatible ADTS frame"));
            }
            &frame[start..]
        } else {
            frame
        };
        // Even a single channel needs its element ID, tag, gain and end marker.
        // AudioToolbox may conceal truncated input by emitting a silent frame.
        if frame.len() < 3 { return Err(VideoFileError::new("truncated AAC packet")); }
        if frame.len() > u32::MAX as usize { return Err(VideoFileError::new("AAC packet too large")); }
        self.fill(Some(frame), out)
    }

    pub fn flush_into(&mut self, out: &mut Vec<f32>) -> Result<(), VideoFileError> {
        self.check_open()?;
        if !self.ended {
            self.fill(None, out)?;
            self.ended = true;
        }
        Ok(())
    }

    fn fill(&mut self, frame: Option<&[u8]>, out: &mut Vec<f32>) -> Result<(), VideoFileError> {
        let channels = u32::from(self.channels);
        let mut input = Input { packet: &mut self.packet, next: frame, channels, eof: frame.is_none() };
        loop {
            let mut count = 1024;
            let start = out.len();
            let samples = (count * channels) as usize;
            out.resize(start + samples, 0.0);
            let mut output = BufferList {
                count: 1,
                buffer: _AudioBuffer {
                    mNumberChannels: channels, mDataByteSize: (samples * 4) as u32,
                    mData: out[start..].as_mut_ptr().cast(),
                },
            };
            // SAFETY: Fill borrows input synchronously. Output has room for
            // count interleaved PCM frames, which need no packet descriptions.
            let status = unsafe {
                AudioConverterFillComplexBuffer(self.converter, supply, ptr::from_mut(&mut input).cast(),
                    &mut count, &mut output, ptr::null_mut())
            };
            if status != 0 && status != NEED_INPUT {
                out.truncate(start);
                return Err(VideoFileError::with_code("AudioConverterFillComplexBuffer(AAC)", status));
            }
            if count > 1024 || output.buffer.mDataByteSize != count * channels * 4 {
                out.truncate(start);
                return Err(VideoFileError::new("invalid AAC output size"));
            }
            out.truncate(start + (count * channels) as usize);
            // Corrupt scale factors can produce extreme PCM even on a successful
            // conversion. Allow the same 12 dB of headroom as the Vorbis decoder.
            if out[start..].iter().any(|sample| !(-4.0..=4.0).contains(sample)) {
                out.truncate(start);
                return Err(VideoFileError::new("invalid AAC sample level"));
            }
            self.started |= count > 0;
            if input.eof {
                if count == 0 { return Ok(()); }
            } else if input.next.is_none() {
                return Ok(());
            } else if count == 0 {
                return Err(VideoFileError::new("AAC decoder made no progress"));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // One access unit from the middle of the 440/660 Hz stereo tone in
    // stream_codec::aac_from_our_own_encoder_decodes, recorded at 48 kHz.
    const TONE: &[u8] = &[
        33, 11, 136, 0, 67, 255, 255, 255, 240, 182, 102, 49, 24, 56, 126, 115, 246, 60, 222, 190,
        246, 248, 212, 133, 202, 104, 16, 56, 5, 55, 100, 94, 9, 234, 112, 10, 95, 60, 86, 227,
        147, 0, 70, 101, 90, 97, 58, 146, 145, 145, 150, 219, 172, 186, 203, 172, 184, 7, 158, 253,
        188, 243, 207, 60, 8, 66, 90, 69, 33, 199, 195, 215, 191, 206, 122, 30, 127, 230, 137, 248,
        92, 166, 129, 7, 128, 77, 45, 92, 195, 219, 223, 11, 246, 43, 7, 41, 57, 98, 72, 92,
        212, 173, 213, 172, 172, 225, 166, 20, 192, 107, 214, 1, 61, 122, 248,
    ];

    #[test]
    fn raw_and_adts_decode_the_same_stereo_samples_across_reset() {
        let open = |config: &[u8]| AudioStreamDecoder::new_aac(config, 48_000, 2, CloseRequest::default()).unwrap();
        let mut raw = open(&[0x11, 0x90]);
        assert!(AudioStreamDecoder::decodes_aac());
        let mut reference = Vec::new();
        raw.push_packet_into(TONE, 0, &mut reference).unwrap();
        raw.flush_into(&mut reference).unwrap();
        assert_eq!(raw.output_format(), Some((48_000, 2)));
        assert_eq!(reference.len(), 2048);
        assert!(reference.iter().all(|v| v.abs() < 1.0));
        assert!(reference.iter().any(|v| v.abs() > 0.1));
        raw.flush_into(&mut reference).unwrap();
        assert!(raw.push_packet_into(TONE, 0, &mut reference).is_err());
        assert_eq!(reference.len(), 2048);

        let mut adts = open(&[]);
        for header in [7, 9] {
            let len = TONE.len() + header;
            let mut packet = vec![0xff, if header == 7 { 0xf1 } else { 0xf0 }, 0x4c,
                0x80 | (len >> 11) as u8, (len >> 3) as u8, (len << 5) as u8 | 0x1f, 0xfc];
            packet.resize(header, 0);
            packet.extend_from_slice(TONE);
            assert_eq!(adts.output_format(), None);
            let mut pcm = Vec::new();
            adts.push_packet_into(&packet, 0, &mut pcm).unwrap();
            adts.flush_into(&mut pcm).unwrap();
            assert_eq!(adts.output_format(), Some((48_000, 2)));
            assert_eq!(pcm.len(), reference.len());
            assert!(pcm.iter().zip(&reference).all(|(a, b)| (a - b).abs() < 1e-5), "ADTS header size {header}");
            adts.reset().unwrap();
        }
    }

    #[test]
    fn a_corrupt_stream_cannot_send_extreme_samples_to_the_mixer() {
        use crate::audio_stream_decoder::{RECORDED_CONFIG, RECORDED_FRAME_0};

        let mut decoder = AudioStreamDecoder::new_aac(RECORDED_CONFIG, 48_000, 2, CloseRequest::default()).unwrap();
        let mut out = vec![0.5];
        let decoded = decoder.push_packet_into(RECORDED_FRAME_0, 0, &mut out)
            .and_then(|()| decoder.flush_into(&mut out));
        // The system codec may reject the packet or conceal the damaged audio.
        assert_eq!(out[0], 0.5);
        assert!(out.iter().all(|sample| sample.abs() <= 4.0));
        if decoded.is_err() {
            assert_eq!(out.len(), 1);
            assert_eq!(decoder.output_format(), None);
        }
    }

    #[test]
    fn a_bad_raw_packet_does_not_append_pcm_and_reset_recovers() {
        let mut decoder = AudioStreamDecoder::new_aac(&[0x11, 0x90], 48_000, 2, CloseRequest::default()).unwrap();
        let mut out = vec![1.0];
        assert!(decoder.push_packet_into(&TONE[..1], 0, &mut out).is_err());
        assert_eq!(out, [1.0]);
        assert_eq!(decoder.output_format(), None);
        decoder.reset().unwrap();
        decoder.push_packet_into(TONE, 0, &mut out).unwrap();
        decoder.flush_into(&mut out).unwrap();
        assert_eq!(out.len(), 2049);
        assert_eq!(out[0], 1.0);
        assert!(out[1..].iter().any(|v| v.abs() > 0.1));
    }

    #[test]
    fn invalid_config_and_incomplete_adts_do_not_produce_pcm() {
        for config in [&[0x11][..], &[0x17, 0x90], &[0x11, 0x88]] {
            assert!(AudioStreamDecoder::new_aac(config, 48_000, 2, CloseRequest::default()).is_err());
        }
        let close = CloseRequest::default();
        let mut decoder = AudioStreamDecoder::new_aac(&[], 48_000, 2, close.clone()).unwrap();
        let mut out = vec![1.0];
        for packet in [&[0xff, 0xf1][..], &[0xff, 0xf1, 0x4c, 0x80, 1, 0x1f, 0xfc], &[0; 9]] {
            assert!(decoder.push_packet_into(packet, 0, &mut out).is_err());
        }
        decoder.flush_into(&mut out).unwrap();
        assert_eq!(decoder.output_format(), None);
        close.close();
        assert!(decoder.reset().is_err());
        assert!(decoder.flush_into(&mut out).is_err());
        assert_eq!(out, [1.0]);
    }
}
