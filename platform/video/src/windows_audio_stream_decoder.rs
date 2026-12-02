//! Raw AAC access units from an MP4, decoded by the Microsoft AAC decoder.

use crate::audio_stream_decoder::admit_format;
use crate::{windows_mft, CloseRequest, VideoFileError};
use crate::windows_encoder::{ensure_media_foundation, hr_err};
use std::sync::OnceLock;
use windows::core::GUID;
use windows::Win32::Media::MediaFoundation::{
    IMFSample, IMFTransform, MFAudioFormat_AAC, MFAudioFormat_Float, MFCreateMediaType,
    MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Audio, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND,
    MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_E_NOTACCEPTING, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_E_TRANSFORM_STREAM_CHANGE, MFT_MESSAGE_COMMAND_DRAIN, MFT_MESSAGE_NOTIFY_END_OF_STREAM,
};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};

// Media Foundation IDs to include in the next Windows bindings regeneration.
const CLSID_CMS_AAC_DEC_MFT: GUID = GUID {
    data1: 0x32d186a7, data2: 0x218f, data3: 0x4c75,
    data4: [0x88, 0x76, 0xdd, 0x77, 0x27, 0x3a, 0x89, 0x99],
};
const MF_MT_USER_DATA: GUID = GUID {
    data1: 0xb6bc765f, data2: 0x4c3b, data3: 0x40a4,
    data4: [0xbd, 0x51, 0x25, 0x35, 0xb6, 0x6f, 0xe0, 0x9d],
};
const MF_MT_AAC_PAYLOAD_TYPE: GUID = GUID {
    data1: 0xbfbabe79, data2: 0x7434, data3: 0x4d1c,
    data4: [0x94, 0xf0, 0x72, 0xa3, 0xb9, 0xe1, 0x71, 0x88],
};
const MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION: GUID = GUID {
    data1: 0x7632f0e6, data2: 0x9538, data3: 0x4d61,
    data4: [0xac, 0xda, 0xea, 0x29, 0xc8, 0xc1, 0x44, 0x56],
};

fn init_thread() -> Result<(), VideoFileError> {
    // A decoder can move to a new worker. Initialize COM once on each calling thread.
    thread_local! { static MF: Result<(), VideoFileError> = ensure_media_foundation(); }
    MF.with(Clone::clone)
}

fn create_transform() -> Result<IMFTransform, VideoFileError> {
    init_thread()?;
    unsafe {
        CoCreateInstance(&CLSID_CMS_AAC_DEC_MFT, None, CLSCTX_INPROC_SERVER, &IMFTransform::IID)
            .and_then(|raw| IMFTransform::from_raw(raw))
    }
    .map_err(|e| hr_err("CoCreateInstance(CLSID_CMSAACDecMFT)", e))
}

/// A worker-owned Media Foundation transform producing interleaved f32 PCM.
pub struct AudioStreamDecoder {
    transform: IMFTransform,
    output: Option<IMFSample>,
    committed: (u32, u8),
    close: CloseRequest,
    format: Option<(u32, u8)>,
    terminal_error: Option<VideoFileError>,
    eos_sent: bool,
}

// One worker exclusively drives the transform and reads its output buffer.
unsafe impl Send for AudioStreamDecoder {}

impl AudioStreamDecoder {
    pub fn decodes_aac() -> bool {
        static AVAILABLE: OnceLock<bool> = OnceLock::new();
        *AVAILABLE.get_or_init(|| create_transform().is_ok())
    }

    pub fn new_aac(config: &[u8], sample_rate: u32, channels: u8, close: CloseRequest) -> Result<Self, VideoFileError> {
        if config.is_empty() {
            return Err(VideoFileError::new("missing AAC AudioSpecificConfig"));
        }
        // HEAACWAVEINFO after WAVEFORMATEX: raw payload, unspecified profile
        // level (0xFE), struct type and reserved words, then AudioSpecificConfig.
        const PREFIX: [u8; 12] = [0, 0, 0xfe, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        if config.len() > u32::MAX as usize - PREFIX.len() {
            return Err(VideoFileError::new("AAC AudioSpecificConfig too large"));
        }
        let user_data = [PREFIX.as_slice(), config].concat();
        let transform = create_transform()?;
        unsafe {
            let input = MFCreateMediaType().map_err(|e| hr_err("MFCreateMediaType(in)", e))?;
            let attrs = input.as_IMFAttributes();
            attrs.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
                .and_then(|()| attrs.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC))
                .map_err(|e| hr_err("set AAC input type", e))?;
            for (key, value) in [
                (&MF_MT_AUDIO_SAMPLES_PER_SECOND, sample_rate),
                (&MF_MT_AUDIO_NUM_CHANNELS, u32::from(channels)),
                (&MF_MT_AUDIO_BITS_PER_SAMPLE, 16),
                (&MF_MT_AAC_PAYLOAD_TYPE, 0),
                (&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0xfe),
            ] {
                attrs.SetUINT32(key, value).map_err(|e| hr_err("set AAC input attribute", e))?;
            }
            attrs.SetBlob(&MF_MT_USER_DATA, &user_data).map_err(|e| hr_err("set AAC user data", e))?;
            transform.SetInputType(0, &input, 0).map_err(|e| hr_err("SetInputType(AAC)", e))?;
        }
        let mut decoder = Self {
            transform, output: None, committed: (0, 0), close,
            format: None, terminal_error: None, eos_sent: false,
        };
        decoder.negotiate_output()?;
        unsafe {
            decoder.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .map_err(|e| hr_err("ProcessMessage(BEGIN_STREAMING)", e))?;
            decoder.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .map_err(|e| hr_err("ProcessMessage(START_OF_STREAM)", e))?;
        }
        Ok(decoder)
    }

