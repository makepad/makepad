//! Decode demuxed AAC packets on a worker thread.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// A request from a decoder's owner to stop waiting for its result.
#[derive(Clone, Default)]
pub struct CloseRequest(Arc<AtomicBool>);

impl CloseRequest {
    pub fn close(&self) {
        self.0.store(true, Ordering::Release);
    }

    pub fn is_closed(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

pub use backend::AudioStreamDecoder;

#[cfg(any(all(target_os = "linux", not(makepad_os)), target_os = "windows", target_os = "macos", test))]
use crate::VideoFileError;

pub(crate) const AAC_RATES: [u32; 13] = [96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350];

/// Whether a stream whose format so far is `previous` may produce PCM in `next`.
#[cfg(any(all(target_os = "linux", not(makepad_os)), target_os = "windows", target_os = "macos", test))]
pub(crate) fn admit_format(previous: Option<(u32, u8)>, next: (u32, u8)) -> Result<(), VideoFileError> {
    if let Some(previous) = previous {
        if previous != next {
            return Err(VideoFileError::new(format!("AAC output format changed from {previous:?} to {next:?}")));
        }
    } else {
        let (rate, channels) = next;
        if !(1..=8).contains(&channels) || !AAC_RATES.contains(&rate) {
            return Err(VideoFileError::new(format!("unsupported AAC output format {next:?}")));
        }
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn a_stream_keeps_its_first_format() {
    let stereo = (48000, 2);
    assert!(admit_format(None, stereo).is_ok(), "first 48 kHz stereo sample must be admitted");
    assert!(admit_format(Some(stereo), stereo).is_ok(), "repeated stereo format must be admitted");
    for next in [(48000, 56), (48000, 1), (96000, 2)] {
        let error = admit_format(Some(stereo), next).expect_err("a change of rate or channels must be refused");
        assert!(error.context.contains("(48000, 2)") && error.context.contains(&format!("{next:?}")),
            "format error must name the first format and {next:?}: {error}");
    }
    for first in [(48000, 56), (48000, 0), (48001, 2)] {
        let error = admit_format(None, first).expect_err("unsupported first format must be refused");
        assert!(error.context.contains(&format!("{first:?}")), "error must name the refused first format {first:?}: {error}");
    }
    for first in [(96000, 2), (48000, 8), (7350, 1)] {
        assert!(admit_format(None, first).is_ok(), "supported first format {first:?} must be admitted");
    }
}

#[cfg(all(target_os = "linux", not(makepad_os)))]
mod backend {
    use super::{admit_format, CloseRequest};
    use crate::linux_decoder::{caps_field, BUS_LOOK_NS};
    use crate::linux_gst_sys::*;
    use crate::VideoFileError;
    use std::ffi::{CStr, CString};
    use std::fmt::Write;
    use std::ptr;

    const ELEMENTS: &[&str] = &["appsrc", "aacparse", "avdec_aac", "audioconvert", "appsink"];

    /// A worker-owned raw AAC decoder. Its output is interleaved f32 PCM.
    pub struct AudioStreamDecoder {
        gst: &'static LibGst,
        pipeline: *mut GstElement,
        src: *mut GstElement,
        sink: *mut GstElement,
        bus: *mut GstBus,
        close: CloseRequest,
        format: Option<(u32, u8)>,
        format_error: Option<VideoFileError>,
        eos_sent: bool,
    }

    // The decoder owns the GStreamer references. Pushing and pulling require exclusive access.
    unsafe impl Send for AudioStreamDecoder {}

    impl AudioStreamDecoder {
        /// Whether all elements used by the AAC pipeline are installed.
        pub fn decodes_aac() -> bool {
            LibGst::get().is_some_and(|gst| ELEMENTS.iter().all(|name| gst.has_element(name)))
        }

        /// AAC frames from an MP4, described by its AudioSpecificConfig and declared format.
        pub fn new_aac(config: &[u8], sample_rate: u32, channels: u8, close: CloseRequest) -> Result<Self, VideoFileError> {
            if config.is_empty() {
                return Err(VideoFileError::new("missing AAC AudioSpecificConfig"));
            }
            let mut launch = String::from(
                "appsrc name=src is-live=true format=time block=false caps=\"audio/mpeg,mpegversion=4,stream-format=raw,codec_data=(buffer)"
            );
            // Only hex digits and the two integer declarations enter the launch description.
            for byte in config {
                write!(launch, "{byte:02x}").unwrap();
            }
            write!(launch, ",rate=(int){sample_rate},channels=(int){channels}\" ! aacparse ! avdec_aac ! audioconvert ! \
                appsink name=sink caps=\"audio/x-raw,format=F32LE,layout=interleaved\" sync=false async=false drop=false").unwrap();
            Self::open(&launch, close)
        }

        fn open(launch: &str, close: CloseRequest) -> Result<Self, VideoFileError> {
            let gst = LibGst::get().ok_or_else(|| VideoFileError::new("GStreamer runtime unavailable"))?;
            let launch = CString::new(launch).map_err(|_| VideoFileError::new("invalid AAC pipeline description"))?;
            unsafe {
                let mut error = ptr::null_mut();
                let pipeline = (gst.gst_parse_launch)(launch.as_ptr(), &mut error);
                if !error.is_null() {
                    let text = CStr::from_ptr((*error).message).to_string_lossy().into_owned();
                    (gst.g_error_free)(error);
                    if !pipeline.is_null() {
                        (gst.gst_object_unref)(pipeline.cast());
                    }
                    return Err(VideoFileError::new(format!("AAC pipeline: {text}")));
                }
                if pipeline.is_null() {
                    return Err(VideoFileError::new("could not create AAC pipeline"));
                }
                let decoder = Self {
                    gst, pipeline,
                    src: (gst.gst_bin_get_by_name)(pipeline, c"src".as_ptr()),
                    sink: (gst.gst_bin_get_by_name)(pipeline, c"sink".as_ptr()),
                    bus: (gst.gst_element_get_bus)(pipeline),
                    close, format: None, format_error: None, eos_sent: false,
                };
                if decoder.src.is_null() || decoder.sink.is_null() || decoder.bus.is_null() {
                    return Err(VideoFileError::new("AAC pipeline lacks its source, sink or bus"));
                }
                if (gst.gst_element_set_state)(pipeline, GST_STATE_PLAYING) == GST_STATE_CHANGE_FAILURE {
                    decoder.check_bus()?;
                    return Err(VideoFileError::new("AAC pipeline refused PLAYING"));
                }
                Ok(decoder)
            }
        }

        /// The stream's rate and channel count, set by its first admitted decoded sample.
        /// The declaration only supplies hints for the source caps. SBR can double the rate
        /// and parametric stereo (PS) can turn a declared mono stream into stereo.
        pub fn output_format(&self) -> Option<(u32, u8)> {
            self.format
        }

        fn check_bus(&self) -> Result<(), VideoFileError> {
            match self.gst.bus_drain(self.bus, false) {
                Some(text) => Err(VideoFileError::new(format!("AAC decoder: {text}"))),
                None => Ok(()),
            }
        }

        fn check_open(&self) -> Result<(), VideoFileError> {
            if let Some(error) = &self.format_error {
                return Err(error.clone());
            }
            if self.close.is_closed() {
                return Err(VideoFileError::new("AAC decoder closed"));
            }
            Ok(())
        }

        /// Push one raw frame and append any PCM already available, at the decoder's output rate.
        pub fn push_packet_into(&mut self, frame: &[u8], pts_100ns: i64, out: &mut Vec<f32>) -> Result<(), VideoFileError> {
            self.check_open()?;
            self.check_bus()?;
            if self.eos_sent {
                return Err(VideoFileError::new("AAC packet after end of stream"));
            }
            if !frame.is_empty() {
                let pts = (pts_100ns.max(0) as u64).checked_mul(100)
                    .ok_or_else(|| VideoFileError::new("AAC timestamp outside GStreamer clock range"))?;
                unsafe {
                    let buffer = (self.gst.gst_buffer_new_allocate)(ptr::null_mut(), frame.len(), ptr::null_mut());
                    if buffer.is_null() {
                        return Err(VideoFileError::new("could not allocate AAC input buffer"));
                    }
                    if (self.gst.gst_buffer_fill)(buffer, 0, frame.as_ptr().cast(), frame.len()) != frame.len() {
                        (self.gst.gst_mini_object_unref)(buffer.cast());
                        return Err(VideoFileError::new("could not fill AAC input buffer"));
                    }
                    let repr = buffer.cast::<GstBufferRepr>();
                    (*repr).pts = pts;
                    (*repr).dts = GST_CLOCK_TIME_NONE;
                    (*repr).duration = GST_CLOCK_TIME_NONE;
                    // appsrc takes the buffer even on refusal.
                    if (self.gst.gst_app_src_push_buffer)(self.src, buffer) != GST_FLOW_OK {
                        self.check_bus()?;
                        return Err(VideoFileError::new("AAC decoder refused packet"));
                    }
                }
            }
            while self.pull_into(0, out)? {}
            self.check_bus()
        }

        /// End input and append all remaining PCM. The owner can close the request between polls.
        /// This ends our wait. A thread blocked inside a library call (including teardown) cannot
        /// be released by checking the request.
        pub fn flush_into(&mut self, out: &mut Vec<f32>) -> Result<(), VideoFileError> {
            self.check_open()?;
            self.check_bus()?;
            if !self.eos_sent {
                if unsafe { (self.gst.gst_app_src_end_of_stream)(self.src) } != GST_FLOW_OK {
                    self.check_bus()?;
                    return Err(VideoFileError::new("AAC decoder refused end of stream"));
                }
                self.eos_sent = true;
            }
            loop {
                let pulled = self.pull_into(BUS_LOOK_NS, out)?;
                self.check_open()?;
                self.check_bus()?;
                if !pulled && unsafe { (self.gst.gst_app_sink_is_eos)(self.sink) } != 0 {
                    return Ok(());
                }
            }
        }

        fn pull_into(&mut self, wait_ns: u64, out: &mut Vec<f32>) -> Result<bool, VideoFileError> {
            unsafe {
                let sample = (self.gst.gst_app_sink_try_pull_sample)(self.sink, wait_ns);
                if sample.is_null() {
                    return Ok(false);
                }
                let result = self.append_sample(sample, out);
                (self.gst.gst_mini_object_unref)(sample.cast());
                result.map(|()| true)
            }
        }

        unsafe fn admitted_sample_format(&self, sample: *mut GstSample) -> Result<(u32, u8), VideoFileError> {
            let caps = (self.gst.gst_sample_get_caps)(sample);
            if caps.is_null() {
                return Err(VideoFileError::new("AAC sample without caps"));
            }
            let text = (self.gst.gst_caps_to_string)(caps);
            if text.is_null() {
                return Err(VideoFileError::new("unreadable AAC sample caps"));
            }
            let caps_text = CStr::from_ptr(text).to_string_lossy();
            let rate = caps_field(&caps_text, "rate").unwrap_or("missing");
            let channels = caps_field(&caps_text, "channels").unwrap_or("missing");
            let format = match (rate.parse::<u32>(), channels.parse::<u8>()) {
                (Ok(rate), Ok(channels)) => Ok((rate, channels)),
                _ => Err(VideoFileError::new(format!("AAC decoder negotiated invalid rate or channels ({rate}, {channels})"))),
            };
            (self.gst.g_free)(text.cast());
            let next = format?;
            admit_format(self.format, next)?;
            Ok(next)
        }

        unsafe fn append_sample(&mut self, sample: *mut GstSample, out: &mut Vec<f32>) -> Result<(), VideoFileError> {
            let (rate, channels) = self.admitted_sample_format(sample)
                .inspect_err(|error| self.format_error = Some(error.clone()))?;
            self.format = Some((rate, channels));
            let buffer = (self.gst.gst_sample_get_buffer)(sample);
            let mut map = GstMapInfo::default();
            if buffer.is_null() || (self.gst.gst_buffer_map)(buffer, &mut map, GST_MAP_READ) == 0 {
                return Err(VideoFileError::new("could not map decoded AAC buffer"));
            }
            let result = if map.size % (usize::from(channels) * 4) != 0 {
                Err(VideoFileError::new("partial interleaved frame in decoded AAC buffer"))
            } else if map.size == 0 {
                Ok(())
            } else if map.data.is_null() || map.size > isize::MAX as usize {
                Err(VideoFileError::new("invalid decoded AAC buffer extent"))
            } else {
                let bytes = std::slice::from_raw_parts(map.data, map.size);
                out.extend(bytes.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])));
                Ok(())
            };
            (self.gst.gst_buffer_unmap)(buffer, &mut map);
            result
        }

        #[cfg(test)]
        fn with_unending_sink(close: CloseRequest) -> Result<Self, VideoFileError> {
            Self::open(
                "appsrc name=src is-live=true ! fakesink async=false sync=false \
                 appsrc is-live=true ! appsink name=sink async=false sync=false", close,
            )
        }
    }

    impl Drop for AudioStreamDecoder {
        fn drop(&mut self) {
            unsafe {
                (self.gst.gst_element_set_state)(self.pipeline, GST_STATE_NULL);
                for object in [self.src, self.sink, self.bus, self.pipeline] {
                    if !object.is_null() {
                        (self.gst.gst_object_unref)(object.cast());
                    }
                }
            }
        }
    }

    #[cfg(test)]
    #[test]
    fn closing_from_another_thread_ends_a_flush_without_sink_eos() {
        let close = CloseRequest::default();
        let mut decoder = AudioStreamDecoder::with_unending_sink(close.clone()).expect("split pipeline");
        let closer = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_nanos(BUS_LOOK_NS));
            close.close();
        });
        let error = decoder.flush_into(&mut Vec::new()).expect_err("flush must observe close");
        closer.join().unwrap();
        assert_eq!(error.context, "AAC decoder closed");
    }

    #[cfg(test)]
    #[test]
    fn an_empty_pcm_sample_with_new_caps_ends_the_stream() {
        assert!(AudioStreamDecoder::decodes_aac(), "AAC coverage requires aacparse and avdec_aac");
        // The sink receives one stereo frame followed by an empty mono buffer.
        let mut decoder = AudioStreamDecoder::open(
            "concat name=sequence ! appsink name=sink sync=false async=false \
             appsrc name=src format=time caps=\"audio/x-raw,format=F32LE,layout=interleaved,rate=48000,channels=2\" ! sequence. \
             fakesrc format=time num-buffers=1 sizetype=empty ! audio/x-raw,format=F32LE,layout=interleaved,rate=48000,channels=1 ! sequence.",
            CloseRequest::default(),
        ).expect("open PCM pipeline");
        let mut stereo = Vec::new();
        decoder.push_packet_into(&[0; 8], 0, &mut stereo).expect("push stereo frame");
        for _ in 0..20 {
            if !stereo.is_empty() || decoder.pull_into(BUS_LOOK_NS, &mut stereo).expect("pull stereo frame") {
                break;
            }
        }

        let mut tail = Vec::new();
        let error = decoder.flush_into(&mut tail).expect_err("empty mono buffer must end the stereo stream");
        assert!(error.context.contains("(48000, 2)") && error.context.contains("(48000, 1)"),
            "format error must name the stereo and mono formats: {error}");
        assert_eq!(decoder.output_format(), Some((48000, 2)), "first format must survive refusal");
        assert_eq!(stereo.len() + tail.len(), 2, "only the stereo frame should be delivered");
        let push = decoder.push_packet_into(&[0; 8], 0, &mut tail).expect_err("push after refusal");
        let flush = decoder.flush_into(&mut tail).expect_err("flush after refusal");
        assert_eq!(push.context, error.context, "push must return the original error");
        assert_eq!(flush.context, error.context, "flush must return the original error");
    }

    #[cfg(test)]
    #[test]
    fn a_recorded_format_change_ends_the_stream() {
        use super::{RECORDED_CONFIG, RECORDED_FRAME_0, RECORDED_FRAME_1, RECORDED_FRAME_2};
        assert!(AudioStreamDecoder::decodes_aac(), "AAC coverage requires aacparse and avdec_aac");
        let mut decoder = AudioStreamDecoder::new_aac(RECORDED_CONFIG, 48000, 2, CloseRequest::default())
            .expect("open AAC stream decoder");
        // Frame 0's PCM into its own vector, as a streaming owner drains each push. The polls
        // bound the wait; if they run out the test goes on, and every assertion still holds.
        let mut a = Vec::new();
        let mut first_error = decoder.push_packet_into(RECORDED_FRAME_0, 0, &mut a).err();
        for _ in 0..20 {
            if first_error.is_some() || !a.is_empty() {
                break;
            }
            if let Err(error) = decoder.pull_into(BUS_LOOK_NS, &mut a) {
                first_error = Some(error);
            }
        }
        let mut b = Vec::new();
        for (i, frame) in [RECORDED_FRAME_1, RECORDED_FRAME_2].into_iter().enumerate() {
            if first_error.is_none() {
                first_error = decoder.push_packet_into(frame, (i as i64 + 1) * 213_333, &mut b).err();
            }
        }
        if first_error.is_none() {
            first_error = decoder.flush_into(&mut b).err();
        }
        let error = first_error.expect("the 56-channel frame must end the stream");
        assert!(error.context.contains("(48000, 2)") && error.context.contains("(48000, 56)"),
            "the error must name the stereo and the 56-channel formats: {error}");
        assert_eq!(decoder.output_format(), Some((48000, 2)), "the stream keeps its first format");
        assert_eq!(a.len() + b.len(), 2048, "only frame 0's stereo PCM (1024 frames x 2) is delivered");
        assert!(decoder.push_packet_into(RECORDED_FRAME_0, 0, &mut b).is_err(), "a push after the refusal fails");
        assert!(decoder.flush_into(&mut b).is_err(), "a flush after the refusal fails");
    }
}

