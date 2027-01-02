//! AAC-LC and HE-AAC access units to interleaved float PCM on the decoder worker.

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

type PropertyProc = unsafe extern "C" fn(*mut c_void, *mut c_void, u32, *mut u32);
type PacketsProc = unsafe extern "C" fn(*mut c_void, u32, u32, *const c_void, *mut PacketDescription);

#[link(name = "AudioToolbox", kind = "framework")]
extern "C" {
    fn AudioFormatGetProperty(property: u32, specifier_size: u32, specifier: *const c_void, size: *mut u32, data: *mut c_void) -> OSStatus;
    pub(crate) fn AudioConverterNew(input: *const CAudioStreamBasicDescription, output: *const CAudioStreamBasicDescription, converter: *mut Converter) -> OSStatus;
    pub(crate) fn AudioConverterSetProperty(converter: Converter, property: u32, size: u32, data: *const c_void) -> OSStatus;
    pub(crate) fn AudioConverterFillComplexBuffer(converter: Converter, input: InputProc, context: *mut c_void,
        packets: *mut u32, output: *mut BufferList, descriptions: *mut PacketDescription) -> OSStatus;
    fn AudioConverterReset(converter: Converter) -> OSStatus;
    pub(crate) fn AudioConverterDispose(converter: Converter) -> OSStatus;
    fn AudioFileStreamOpen(context: *mut c_void, on_property: PropertyProc, on_packets: PacketsProc, kind: u32, stream: *mut *mut c_void) -> OSStatus;
    fn AudioFileStreamParseBytes(stream: *mut c_void, size: u32, data: *const c_void, flags: u32) -> OSStatus;
    fn AudioFileStreamGetProperty(stream: *mut c_void, property: u32, size: *mut u32, data: *mut c_void) -> OSStatus;
    fn AudioFileStreamClose(stream: *mut c_void) -> OSStatus;
}

pub(crate) const NEED_INPUT: OSStatus = i32::from_be_bytes(*b"more");
const DECOMPRESSION_COOKIE: u32 = u32::from_be_bytes(*b"dmgc");
const FORMAT_LIST: u32 = u32::from_be_bytes(*b"flst");
const ADTS_FILE: u32 = u32::from_be_bytes(*b"adts");

/// `CAudioStreamBasicDescription` with its format ID as the plain number the system fills in.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct StreamFormat {
    rate: f64,
    id: u32,
    flags: u32,
    bytes_per_packet: u32,
    frames_per_packet: u32,
    bytes_per_frame: u32,
    channels: u32,
    bits: u32,
    reserved: u32,
}