    fn negotiate_output(&mut self) -> Result<(), VideoFileError> {
        unsafe {
            let mut index = 0;
            let candidate = loop {
                let candidate = self.transform.GetOutputAvailableType(0, index)
                    .map_err(|e| hr_err("AAC decoder offers no float output type", e))?;
                let subtype = candidate.as_IMFAttributes().GetGUID(&MF_MT_SUBTYPE)
                    .map_err(|e| hr_err("get AAC output subtype", e))?;
                if subtype == MFAudioFormat_Float {
                    break candidate;
                }
                index += 1;
            };
            self.transform.SetOutputType(0, &candidate, 0).map_err(|e| hr_err("SetOutputType(Float)", e))?;
            let attrs = candidate.as_IMFAttributes();
            let rate = attrs.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND).map_err(|e| hr_err("get AAC output rate", e))?;
            let channels = attrs.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS).map_err(|e| hr_err("get AAC output channels", e))?;
            let channels = u8::try_from(channels).map_err(|_| VideoFileError::new(format!(
                "AAC decoder negotiated invalid rate or channels ({rate}, {channels})"
            )))?;
            let info = self.transform.GetOutputStreamInfo(0).map_err(|e| hr_err("GetOutputStreamInfo", e))?;
            self.output = if info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 == 0 {
                let buffer = MFCreateMemoryBuffer(info.cbSize.max(2048 * u32::from(channels) * 4))
                    .map_err(|e| hr_err("MFCreateMemoryBuffer(out)", e))?;
                let sample = MFCreateSample().map_err(|e| hr_err("MFCreateSample(out)", e))?;
                sample.AddBuffer(&buffer).map_err(|e| hr_err("AddBuffer(out)", e))?;
                Some(sample)
            } else {
                None
            };
            self.committed = (rate, channels);
            Ok(())
        }
    }

    pub fn output_format(&self) -> Option<(u32, u8)> {
        self.format
    }

    fn check_open(&self) -> Result<(), VideoFileError> {
        if let Some(error) = &self.terminal_error {
            return Err(error.clone());
        }
        if self.close.is_closed() {
            return Err(VideoFileError::new("AAC decoder closed"));
        }
        init_thread()
    }

    pub fn push_packet_into(&mut self, frame: &[u8], pts_100ns: i64, out: &mut Vec<f32>) -> Result<(), VideoFileError> {
        self.check_open()?;
        if self.eos_sent {
            return Err(VideoFileError::new("AAC packet after end of stream"));
        }
        if !frame.is_empty() {
            let len = u32::try_from(frame.len()).map_err(|_| VideoFileError::new("could not allocate AAC input buffer"))?;
            unsafe {
                let buffer = MFCreateMemoryBuffer(len).map_err(|e| VideoFileError::with_code("could not allocate AAC input buffer", e.0))?;
                let mut data = std::ptr::null_mut();
                buffer.Lock(&mut data, None, None).map_err(|e| VideoFileError::with_code("could not fill AAC input buffer", e.0))?;
                std::ptr::copy_nonoverlapping(frame.as_ptr(), data, frame.len());
                buffer.Unlock().map_err(|e| hr_err("Unlock(in)", e))?;
                buffer.SetCurrentLength(len).map_err(|e| hr_err("SetCurrentLength(in)", e))?;
                let sample = MFCreateSample().map_err(|e| hr_err("MFCreateSample(in)", e))?;
                sample.AddBuffer(&buffer).map_err(|e| hr_err("AddBuffer(in)", e))?;
                sample.SetSampleTime(pts_100ns).map_err(|e| hr_err("SetSampleTime", e))?;
                let mut result = self.transform.ProcessInput(0, &sample, 0);
                if matches!(result, Err(e) if e.0 == MF_E_NOTACCEPTING.0) {
                    self.drain(out)?;
                    result = self.transform.ProcessInput(0, &sample, 0);
                }
                result.map_err(|e| VideoFileError::with_code("AAC decoder refused packet", e.0))?;
            }
        }
        self.drain(out)
    }

    fn drain(&mut self, out: &mut Vec<f32>) -> Result<(), VideoFileError> {
        let mut renegotiations = 0;
        loop {
            if let Some(sample) = &self.output {
                unsafe { sample.GetBufferByIndex(0).and_then(|buffer| buffer.SetCurrentLength(0)) }
                    .map_err(|e| hr_err("reset AAC output buffer", e))?;
            }
            let (hr, _, sample) = unsafe { windows_mft::process_output(&self.transform, self.output.clone()) };
            if hr.0 == MF_E_TRANSFORM_NEED_MORE_INPUT.0 {
                return Ok(());
            }
            if hr.0 == MF_E_TRANSFORM_STREAM_CHANGE.0 {
                renegotiations += 1;
                if renegotiations > 4 {
                    let error = hr_err("IMFTransform::ProcessOutput (type never settles)", hr);
                    self.terminal_error = Some(error.clone());
                    return Err(error);
                }
                self.negotiate_output().inspect_err(|e| self.terminal_error = Some(e.clone()))?;
                continue;
            }
            hr.ok().map_err(|e| hr_err("IMFTransform::ProcessOutput", e))?;
            let sample = sample.ok_or_else(|| VideoFileError::new("AAC decoder returned no output sample"))?;
            self.append(&sample, out)?;
            renegotiations = 0;
        }
    }

    fn append(&mut self, sample: &IMFSample, out: &mut Vec<f32>) -> Result<(), VideoFileError> {
        admit_format(self.format, self.committed).inspect_err(|e| self.terminal_error = Some(e.clone()))?;
        self.format = Some(self.committed);
        unsafe {
            let buffer = sample.ConvertToContiguousBuffer().map_err(|e| hr_err("get decoded AAC buffer", e))?;
            let mut data = std::ptr::null_mut();
            let mut capacity = 0;
            let mut len = 0;
            buffer.Lock(&mut data, Some(&mut capacity), Some(&mut len))
                .map_err(|e| VideoFileError::with_code("could not map decoded AAC buffer", e.0))?;
            let result = if len % (u32::from(self.committed.1) * 4) != 0 {
                Err(VideoFileError::new("partial interleaved frame in decoded AAC buffer"))
            } else if len == 0 {
                Ok(())
            } else if data.is_null() || len > capacity || len as usize > isize::MAX as usize {
                Err(VideoFileError::new("invalid decoded AAC buffer extent"))
            } else {
                let bytes = std::slice::from_raw_parts(data, len as usize);
                out.extend(bytes.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])));
                Ok(())
            };
            buffer.Unlock().map_err(|e| hr_err("Unlock(out)", e))?;
            result
        }
    }

    pub fn flush_into(&mut self, out: &mut Vec<f32>) -> Result<(), VideoFileError> {
        self.check_open()?;
        if !self.eos_sent {
            unsafe {
                self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0)
                    .map_err(|e| VideoFileError::with_code("AAC decoder refused end of stream", e.0))?;
                self.eos_sent = true;
                // End notification succeeded. A failed drain is terminal, so a
                // later call cannot send another notification or accept input.
                self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)
                    .map_err(|e| hr_err("ProcessMessage(COMMAND_DRAIN)", e))
                    .inspect_err(|e| self.terminal_error = Some(e.clone()))?;
            }
        }
        self.drain(out)
    }
}