// A recorded stream (found by the lane's decoder fuzzing) declared as AAC LC, 48 kHz stereo,
// with an explicit SBR extension: frame 0 decodes as stereo, frame 2 as 56 channels.
#[cfg(all(test, any(all(target_os = "linux", not(makepad_os)), target_os = "windows", target_os = "macos")))]
pub(crate) const RECORDED_CONFIG: &[u8] = &[
    0x11, 0x90, 0x56, 0xe5, 0x00,
];
#[cfg(all(test, any(all(target_os = "linux", not(makepad_os)), target_os = "windows", target_os = "macos")))]
pub(crate) const RECORDED_FRAME_0: &[u8] = &[
    0xdc, 0x00, 0x4c, 0x61, 0x76, 0x63, 0x36, 0x33, 0x2e, 0x31, 0x2e, 0x31, 0x30, 0x31, 0x00, 0x42, 0x50, 0x1f, 0xff, 0xff, 0xe0, 0x0a, 0x66, 0xbe,
    0x99, 0x83, 0xa2, 0x37, 0xcf, 0xcc, 0xf6, 0xe3, 0x57, 0x77, 0x26, 0x61, 0x22, 0x3c, 0xc8, 0x9f, 0x48, 0x1e, 0x69, 0x26, 0xa9, 0xa5, 0xa5, 0x6e,
    0x9c, 0x27, 0x09, 0xc6, 0x71, 0x9d, 0x68, 0x95, 0x25, 0x9e, 0x58, 0x59, 0xd6, 0x75, 0x9d, 0x80, 0x00, 0x58, 0x58, 0x58, 0x58, 0x58, 0x58, 0x58,
    0x58, 0x58, 0x58, 0x58, 0x58, 0x58, 0x58, 0x58, 0x58, 0x58, 0x58, 0x58, 0x58, 0x58, 0x58, 0x58, 0x58, 0x58, 0x5c, 0xa5, 0xca, 0x59, 0xe5, 0x9e,
    0x59, 0xe5, 0x9e, 0x59, 0xe5, 0x9e, 0x5a, 0x61, 0xbe, 0x9b, 0xc3, 0xa2, 0x37, 0xcf, 0xcc, 0xf6, 0xe3, 0x57, 0x77, 0x26, 0x42, 0x22, 0x3c, 0xc8,
    0x84, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0xc0,
];
#[cfg(all(test, any(all(target_os = "linux", not(makepad_os)), target_os = "windows")))]
pub(crate) const RECORDED_FRAME_1: &[u8] = &[
    0x21, 0x4a, 0x1f, 0x87, 0xe1, 0xf8, 0x50, 0x59, 0x2b, 0xb2, 0xc9, 0x61, 0x76, 0x47, 0xab, 0x29, 0xd3, 0x9f, 0xd7, 0xdb, 0x5c, 0x37, 0xf5, 0x38,
    0xf1, 0xff, 0x1f, 0xaf, 0x5c, 0x6b, 0x8d, 0x5e, 0xbf, 0xa7, 0xfc, 0x7e, 0xbd, 0x71, 0x7d, 0x5e, 0xb5, 0xfc, 0x7f, 0x7f, 0xbf, 0x5a, 0xd7, 0x1a,
    0xd6, 0x83, 0x51, 0x45, 0x12, 0x6e, 0x18, 0x94, 0xd8, 0xa4, 0x43, 0x5c, 0x86, 0x8d, 0xb9, 0xa4, 0xde, 0x58, 0x95, 0x4d, 0xf9, 0xc7, 0x54, 0x90,
    0x88, 0xbd, 0xb5, 0xb8, 0x84, 0x9e, 0x58, 0x16, 0xa1, 0x0f, 0xc1, 0x00, 0xc8, 0x8d, 0xd8, 0xac, 0xbe, 0x5c, 0x50, 0xc3, 0x75, 0x55, 0xa1, 0xbf,
    0x90, 0x46, 0x46, 0x7c, 0x6e, 0xdc, 0x75, 0x2c, 0xef, 0x12, 0x24, 0x0d, 0x78, 0x18, 0x90, 0x30, 0x30, 0x30, 0x30, 0x30, 0x30, 0x30, 0x35, 0x00,
    0xed, 0x83, 0xbe, 0x0e, 0xf8, 0x3b, 0xe3, 0x9f, 0xd7, 0xdb, 0x5c, 0x37, 0xf5, 0x38, 0xf1, 0xff, 0x1f, 0xaf, 0x5c, 0x68, 0x39, 0xff, 0x8f, 0xd7,
    0xae, 0x2c, 0x2b, 0xfb, 0xfd, 0xfa, 0xd6, 0x80, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x70, 0x00, 0x93, 0x21, 0x78, 0xcf, 0xff, 0xff, 0xf0,
    0x00, 0xa0, 0x63, 0x15, 0xf4, 0x22, 0x57, 0x3c, 0xe7, 0xed, 0xfc, 0xfc, 0x65, 0xeb, 0xab, 0xd5, 0x71, 0x57, 0x2d, 0x2d, 0x25, 0xc9, 0x1b, 0xb6,
    0x88, 0x09, 0xdd, 0xdd, 0xdd, 0xc7, 0x84, 0xc1, 0xef, 0xef, 0xef, 0xef, 0xa1, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];
