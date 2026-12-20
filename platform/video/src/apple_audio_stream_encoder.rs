//! AAC-LC encoding through the worker's AudioToolbox converter.

use crate::apple_audio_stream_decoder::{
    AudioConverterDispose, AudioConverterFillComplexBuffer, AudioConverterNew, AudioConverterSetProperty,
    BufferList, Converter, PacketDescription, NEED_INPUT,
};
use crate::VideoFileError;
use makepad_apple_sys::{AudioFormatId, CAudioStreamBasicDescription, LinearPcmFlags, OSStatus, _AudioBuffer};
use std::{ffi::c_void, ptr};

#[link(name = "AudioToolbox", kind = "framework")]
extern "C" {
    fn AudioConverterGetProperty(converter: Converter, property: u32, size: *mut u32, data: *mut c_void) -> OSStatus;
}

struct Input<'a> {
    remaining: &'a [f32],
    retained: &'a mut Vec<f32>,
    channels: usize,
    eof: bool,
}

unsafe extern "C" fn supply(
    _: Converter, count: *mut u32, buffers: *mut BufferList, descriptions: *mut *mut PacketDescription, context: *mut c_void,
) -> OSStatus {
    // SAFETY: Fill supplies one writable interleaved buffer and packet count.
    // Its synchronous callback may retain PCM until it calls us again. Only
    // this callback mutates retained, which outlives the converter.
    unsafe {
        let input = &mut *context.cast::<Input<'_>>();
        let frames = (*count as usize).min(input.remaining.len() / input.channels).min(1024);
        *count = frames as u32;
        if !descriptions.is_null() { *descriptions = ptr::null_mut(); }
        if frames == 0 {
            (*buffers).buffer.mDataByteSize = 0;
            return if input.eof { 0 } else { NEED_INPUT };
        }
        let (pcm, rest) = input.remaining.split_at(frames * input.channels);
        input.remaining = rest;
        input.retained.clear();
        input.retained.extend_from_slice(pcm);
        *buffers = BufferList {
            count: 1,
            buffer: _AudioBuffer {
                mNumberChannels: input.channels as u32,
                mDataByteSize: std::mem::size_of_val(pcm) as u32,
                mData: input.retained.as_mut_ptr().cast(),
            },
        };
        0
    }
}

pub(super) struct Encoder {
    converter: Converter,
    channels: u32,
    retained: Vec<f32>,
    output: Vec<u8>,
}

// SAFETY: the converter has one owner. The callbacks never outlive Fill,
// and moving the encoder preserves the retained PCM allocation.
unsafe impl Send for Encoder {}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: the converter is exclusively owned and both buffers are live.
        unsafe { AudioConverterDispose(self.converter); }
    }
}

impl Encoder {
    pub fn new(rate: u32, channels: u32, bitrate: u32) -> Result<Self, VideoFileError> {
        let bytes = channels * 4;
        let pcm = CAudioStreamBasicDescription {
            mSampleRate: f64::from(rate), mFormatID: AudioFormatId::LinearPCM,
            mFormatFlags: LinearPcmFlags::IS_FLOAT as u32 | LinearPcmFlags::IS_PACKED as u32,
            mBytesPerPacket: bytes, mFramesPerPacket: 1, mBytesPerFrame: bytes,
            mChannelsPerFrame: channels, mBitsPerChannel: 32, mReserved: 0,
        };
        let aac = CAudioStreamBasicDescription {
            mSampleRate: f64::from(rate), mFormatID: AudioFormatId::MPEG4AAC, mFormatFlags: 2,
            mBytesPerPacket: 0, mFramesPerPacket: 1024, mBytesPerFrame: 0,
            mChannelsPerFrame: channels, mBitsPerChannel: 0, mReserved: 0,
        };
        let mut converter = ptr::null_mut();
        // SAFETY: both descriptors and the output slot live through New.
        let status = unsafe { AudioConverterNew(&pcm, &aac, &mut converter) };
        if status != 0 || converter.is_null() {
            return Err(VideoFileError::with_code("AudioConverterNew(AAC encoder)", status));
        }
        let mut this = Self {
            converter, channels, retained: Vec::with_capacity(1024 * channels as usize), output: Vec::new(),
        };
        let mut size = std::mem::size_of::<u32>() as u32;
        // SAFETY: the bitrate property copies one UInt32 from a live value.
        let status = unsafe {
            AudioConverterSetProperty(converter, u32::from_be_bytes(*b"brat"), size, ptr::from_ref(&bitrate).cast())
        };
        if status != 0 { return Err(VideoFileError::with_code("AAC encoder bitrate", status)); }
        let mut maximum = 0u32;
        // SAFETY: MaximumOutputPacketSize returns a single UInt32.
        let status = unsafe {
            AudioConverterGetProperty(converter, u32::from_be_bytes(*b"xops"), &mut size, ptr::from_mut(&mut maximum).cast())
        };
        if status != 0 || maximum == 0 || size != 4 {
            return Err(VideoFileError::with_code("AAC encoder packet size", status));
        }
        this.output.resize(maximum as usize, 0);
        Ok(this)
    }

    pub fn fill(&mut self, pcm: Option<&[f32]>) -> Result<Vec<Vec<u8>>, VideoFileError> {
        let mut input = Input {
            remaining: pcm.unwrap_or_default(), retained: &mut self.retained,
            channels: self.channels as usize, eof: pcm.is_none(),
        };
        let mut packets = Vec::new();
        loop {
            let mut count = 1;
            let mut description = PacketDescription::default();
            let mut output = BufferList {
                count: 1,
                buffer: _AudioBuffer {
                    mNumberChannels: self.channels, mDataByteSize: self.output.len() as u32,
                    mData: self.output.as_mut_ptr().cast(),
                },
            };
            // SAFETY: Fill borrows input until it returns, and has room for
            // one maximum-size raw packet and one variable-packet descriptor.
            let status = unsafe {
                AudioConverterFillComplexBuffer(self.converter, supply, ptr::from_mut(&mut input).cast(),
                    &mut count, &mut output, &mut description)
            };
            if status != 0 && status != NEED_INPUT {
                return Err(VideoFileError::with_code("AudioConverterFillComplexBuffer(AAC encode)", status));
            }
            if count == 0 {
                if !input.remaining.is_empty() { return Err(VideoFileError::new("AAC encoder stalled")); }
                break;
            }
            let len = description.bytes as usize;
            if count != 1 || description.offset != 0 || len == 0 || len > self.output.len() || len > output.buffer.mDataByteSize as usize {
                return Err(VideoFileError::new("invalid AudioToolbox AAC packet"));
            }
            packets.push(self.output[..len].to_vec());
            if input.remaining.is_empty() && !input.eof { break; }
        }
        Ok(packets)
    }
}