#[repr(C)]
struct FormatInfo {
    format: StreamFormat,
    cookie: *const c_void,
    cookie_size: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct FormatListItem {
    format: StreamFormat,
    layout: u32,
}

/// How the system decodes the HE-AAC stream of `cookie`: it lists the fullest decoding first, then
/// the ones of older decoders. `None` when that is not HE-AAC.
fn he_format(cookie: &[u8]) -> Option<CAudioStreamBasicDescription> {
    let info = FormatInfo {
        format: StreamFormat { id: AudioFormatId::MPEG4AAC as u32, ..StreamFormat::default() },
        cookie: cookie.as_ptr().cast(), cookie_size: cookie.len() as u32,
    };
    let mut items = [FormatListItem::default(); 8];
    let mut size = size_of_val(&items) as u32;
    // SAFETY: The specifier and its cookie live through the call, which writes at most size bytes.
    let status = unsafe {
        AudioFormatGetProperty(FORMAT_LIST, size_of::<FormatInfo>() as u32, ptr::from_ref(&info).cast(),
            &mut size, items.as_mut_ptr().cast())
    };
    if status != 0 || (size as usize) < size_of::<FormatListItem>() { return None; }
    let f = items[0].format;
    let id = if f.id == AudioFormatId::MPEG4AAC_HE as u32 { AudioFormatId::MPEG4AAC_HE }
        else if f.id == AudioFormatId::MPEG4AAC_HE_V2 as u32 { AudioFormatId::MPEG4AAC_HE_V2 }
        else { return None };
    Some(CAudioStreamBasicDescription {
        mSampleRate: f.rate, mFormatID: id, mFormatFlags: f.flags, mBytesPerPacket: f.bytes_per_packet,
        mFramesPerPacket: f.frames_per_packet, mBytesPerFrame: f.bytes_per_frame, mChannelsPerFrame: f.channels,
        mBitsPerChannel: f.bits, mReserved: 0,
    })
}

/// Whether an AudioSpecificConfig tells of spectral band replication: in its object type, or in the
/// extension that follows an AAC-LC config.
fn signals_sbr(config: &[u8]) -> bool {
    match config[0] >> 3 {
        5 | 29 => true,
        2 => {
            let explicit_rate = config[0] & 7 == 7 && config[1] & 0x80 != 0;
            // Sync word 0x2b7, object type 5, and the flag that says it is there.
            matches!(config.get(if explicit_rate { 5 } else { 2 }..), Some(&[0x56, 0xe5, flag, ..]) if flag & 0x80 != 0)
        }
        _ => false,
    }
}

/// The access unit `frame` of an AAC-LC core with an ADTS header. `None` when it is too long for one.
fn adts_frame(frame: &[u8], rate_index: u8, layout: u8) -> Option<Vec<u8>> {
    let len = frame.len() + 7;
    if len >= 1 << 13 { return None; }
    let mut out = vec![0xff, 0xf1, 0x40 | rate_index << 2 | layout >> 2, layout << 6 | (len >> 11) as u8, (len >> 3) as u8, (len << 5) as u8 | 0x1f, 0xfc];
    out.extend_from_slice(frame);
    Some(out)
}

unsafe extern "C" fn skip_property(_: *mut c_void, _: *mut c_void, _: u32, _: *mut u32) {}
unsafe extern "C" fn skip_packets(_: *mut c_void, _: u32, _: u32, _: *const c_void, _: *mut PacketDescription) {}

/// Whether `frame` carries spectral band replication that its config does not tell of. The
/// converter plays the core of such a stream alone; the system's ADTS parser looks inside.
fn replicated(frame: &[u8], rate_index: u8, layout: u8) -> bool {
    // The parser answers once it has seen a second header and more than a hundred bytes.
    let Some(bytes) = adts_frame(frame, rate_index, layout).map(|one| one.repeat(2 + 512 / one.len())) else { return false };
    let mut stream = ptr::null_mut();
    // SAFETY: The callbacks use no context, and the out slot is writable.
    if unsafe { AudioFileStreamOpen(ptr::null_mut(), skip_property, skip_packets, ADTS_FILE, &mut stream) } != 0 { return false; }
    let mut items = [FormatListItem::default(); 8];
    let mut size = size_of_val(&items) as u32;
    // SAFETY: This is the only owner of the open stream. Parsing reads the bytes during the call,
    // and the property writes at most size bytes.
    let status = unsafe {
        let parsed = AudioFileStreamParseBytes(stream, bytes.len() as u32, bytes.as_ptr().cast(), 0);
        let listed = AudioFileStreamGetProperty(stream, FORMAT_LIST, &mut size, items.as_mut_ptr().cast());
        AudioFileStreamClose(stream);
        if parsed != 0 { parsed } else { listed }
    };
    status == 0 && items[..size as usize / size_of::<FormatListItem>()].iter()
        .any(|item| item.format.id == AudioFormatId::MPEG4AAC_HE as u32 || item.format.id == AudioFormatId::MPEG4AAC_HE_V2 as u32)
}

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
    /// Rate and channels that ADTS headers state: those before any replication.
    core: (u32, u8),
    /// Output frames asked for at a time: at least those of one packet.
    frames: u32,
    adts: bool,
    /// The config of a stream whose first packet may yet show spectral band replication.
    unsettled: Option<[u8; 2]>,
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
        if signals_sbr(config) {
            let cookie = magic_cookie(config)?;
            let unsupported = || VideoFileError::new("invalid or unsupported HE-AAC AudioSpecificConfig");
            let input = he_format(&cookie).ok_or_else(unsupported)?;
            let format = (input.mSampleRate as u32, u8::try_from(input.mChannelsPerFrame).map_err(|_| unsupported())?);
            admit_format(None, format)?;
            // Containers declare the stream with or without the doubled rate and the parametric stereo.
            let mono_core = matches!(input.mFormatID, AudioFormatId::MPEG4AAC_HE_V2) && channels == 1;
            if !(sample_rate == format.0 || sample_rate * 2 == format.0) || !(channels == format.1 || mono_core) {
                return Err(VideoFileError::new("HE-AAC AudioSpecificConfig contradicts its container"));
            }
            return Self::open(input, &cookie, false, close);
        }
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
        let mut decoder = Self::open(input, &cookie, adts, close)?;
        // Replication that a config is silent about ends at 48 kHz: the core has one of the rates
        // from 24 kHz down to 8. An extension after the config would tell of it either way.
        if (6..=11).contains(&index) && layout != 0 && flags & 7 == 0 && !config[2..].starts_with(&[0x56, 0xe5]) {
            decoder.unsettled = Some([first, second]);
        }
        Ok(decoder)
    }

    /// Opens the decoder anew at the full rate if `frame`, the first of its stream, has replication
    /// that the config left out.
    fn settle(&mut self, frame: &[u8]) {
        let Some([first, second]) = self.unsettled.take() else { return };
        let (index, layout) = ((first & 7) << 1 | second >> 7, (second >> 3) & 15);
        if !replicated(frame, index, layout) { return; }
        // Three places up the table is twice the rate. A mono core may have parametric stereo in
        // any later packet, so it is announced too: sync word 0x548 and its flag.
        let mut config = vec![first, second, 0x56, 0xe5, 0x80 | (index - 3) << 3];
        if layout == 1 { config[4] |= 5; config.extend([0x48, 0x80]); }
        let (adts, core) = (self.adts, self.core);
        // Where the system has no full decoding, the core plays on.
        let Ok(full) = Self::new_aac(&config, core.0, core.1, self.close.clone()) else { return };
        *self = full;
        (self.adts, self.core) = (adts, core);
    }

    fn open(input: CAudioStreamBasicDescription, cookie: &[u8], adts: bool, close: CloseRequest) -> Result<Self, VideoFileError> {
        let bytes = input.mChannelsPerFrame * 4;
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
        let format = (input.mSampleRate as u32, input.mChannelsPerFrame as u8);
        let decoder = Self {
            converter, packet: Packet::default(), rate: format.0, channels: format.1, core: format,
            frames: input.mFramesPerPacket.max(1024), adts, unsettled: None, started: false, ended: false, close,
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
                || AAC_RATES.get(index as usize) != Some(&self.core.0)
                || channel_count(layout) != Some(self.core.1)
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
        self.settle(frame);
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
            let mut count = self.frames;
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
            if count > self.frames || output.buffer.mDataByteSize != count * channels * 4 {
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
pub(crate) mod tests {
    use super::*;
    // One access unit from the middle of the 440/660 Hz stereo tone in
    // stream_codec::aac_from_our_own_encoder_decodes, recorded at 48 kHz.
    pub(crate) const TONE: &[u8] = &[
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

    unsafe extern "C" fn supply_pcm(
        _: Converter, count: *mut u32, buffers: *mut BufferList, _: *mut *mut PacketDescription, context: *mut c_void,
    ) -> OSStatus {
        // SAFETY: The context is the stereo PCM left to encode, which outlives the Fill call.
        unsafe {
            let pcm = &mut *context.cast::<&[f32]>();
            let (now, rest) = pcm.split_at((*count as usize * 2).min(pcm.len()));
            *pcm = rest;
            *count = now.len() as u32 / 2;
            (*buffers).buffer = _AudioBuffer { mNumberChannels: 2, mDataByteSize: now.len() as u32 * 4, mData: now.as_ptr().cast_mut().cast() };
        }
        0
    }

    /// Packets of `id` with `rate` and `channels` from the system's encoder: a tone with some of
    /// it above what the core coder keeps.
    pub(crate) fn encode(id: AudioFormatId, rate: u32, channels: u32) -> Vec<Vec<u8>> {
        let pcm: Vec<f32> = (0..48_000).flat_map(|i| {
            let phase = i as f32 * std::f32::consts::TAU / rate as f32;
            [0.3 * (phase * 440.).sin() + 0.1 * (phase * 15_000.).sin(); 2]
        }).collect();
        let input = CAudioStreamBasicDescription {
            mSampleRate: f64::from(rate), mFormatID: AudioFormatId::LinearPCM,
            mFormatFlags: LinearPcmFlags::IS_FLOAT as u32 | LinearPcmFlags::IS_PACKED as u32,
            mBytesPerPacket: 8, mFramesPerPacket: 1, mBytesPerFrame: 8, mChannelsPerFrame: 2, mBitsPerChannel: 32, mReserved: 0,
        };
        let output = CAudioStreamBasicDescription {
            mSampleRate: f64::from(rate), mFormatID: id, mFormatFlags: 0, mBytesPerPacket: 0, mFramesPerPacket: 0,
            mBytesPerFrame: 0, mChannelsPerFrame: channels, mBitsPerChannel: 0, mReserved: 0,
        };
        let mut encoder = ptr::null_mut();
        // SAFETY: Both descriptions are initialized and the out slot is writable.
        assert_eq!(unsafe { AudioConverterNew(&input, &output, &mut encoder) }, 0);
        let (mut left, mut packets) = (&pcm[..], Vec::new());
        while packets.len() < 20 {
            let (mut bytes, mut count, mut description) = (vec![0u8; 8192], 1, PacketDescription::default());
            let mut list = BufferList { count: 1, buffer: _AudioBuffer { mNumberChannels: 2, mDataByteSize: 8192, mData: bytes.as_mut_ptr().cast() } };
            // SAFETY: Fill borrows the PCM synchronously, and there is room for one packet and its description.
            let status = unsafe {
                AudioConverterFillComplexBuffer(encoder, supply_pcm, ptr::from_mut(&mut left).cast(), &mut count, &mut list, &mut description)
            };
            assert_eq!((status, count), (0, 1));
            bytes.truncate(description.bytes as usize);
            packets.push(bytes);
        }
        // SAFETY: This is the only owner.
        unsafe { AudioConverterDispose(encoder); }
        packets
    }

    /// How loud the 440 Hz of [`encode`] is in the first channel.
    fn tone_level(pcm: &[f32], rate: u32, channels: usize) -> f32 {
        let frames = pcm[12_000 * channels..].chunks_exact(channels).take(rate as usize / 10);
        let count = frames.len() as f32;
        let (re, im) = frames.enumerate().fold((0., 0.), |(re, im), (i, frame)| {
            let phase = i as f32 * std::f32::consts::TAU * 440. / rate as f32;
            (re + frame[0] * phase.cos(), im + frame[0] * phase.sin())
        });
        f32::hypot(re, im) * 2. / count
    }

    /// A stream whose config names its AAC-LC core alone, raw and in ADTS, from its first packet
    /// and from one in the middle.
    #[test]
    fn replication_that_only_the_packets_tell_of_is_decoded() {
        use AudioFormatId::{MPEG4AAC as LC, MPEG4AAC_HE as V1, MPEG4AAC_HE_V2 as V2};
        for (id, encoded, core, full) in [
            (V1, (48_000, 2), (24_000, 2), (48_000, 2)), (V1, (44_100, 2), (22_050, 2), (44_100, 2)), (V1, (32_000, 2), (16_000, 2), (32_000, 2)),
            (V2, (48_000, 2), (24_000, 1), (48_000, 2)), (V2, (44_100, 2), (22_050, 1), (44_100, 2)),
            // Parametric stereo may start in any packet of a mono core.
            (V1, (48_000, 1), (24_000, 1), (48_000, 2)),
            (LC, (24_000, 2), (24_000, 2), (24_000, 2)), (LC, (24_000, 1), (24_000, 1), (24_000, 1)), (LC, (22_050, 2), (22_050, 2), (22_050, 2)),
            (LC, (16_000, 1), (16_000, 1), (16_000, 1)), (LC, (48_000, 2), (48_000, 2), (48_000, 2)),
        ] {
            let case = format!("{id:?} {encoded:?}");
            let packets = encode(id, encoded.0, encoded.1);
            let index = AAC_RATES.iter().position(|&rate| rate == core.0).unwrap() as u8;
            let config = [0x10 | index >> 1, index << 7 | core.1 << 3];
            let frames = 1024 * (full.0 / core.0) as usize;
            for packets in [&packets[..], &packets[3..]] {
                for adts in [false, true] {
                    let mut decoder = AudioStreamDecoder::new_aac(if adts { &[] } else { &config }, core.0, core.1, CloseRequest::default()).unwrap();
                    let mut pcm = Vec::new();
                    for _ in 0..2 {
                        pcm.clear();
                        for packet in packets {
                            let framed = adts_frame(packet, index, core.1).unwrap();
                            decoder.push_packet_into(if adts { &framed } else { packet }, 0, &mut pcm).unwrap();
                        }
                        decoder.flush_into(&mut pcm).unwrap();
                        assert_eq!(decoder.output_format(), Some(full), "{case}");
                        assert_eq!(pcm.len(), packets.len() * frames * usize::from(full.1), "{case}");
                        let gain = tone_level(&pcm, full.0, full.1.into());
                        assert!((0.2..0.4).contains(&gain), "{case}: {gain}");
                        decoder.reset().unwrap();
                    }
                }
            }
        }
    }

    #[test]
    fn he_aac_of_both_versions_decodes_at_its_full_rate() {
        let v1: &[&[u8]] = &[&[0x2b, 0x11, 0x88, 0], &[0x13, 0x10, 0x56, 0xe5, 0x98]];
        let v2: &[&[u8]] = &[&[0xeb, 0x09, 0x88, 0], &[0x13, 0x08, 0x56, 0xe5, 0x9d, 0x48, 0x80]];
        for (id, configs, core_channels) in [(AudioFormatId::MPEG4AAC_HE, v1, 2), (AudioFormatId::MPEG4AAC_HE_V2, v2, 1)] {
            let packets = encode(id, 48_000, 2);
            for config in configs {
                for (rate, channels) in [(48_000, 2), (24_000, core_channels)] {
                    let mut decoder = AudioStreamDecoder::new_aac(config, rate, channels, CloseRequest::default()).unwrap();
                    let mut pcm = Vec::new();
                    for packet in &packets { decoder.push_packet_into(packet, 0, &mut pcm).unwrap(); }
                    decoder.flush_into(&mut pcm).unwrap();
                    assert_eq!(decoder.output_format(), Some((48_000, 2)));
                    assert_eq!(pcm.len(), packets.len() * 2048 * 2, "{config:x?}");
                    let gain = tone_level(&pcm, 48_000, 2);
                    assert!((0.2..0.4).contains(&gain), "{config:x?}: {gain}");
                }
                for (rate, channels) in [(44_100, 2), (48_000, 6)] {
                    assert!(AudioStreamDecoder::new_aac(config, rate, channels, CloseRequest::default()).is_err());
                }
            }
        }
        // The extension may say that there is no replication.
        assert!(!signals_sbr(&[0x11, 0x90, 0x56, 0xe5, 0]) && !signals_sbr(&[0x11, 0x90]));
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