#[cfg(all(test, any(all(target_os = "linux", not(makepad_os)), target_os = "windows")))]
pub(crate) const RECORDED_FRAME_2: &[u8] = &[
    0x8c, 0xc9, 0xf7, 0xf7, 0xf7, 0x1f, 0x1f, 0x19, 0x87, 0xbf, 0xbe, 0x81, 0x93, 0xe3, 0x30, 0x4f, 0xbe, 0x81, 0x93, 0xe3, 0xe0, 0x3b, 0xef, 0xa0,
    0x3f, 0xf1, 0x98, 0x27, 0xde, 0x10, 0x3e, 0x3e, 0x02, 0x7d, 0xf4, 0x07, 0xfe, 0x3e, 0x02, 0x7d, 0xf4, 0x03, 0xfc, 0x66, 0x03, 0xdf, 0xdc, 0x1f,
    0xe3, 0x30, 0x97, 0xd3, 0x04, 0x1f, 0xc7, 0xc2, 0x97, 0xf0, 0xc0, 0x79, 0x06, 0x5f, 0xe1, 0x08, 0xf9, 0x22, 0x90, 0x71, 0x8c, 0x59, 0x20, 0xa7,
    0x2a, 0xa8, 0x06, 0xfa, 0xaf, 0x13, 0x9e, 0x73, 0xf6, 0xfe, 0x7e, 0x32, 0xf5, 0xd5, 0xea, 0xb8, 0xab, 0x96, 0x96, 0x71, 0xc9, 0x24, 0x91, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x1c, 0x00, 0x90, 0x21, 0x18, 0xcf, 0xff, 0xff, 0xf8, 0x00, 0x90, 0xb3, 0xd2, 0xd8, 0x88, 0x2d, 0x5b, 0x9a, 0xdf,
    0xf5, 0xfb, 0xfd, 0xe2, 0xf4, 0xba, 0xbc, 0xb5, 0xe4, 0x9b, 0x8f, 0x69, 0x12, 0x49, 0x10, 0x7e, 0xf3, 0x58, 0xf7, 0x1d, 0xe7, 0xa2, 0x3b, 0xc2,
    0x39, 0xf8, 0xba, 0x7a, 0xcf, 0x46, 0xaf, 0xb2, 0xe9, 0x6e, 0xe8, 0xcb, 0x38, 0x3d, 0xbd, 0x97, 0x1c, 0xb8, 0x66, 0x7d, 0x6e, 0x1b, 0x38, 0xc6,
    0x25, 0xc5, 0xbf, 0xd0, 0x65, 0x0b, 0x6c, 0xf1, 0xee, 0xa7, 0x16, 0x3d, 0xcf, 0x95, 0x20, 0xa1, 0xdb, 0x72, 0xd8, 0x34, 0x05, 0x9a, 0xb7, 0x4d,
    0x08, 0x1d, 0x5b, 0x76, 0x74, 0xb7, 0xcb, 0x3d, 0x99, 0xbe, 0x53, 0x9e, 0x63, 0x76, 0x4d, 0x64, 0xa5, 0x92, 0x59, 0x2b, 0xdc, 0x58, 0x4c, 0x61,
    0x76, 0x63, 0x36, 0x33, 0x2e, 0x31, 0x2e, 0x31, 0x30, 0x31, 0x00, 0x42, 0x50, 0x1f, 0xff, 0xff, 0xe0, 0x0a, 0x66, 0xbe, 0x99, 0x83, 0xa2, 0x37,
    0xcf, 0xcc, 0xf6, 0xe3, 0x57, 0x77, 0x26, 0x42, 0x22, 0x3c, 0xc8, 0x9f, 0x48, 0x1e, 0x69, 0x26, 0xa9, 0xa5, 0xa5, 0x6e, 0x9c, 0x27, 0x09, 0xc6,
    0x71, 0x9d, 0x68, 0x95, 0x25, 0x9e, 0x58, 0x59, 0xd6, 0x75, 0x9d, 0x67, 0x58, 0x58, 0x58, 0x58, 0x58, 0x58, 0x58, 0x58, 0x58, 0x58, 0x58, 0x58,
    0x58, 0x58, 0x58, 0x58, 0x58, 0x58, 0x58, 0x58, 0x58, 0x58, 0x58, 0x58, 0x58, 0x58, 0x5c, 0xa5, 0xca, 0x59, 0xe5, 0x9e, 0x59, 0xe5, 0x9e, 0x59,
    0xe5, 0x9e, 0x5a, 0x61, 0xbe, 0x9b, 0xc3, 0xa2, 0x37, 0xcf, 0xcc, 0xf6, 0xe3, 0x57, 0x77, 0x26, 0x42, 0x22, 0x3c, 0xc8, 0x84, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x01, 0xc0, 0x00, 0xd4, 0x21, 0x4a, 0x6c, 0xfe, 0x1f, 0x87, 0xe1, 0xf8, 0x50, 0x59, 0x2b, 0xb2, 0xc9, 0x61, 0x76, 0x47, 0xab, 0x29,
    0xd3, 0x9f, 0xd7, 0xdb, 0x5c, 0x37, 0xf5, 0x38, 0xf1, 0xff, 0x1f, 0xaf, 0x5c, 0x6b, 0x8d, 0x5e, 0xbf, 0xa7, 0xfc, 0x7e, 0xbd, 0x71, 0x7d, 0x5e,
    0xb5, 0xfc, 0x7f, 0x7f, 0xbf, 0x5a, 0xd7, 0x1a, 0xd6, 0x83, 0x1f, 0xb9, 0x18, 0xd4, 0x51, 0x45, 0x12, 0x6e, 0x18, 0x94, 0xd8, 0xa4, 0x43, 0x5c,
    0x86, 0x8d, 0xb9, 0x31, 0xe4, 0x76, 0xe0, 0x04, 0x4a, 0xe2, 0x4a, 0xf9, 0x12, 0xbe, 0x44, 0xa1, 0xf2, 0xf9, 0x10, 0x50, 0xf9, 0x7c, 0x88, 0x6f,
    0x7f, 0x3f, 0xe7, 0x05, 0xcf, 0xe7, 0xfc, 0xfe, 0x98, 0xa1, 0xfc, 0xff, 0x9f, 0xf3, 0x15, 0x16, 0x00, 0x00, 0xe3, 0x12, 0x15, 0x12, 0x7a, 0xb5,
    0x65, 0x78, 0xe4, 0xb6, 0x45, 0x46, 0x33, 0xf5, 0x46, 0x7e, 0xa8, 0xeb, 0xfe, 0x51, 0x9b, 0xf9, 0x44, 0xd7, 0x3f, 0xe5, 0xfc, 0x8d, 0x6f, 0xe5,
    0xfc, 0x8f, 0x81, 0xfc, 0xbf, 0x97, 0xf2, 0x1a, 0xcf, 0xe5, 0xfc, 0xbf, 0x90, 0xc1, 0x73, 0xd2, 0x75, 0x2c, 0xef, 0x12, 0x24, 0x0d, 0x78, 0x18,
    0x90, 0x30, 0x30, 0x30, 0x30, 0x30, 0x30, 0x30, 0x35, 0x00, 0xed, 0x83, 0xbe, 0x0e, 0xf8, 0x3b, 0xe3, 0x9f, 0xd7, 0xdb, 0x5c, 0x37, 0xf5, 0x38,
    0xf1, 0xff, 0x1f, 0xaf, 0x5c, 0x68, 0x39, 0xff, 0x8f, 0xd7, 0xae, 0x2c, 0x2b, 0xfb, 0xfd, 0xfa, 0xd6, 0x80, 0x00, 0x00, 0x00, 0x00, 0x00, 0xc0,
    0x03, 0x70, 0x00, 0x93, 0x21, 0x78, 0xcf, 0xff, 0xff, 0xf0, 0x00, 0xa0, 0x63, 0x15, 0xf4, 0x22, 0x57, 0x3c, 0xe7, 0xed, 0xfc, 0xfc, 0x65, 0xeb,
    0xab, 0xd5, 0x71, 0x57, 0x2d, 0x2d, 0x25, 0xc9, 0x1b, 0xb6, 0x88, 0x09, 0xdd, 0xdd, 0xdd, 0xc7, 0x84, 0xc1, 0xef, 0xef, 0xef, 0xef, 0xa1, 0xff,
    0x8f, 0x8c, 0xc9, 0xf7, 0xf7, 0xf7, 0x1f, 0x1f, 0x19, 0x87, 0xbf, 0xbe, 0x81, 0x93, 0xe3, 0x30, 0x4f, 0xbe, 0x81, 0x93, 0xe3, 0xe0, 0x3b, 0xef,
    0xa0, 0x3f, 0xf1, 0x98, 0x27, 0xde, 0x10, 0x3e, 0x3e, 0x02, 0x7d, 0xf4, 0x07, 0xfe, 0x3e, 0x02, 0x7d, 0xf4, 0x03, 0xfc, 0x66, 0x03, 0xdf, 0xdc,
    0x1f, 0xe3, 0x30, 0x97, 0xd3, 0x04, 0x1f, 0xc7, 0xc2, 0x97, 0xf0, 0xc0, 0x79, 0x06, 0x5f, 0xe1, 0x08, 0xf9, 0x22, 0x90, 0x71, 0x8c, 0x59, 0x20,
    0xa7, 0x2a, 0xa8, 0x06, 0xfa, 0xaf, 0x13, 0x9e, 0x73, 0xf6, 0xfe, 0x7e, 0x32, 0xf5, 0xd5, 0xea, 0xb8, 0xab, 0x96, 0x96, 0x71, 0xc9, 0x24, 0x91,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1c, 0x00, 0x90, 0x21, 0x18, 0xcf, 0xff, 0xff, 0xf8, 0x00, 0x90, 0xb3, 0xd2, 0xd8, 0x88, 0x2d, 0x5b, 0x9a,
    0xdf, 0xf5, 0xfb, 0xfd, 0xe2, 0xf4, 0xba, 0xbc, 0xb5, 0xe4, 0x9b, 0x8f, 0x69, 0x12, 0x49, 0x10, 0x7e, 0xf3, 0x58, 0xf7, 0x1d, 0xe7, 0xa2, 0xaf,
    0xb2, 0xe9, 0x6e, 0xe8, 0xcb, 0x38, 0x3d, 0xbd, 0x97, 0x1c, 0xb8, 0x66, 0x7d, 0x6e, 0x1b, 0x38, 0xc6, 0x25, 0xc5, 0xbf, 0xd0, 0x65, 0x0b, 0x6c,
    0xf1, 0xee, 0xa7, 0x16, 0x3d, 0xcf, 0x95, 0x20, 0xa1, 0xdb, 0x72, 0xd8, 0x34, 0x05, 0x9a, 0xb7, 0x4d, 0x08, 0x1d, 0x5b, 0x76, 0x74, 0xb7, 0xcb,
    0x3d, 0x99, 0xbe, 0x53, 0x9e, 0x63, 0x76, 0x4d, 0x64, 0xa5, 0x92, 0x59, 0x2b, 0xdc, 0x58, 0xc0, 0x7c, 0x04, 0x4f, 0x80, 0x47, 0x4a, 0x40, 0x71,
    0xab, 0x73, 0x5b, 0xfe, 0xbf, 0x7f, 0xbc, 0x5e, 0x93, 0x71, 0xed, 0x22, 0x49, 0x22, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x07,
];