#[cfg(test)]
#[test]
fn a_recorded_stream_never_changes_its_format() {
    use crate::audio_stream_decoder::{RECORDED_CONFIG, RECORDED_FRAME_0, RECORDED_FRAME_1, RECORDED_FRAME_2};

    let mut decoder = AudioStreamDecoder::new_aac(RECORDED_CONFIG, 48000, 2, CloseRequest::default())
        .expect("open AAC stream decoder");
    let mut pcm = Vec::new();
    let mut first = None;
    for (i, frame) in [Some(RECORDED_FRAME_0), Some(RECORDED_FRAME_1), Some(RECORDED_FRAME_2), None]
        .into_iter().enumerate()
    {
        pcm.clear();
        // Different decoder versions may reject a packet or the drain. PCM already
        // delivered on either outcome must still belong to the first admitted format.
        let _result = match frame {
            Some(frame) => decoder.push_packet_into(frame, i as i64 * 213_333, &mut pcm),
            None => decoder.flush_into(&mut pcm),
        };
        let format = decoder.output_format();
        if first.is_some() {
            assert_eq!(format, first, "the first output format must survive call {i}");
        }
        first = format;
        match format {
            Some((_, channels)) => assert_eq!(pcm.len() % usize::from(channels), 0, "partial frame on call {i}"),
            None => assert!(pcm.is_empty(), "PCM before the first admitted format on call {i}"),
        }
    }
}