#[cfg(target_os = "windows")]
use crate::windows_audio_stream_decoder as backend;

#[cfg(target_os = "macos")]
use crate::apple_audio_stream_decoder as backend;

#[cfg(not(any(all(target_os = "linux", not(makepad_os)), target_os = "windows", target_os = "macos")))]
mod backend {
    use super::CloseRequest;
    use crate::VideoFileError;

    /// Raw AAC stream decoding is unavailable on this platform.
    pub struct AudioStreamDecoder {
        _private: (),
    }

    const UNAVAILABLE: &str = "AAC stream decoder unavailable on this platform";

    impl AudioStreamDecoder {
        pub fn decodes_aac() -> bool { false }

        pub fn new_aac(_config: &[u8], _sample_rate: u32, _channels: u8, _close: CloseRequest) -> Result<Self, VideoFileError> {
            Err(VideoFileError::new(UNAVAILABLE))
        }

        pub fn output_format(&self) -> Option<(u32, u8)> { None }

        pub fn push_packet_into(&mut self, _frame: &[u8], _pts_100ns: i64, _out: &mut Vec<f32>) -> Result<(), VideoFileError> {
            Err(VideoFileError::new(UNAVAILABLE))
        }

        pub fn flush_into(&mut self, _out: &mut Vec<f32>) -> Result<(), VideoFileError> {
            Err(VideoFileError::new(UNAVAILABLE))
        }
    }
}
