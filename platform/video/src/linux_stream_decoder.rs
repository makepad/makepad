//! Linux stream DECODE arm of [`crate::VideoStreamDecoder`]: GStreamer through
//! the same dlopen table as the file arm (`linux_gst_sys`). Annex-B access
//! units go into an `appsrc`, `decodebin` picks the installed decoder (a VA
//! one where present, else libav), and tight NV12 comes out of an `appsink`.
//!
//! Push and pull are decoupled inside GStreamer, so a pushed unit's frame can
//! come out with a later push: `push_packet` returns what is ready by then
//! (a decoder with frame threads holds a few frames: tens of milliseconds of
//! latency, fine for a camera view; not for a sub-frame realtime stream).
//! The low-latency decoder waits briefly in each push. Later pictures can be polled.
//! A flush ends the stream, so a decoder that reorders gives up every picture; the next
//! access unit opens a new pipeline and has to be a key picture.
//! Planes are read where the buffer's layout puts them and repacked tight.

use crate::annex_b::without_end_nals;
use crate::linux_decoder::{caps_field, colorimetry_to_color, sample_nv12_into, BUS_LOOK_NS};
use crate::linux_gst_sys::*;
use crate::mp4_first_frame::FirstAccessUnit;
use crate::stream_decoder::{DecodedFrame, PictureBuffers, StreamVideoCodec};
use crate::{CloseRequest, VideoColor, VideoFileError};
use std::ffi::c_void;
#[cfg(test)]
use std::ffi::CString;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Stream,
    Live,
    File,
}

pub(crate) struct LinuxStreamDecoder {
    io: AppPipeline,
    element: String,
    mode: Mode,
    codec: PacketCodec,
    fallback: &'static [&'static str],
    restarted: bool,
    input_ended: bool,
    eos_sent: bool,
    /// Input went into this pipeline, so ending it has pictures to give up.
    fed: bool,
    /// A picture came out of this pipeline.
    pictured: bool,
    /// How long a push waits for a picture when none is out yet (0: it doesn't).
    wait_ns: u64,
    buffers: PictureBuffers,
}

/// How long a low-latency decoder's push waits for its picture: decoding takes about a
/// millisecond. A busy decoder can deliver the picture later through `ready_into`.
/// A pipeline's first picture waits up to [`CODEC_STALL`] instead (see `submit`).
const PICTURE_WAIT_NS: u64 = 20_000_000;

/// Whether the decoder can start from `annex_b`: it carries an H.264 IDR or an HEVC IRAP
/// picture. Other codecs are not inspected.
fn starts_decoding(codec: PacketCodec, annex_b: &[u8]) -> bool {
    use crate::annex_b::{hevc_nal_unit_type, nal_unit_type, split_annex_b, NAL_TYPE_IDR};
    match codec {
        PacketCodec::Stream(StreamVideoCodec::H264) => split_annex_b(annex_b).iter().any(|nal| nal_unit_type(nal) == NAL_TYPE_IDR),
        PacketCodec::Stream(StreamVideoCodec::Hevc) => split_annex_b(annex_b).iter().any(|nal| (16..=23).contains(&hevc_nal_unit_type(nal))),
        _ => false,
    }
}

const GST_RUNTIME_MISSING: &str =
    "GStreamer runtime not found (install gstreamer1.0-plugins-base, -plugins-good, -plugins-bad and -libav)";

impl LinuxStreamDecoder {
    fn input(codec: StreamVideoCodec) -> (&'static str, &'static str) {
        match codec {
            StreamVideoCodec::H264 => ("video/x-h264,stream-format=byte-stream,alignment=au", "h264parse"),
            StreamVideoCodec::Hevc => ("video/x-h265,stream-format=byte-stream,alignment=au", "h265parse"),
            StreamVideoCodec::Vp9 => ("video/x-vp9", "vp9parse"),
            StreamVideoCodec::Av1 => ("video/x-av1,stream-format=obu-stream,alignment=tu", "av1parse"),
        }
    }

    pub(crate) fn live_elements(codec: StreamVideoCodec) -> &'static [&'static str] {
        match codec {
            // Measured on a Linux node with an NVIDIA GPU (GStreamer 1.28, 1080p and 1440p, 30 fps):
            // nvh264dec held each picture about 53 ms (p95 54 ms) where avdec_h264 took 2-4 ms (p95
            // 7-8 ms), so H.264 decodes in software first. nvh265dec with no display delay beat
            // avdec_h265 (p95 1.7 against 6.3 ms at 1080p, 4.4 against 10.1 ms at 1440p), so H.265
            // decodes in hardware first.
            StreamVideoCodec::H264 => &["avdec_h264", "nvh264dec max-display-delay=0", "nvh264dec", "vah264dec", "vulkanh264dec ! vulkandownload"],
            StreamVideoCodec::Hevc => &["nvh265dec max-display-delay=0", "nvh265dec", "vah265dec", "vulkanh265dec ! vulkandownload", "avdec_h265"],
            StreamVideoCodec::Vp9 | StreamVideoCodec::Av1 => Self::file_elements(codec),
        }
    }

    fn has_element(gst: &LibGst, entry: &str) -> bool {
        entry.split('!').all(|part| part.split_ascii_whitespace().next().is_some_and(|name| gst.has_element(name)))
    }

    pub fn decodes(codec: StreamVideoCodec) -> bool {
        Self::decodes_file(codec) && LibGst::get().is_some_and(|gst| {
            // decodebin can only autoplug ranked factories. Parsers can change
            // alignment (e.g. AV1 temporal units to frames) before negotiation.
            let media_type = Self::input(codec).0.split(',').next().unwrap();
            gst.has_element("decodebin") && gst.best_decoder(media_type).is_some()
        })
    }

    pub fn decodes_hardware(codec: StreamVideoCodec) -> bool {
        Self::decodes(codec) && LibGst::get().is_some_and(|gst| {
            let media_type = Self::input(codec).0.split(',').next().unwrap();
            gst.best_decoder(media_type).is_some_and(|(_, hardware)| hardware)
        })
    }

    pub fn new(codec: StreamVideoCodec) -> Result<Self, VideoFileError> {
        if !Self::decodes(codec) {
            return Err(VideoFileError::new(format!("no GStreamer pipeline for {codec:?}")));
        }
        Self::with_decoder(codec, "decodebin", Mode::Stream)
    }

    pub fn new_vp8() -> Result<Self, VideoFileError> {
        Self::with_decoder(PacketCodec::Vp8, "vp8dec", Mode::Live)
    }

    pub(crate) fn file_elements(codec: StreamVideoCodec) -> &'static [&'static str] {
        match codec {
            StreamVideoCodec::H264 => &["avdec_h264", "nvh264dec", "vah264dec", "vulkanh264dec ! vulkandownload"],
            StreamVideoCodec::Hevc => &["nvh265dec", "vah265dec", "vulkanh265dec ! vulkandownload", "avdec_h265"],
            StreamVideoCodec::Vp9 => &["nvvp9dec", "vavp9dec", "vp9dec", "avdec_vp9"],
            StreamVideoCodec::Av1 => &["nvav1dec", "vaav1dec", "vulkanav1dec ! vulkandownload", "dav1ddec", "av1dec", "avdec_av1"],
        }
    }

    pub fn new_file(codec: StreamVideoCodec) -> Result<Self, VideoFileError> {
        Self::from_elements(codec, Self::file_elements(codec), Mode::File)
    }

    pub fn decodes_file(codec: StreamVideoCodec) -> bool {
        use std::sync::OnceLock;
        static H264: OnceLock<bool> = OnceLock::new();
        static HEVC: OnceLock<bool> = OnceLock::new();
        static VP9: OnceLock<bool> = OnceLock::new();
        static AV1: OnceLock<bool> = OnceLock::new();
        let cached = match codec {
            StreamVideoCodec::H264 => &H264,
            StreamVideoCodec::Hevc => &HEVC,
            StreamVideoCodec::Vp9 => &VP9,
            StreamVideoCodec::Av1 => &AV1,
        };
        *cached.get_or_init(|| LibGst::get().is_some_and(|gst|
            ["appsrc", Self::input(codec).1, "videoconvert", "appsink"].iter().all(|name| gst.has_element(name)) &&
            Self::file_elements(codec).iter().any(|entry| Self::has_element(gst, entry))))
    }

    pub fn new_low_latency(codec: StreamVideoCodec) -> Result<Self, VideoFileError> {
        Self::from_elements(codec, Self::live_elements(codec), Mode::Live)
    }

    fn from_elements(codec: impl Into<PacketCodec>, elements: &'static [&'static str], mode: Mode) -> Result<Self, VideoFileError> {
        let codec = codec.into();
        let gst = LibGst::get().ok_or_else(|| VideoFileError::new(GST_RUNTIME_MISSING))?;
        let mut errors = Vec::new();
        for (i, &entry) in elements.iter().enumerate() {
            if !Self::has_element(gst, entry) {
                errors.push(format!("{entry}: missing GStreamer element"));
                continue;
            }
            match Self::with_decoder(codec, entry, mode) {
                Ok(mut decoder) => {
                    decoder.fallback = &elements[i + 1..];
                    return Ok(decoder);
                }
                Err(error) => {
                    eprintln!("decoder {entry} failed to open: {error}");
                    errors.push(format!("{entry}: {error}"));
                }
            }
        }
        let kind = if mode == Mode::Live { "live" } else { "file" };
        Err(VideoFileError::new(format!("no {kind} {codec:?} decoder opened: {}", errors.join("; "))))
    }

    pub(crate) fn new_low_latency_engine(codec: StreamVideoCodec, element: &str) -> Result<Self, VideoFileError> {
        let entry = Self::live_elements(codec).iter().copied().find(|&entry| entry == element)
            .ok_or_else(|| VideoFileError::new(format!("unknown live {codec:?} decoder entry: {element}")))?;
        Self::new_low_latency_with(codec, entry)
    }

    fn new_low_latency_with(codec: StreamVideoCodec, decoder: &'static str) -> Result<Self, VideoFileError> {
        let gst = LibGst::get().ok_or_else(|| VideoFileError::new(GST_RUNTIME_MISSING))?;
        if !Self::has_element(gst, decoder) {
            let codec_name = match codec {
                StreamVideoCodec::H264 => "H.264",
                StreamVideoCodec::Hevc => "HEVC",
                StreamVideoCodec::Vp9 => "VP9",
                StreamVideoCodec::Av1 => "AV1",
            };
            return Err(VideoFileError::new(format!(
                "low-latency {codec_name} decode requires GStreamer's {decoder} element (install gstreamer1.0-libav)"
            )));
        }
        Self::with_decoder(codec, decoder, Mode::Live)
    }

    pub fn name(&self) -> String {
        self.element.to_owned()
    }

    pub fn hardware(&self) -> Option<bool> {
        // SAFETY: the decoder owns the pipeline throughout this walk. The
        // iterator holds each element through the factory metadata lookup.
        unsafe {
            self.io.gst.find_element(self.io.pipeline, |e| self.io.gst.video_hardware((self.io.gst.gst_element_get_factory)(e)))
        }
    }

    /// A stream decoder through the `decoder` element (`decodebin`: the one it plugs).
    fn with_decoder(codec: impl Into<PacketCodec>, decoder: &str, mode: Mode) -> Result<Self, VideoFileError> {
        let gst = LibGst::get().ok_or_else(|| VideoFileError::new(GST_RUNTIME_MISSING))?;
        let codec = codec.into();
        let (caps, parse) = match codec {
            PacketCodec::Vp8 => ("video/x-vp8", String::new()),
            PacketCodec::Stream(codec) => {
                let (caps, parser) = Self::input(codec);
                (caps, format!("{parser} !"))
            }
        };
        // A live opener must reach PLAYING before it receives its first access unit.
        let sink_state = if mode == Mode::Live { "async=false" } else { "" };
        // Inter-frame parallelism delays the first picture and can create
        // a full CPU's worth of frame workers for each live stream.
        let decode = if mode == Mode::Live && decoder == "avdec_h264" {
            "avdec_h264 thread-type=slice"
        } else {
            decoder
        };
        // Packet clients must receive every frame, even when decode runs
        // ahead of a busy consumer. Only low-latency preview may shed frames.
        let drop = mode == Mode::Live;
        let launch = format!(
            "appsrc name=src is-live=true format=time block=false max-bytes=8000000 caps=\"{caps}\" ! {parse} \
             {decode} ! videoconvert ! video/x-raw,format=NV12 ! appsink name=sink sync=false wait-on-eos=false {sink_state} max-buffers=4 drop={drop}"
        );
        Self::open(gst, codec, decoder, mode, &launch)
    }

    fn open(gst: &'static LibGst, codec: impl Into<PacketCodec>, decoder: &str, mode: Mode, launch: &str) -> Result<Self, VideoFileError> {
        let io = AppPipeline::open(gst, launch, mode == Mode::Live)?;
        Ok(Self {
            io, element: decoder.to_owned(), mode, codec: codec.into(), fallback: &[],
            restarted: false, input_ended: false, eos_sent: false, fed: false, pictured: false,
            wait_ns: if mode == Mode::Live { PICTURE_WAIT_NS } else { 0 },
            buffers: PictureBuffers::default(),
        })
    }

    pub fn push_packet_into(&mut self, annex_b: &[u8], pts_100ns: i64, out: &mut Vec<DecodedFrame>) -> Result<(), VideoFileError> {
        if self.input_ended {
            return Err(VideoFileError::new("video decoder input ended"));
        }
        self.submit(annex_b, pts_100ns, out)
    }

    fn submit(&mut self, annex_b: &[u8], pts_100ns: i64, out: &mut Vec<DecodedFrame>) -> Result<(), VideoFileError> {
        // h264parse dies on an end NAL with bytes after it (`without_end_nals`); none reach it.
        let rewritten = match self.codec {
            PacketCodec::Stream(StreamVideoCodec::H264) => without_end_nals(annex_b),
            _ => None,
        };
        let annex_b = rewritten.as_deref().unwrap_or(annex_b);
        if annex_b.is_empty() {
            if self.mode == Mode::File { return Ok(()); }
            return self.drain_into(0, out);
        }
        let pts_ns = (pts_100ns.max(0) as u64).checked_mul(100)
            .ok_or_else(|| VideoFileError::new("video timestamp exceeds the decoder clock"))?;
        // A drained pipeline takes no more input.
        if self.eos_sent {
            self.reopen()?;
        }
        unsafe {
            if let Some(text) = self.io.gst.bus_drain(self.io.bus, false) {
                return self.stream_refused(VideoFileError::new(format!("stream decoder: {text}")));
            }
            let buffer = (self.io.gst.gst_buffer_new_allocate)(std::ptr::null_mut(), annex_b.len(), std::ptr::null_mut());
            if buffer.is_null() {
                return Err(VideoFileError::new("gst_buffer_new_allocate failed"));
            }
            (self.io.gst.gst_buffer_fill)(buffer, 0, annex_b.as_ptr() as *const c_void, annex_b.len());
            let repr = buffer as *mut GstBufferRepr;
            (*repr).pts = pts_ns;
            (*repr).dts = GST_CLOCK_TIME_NONE;
            (*repr).duration = GST_CLOCK_TIME_NONE;
            // push_buffer takes ownership either way.
            if (self.io.gst.gst_app_src_push_buffer)(self.io.appsrc, buffer) != GST_FLOW_OK {
                return self.stream_refused(VideoFileError::new("stream decoder refused the packet"));
            }
        }
        self.fed = true;
        if self.mode == Mode::File {
            // Output is pulled separately so a slow consumer controls back-pressure.
            return Ok(());
        }
        let start = out.len();
        self.drain_into(0, out)?;
        if self.wait_ns > 0 {
            // Wait for this push's own picture, not just any: one that missed an earlier push's
            // wait (a slow first picture after a rebuild) is ready now, and returning with only
            // it would leave every later picture one push late.
            let own = |frames: &[DecodedFrame]| frames.iter().any(|f| f.pts_100ns == pts_100ns.max(0));
            // Until a live pipeline's first picture is out (after an open, a reopen or a
            // fallback), a key picture may take as long as a stalled codec: a slow first IDR (4K)
            // missing the short wait would show only with the next push, and a still screen sends
            // none. The bus is read between looks, so a decoder that refuses it hands over at once.
            let first = self.mode == Mode::Live && !self.pictured && starts_decoding(self.codec, annex_b);
            let wait = if first { CODEC_STALL } else { Duration::from_nanos(self.wait_ns) };
            let deadline = std::time::Instant::now() + wait;
            while !own(&out[start..]) {
                let left = deadline.saturating_duration_since(std::time::Instant::now()).as_nanos() as u64;
                if left == 0 {
                    break;
                }
                let before = out.len();
                self.drain_into(left.min(BUS_LOOK_NS), out)?;
                if out.len() > before {
                    continue;
                }
                if !first {
                    break;
                }
                if let Some(text) = self.io.gst.bus_drain(self.io.bus, false) {
                    return self.stream_refused(VideoFileError::new(format!("stream decoder: {text}")));
                }
            }
        }
        Ok(())
    }

    pub fn ready_into(&mut self, out: &mut Vec<DecodedFrame>) -> Result<(), VideoFileError> {
        if let Some(text) = self.io.gst.bus_drain(self.io.bus, false) {
            return self.stream_refused(VideoFileError::new(format!("stream decoder: {text}")));
        }
        self.drain_into(0, out)
    }

    pub fn take_restart(&mut self) -> bool {
        std::mem::take(&mut self.restarted)
    }

    fn level_empty(&self) -> bool {
        unsafe { (self.io.gst.gst_app_src_get_current_level_bytes)(self.io.appsrc) == 0 }
    }

    pub fn wants_input(&self) -> bool {
        !self.input_ended && self.level_empty()
    }

    fn send_eos(&mut self) -> Result<(), VideoFileError> {
        if !self.eos_sent {
            if unsafe { (self.io.gst.gst_app_src_end_of_stream)(self.io.appsrc) } != GST_FLOW_OK {
                return Err(VideoFileError::new("video decoder refused end of stream"));
            }
            self.eos_sent = true;
        }
        Ok(())
    }

    pub fn end_input(&mut self) -> Result<(), VideoFileError> {
        if self.mode != Mode::File {
            return Err(VideoFileError::new("end_input requires a file decoder"));
        }
        self.input_ended = true;
        self.send_eos()
    }

    pub fn finished(&self) -> bool {
        self.eos_sent && unsafe { (self.io.gst.gst_app_sink_is_eos)(self.io.appsink) != 0 }
    }

    fn stream_refused(&mut self, error: VideoFileError) -> Result<(), VideoFileError> {
        if self.fallback.is_empty() {
            return Err(error);
        }
        eprintln!("decoder {} refused the stream ({error}); trying the next", self.element);
        let remaining = std::mem::take(&mut self.fallback);
        let mut next = Self::from_elements(self.codec, remaining, self.mode)?;
        next.buffers = std::mem::take(&mut self.buffers);
        next.restarted = true;
        *self = next;
        Ok(())
    }

    /// Frames ready now; `wait_ns` bounds the wait for the first one.
    fn drain_into(&mut self, wait_ns: u64, out: &mut Vec<DecodedFrame>) -> Result<(), VideoFileError> {
        let mut wait = wait_ns;
        let start = out.len();
        loop {
            let sample = unsafe { (self.io.gst.gst_app_sink_try_pull_sample)(self.io.appsink, wait) };
            if sample.is_null() { break; }
            wait = 0;
            let frame = unsafe { self.frame(sample) };
            unsafe { (self.io.gst.gst_mini_object_unref)(sample as *mut c_void) };
            out.push(frame?);
            self.pictured = true;
            if !self.fallback.is_empty() {
                self.fallback = &[];
            }
            // The sink may refill during a pull. Leave any more pictures there until the
            // worker has forwarded this batch.
            if self.mode == Mode::File && out.len() - start == 4 { break; }
        }
        Ok(())
    }

    unsafe fn frame(&mut self, sample: *mut GstSample) -> Result<DecodedFrame, VideoFileError> {
        let caps = (self.io.gst.gst_sample_get_caps)(sample);
        let caps_text = if caps.is_null() { String::new() } else {
            let s = (self.io.gst.gst_caps_to_string)(caps);
            let text = std::ffi::CStr::from_ptr(s).to_string_lossy().into_owned();
            (self.io.gst.g_free)(s as *mut c_void);
            text
        };
        let width: u32 = caps_field(&caps_text, "width").and_then(|v| v.parse().ok()).unwrap_or(0);
        let height: u32 = caps_field(&caps_text, "height").and_then(|v| v.parse().ok()).unwrap_or(0);
        let color: VideoColor = colorimetry_to_color(caps_field(&caps_text, "colorimetry").unwrap_or(""), width, height);
        let mut nv12 = self.buffers.take();
        let (width, height) = sample_nv12_into(self.io.gst, sample, width, height, &mut nv12)?;
        let pts = (*((self.io.gst.gst_sample_get_buffer)(sample) as *const GstBufferRepr)).pts;
        Ok(DecodedFrame { width, height, nv12, pts_100ns: if pts == GST_CLOCK_TIME_NONE { 0 } else { (pts / 100) as i64 }, gpu: None, color })
    }

    pub fn flush_into(&mut self, out: &mut Vec<DecodedFrame>) -> Result<(), VideoFileError> {
        if self.mode == Mode::File {
            self.end_input()?;
            return self.ready_into(out);
        }
        self.drain_to_end(out)
    }

    /// Ends the stream and appends every picture the decoder still holds.
    fn drain_to_end(&mut self, out: &mut Vec<DecodedFrame>) -> Result<(), VideoFileError> {
        if !self.fed || self.eos_sent {
            return self.ready_into(out);
        }
        // The sink drops its oldest picture when full, which is right for a live view only.
        unsafe { (self.io.gst.gst_app_sink_set_drop)(self.io.appsink, 0) };
        self.send_eos()?;
        let mut deadline = std::time::Instant::now() + CODEC_STALL;
        loop {
            let before = out.len();
            self.drain_into(BUS_LOOK_NS, out)?;
            if let Some(text) = self.io.gst.bus_drain(self.io.bus, false) {
                return self.stream_refused(VideoFileError::new(format!("stream decoder: {text}")));
            }
            if out.len() > before {
                deadline = std::time::Instant::now() + CODEC_STALL;
            } else if unsafe { (self.io.gst.gst_app_sink_is_eos)(self.io.appsink) } != 0 {
                return Ok(());
            } else if std::time::Instant::now() >= deadline {
                return Err(VideoFileError::new(format!("decoder {} did not reach end of stream", self.element)));
            }
        }
    }

    /// Replaces a drained pipeline with a new one of the same element.
    fn reopen(&mut self) -> Result<(), VideoFileError> {
        let mut next = Self::with_decoder(self.codec, &self.element, self.mode)?;
        next.buffers = std::mem::take(&mut self.buffers);
        (next.fallback, next.wait_ns, next.restarted) = (self.fallback, self.wait_ns, self.restarted);
        *self = next;
        Ok(())
    }

    pub fn recycle(&mut self, nv12: Vec<u8>) {
        self.buffers.recycle(nv12);
    }

    pub fn allocated_buffers(&self) -> u64 {
        self.buffers.allocated
    }

    /// Pushes one still's access unit and waits for its picture. If it arrives during
    /// the first bus interval, the decoder can take another still. Otherwise the codec
    /// may need more input to release its picture, so end the stream to drain it.
    fn decode_one(mut self, annex_b: &[u8], pts_100ns: i64, close: &CloseRequest) -> Result<(DecodedFrame, Option<Self>), VideoFileError> {
        check_still_open(close)?;
        let mut frames = Vec::new();
        self.wait_ns = BUS_LOOK_NS;
        self.push_packet_into(annex_b, pts_100ns, &mut frames)?;
        let mut draining = false;
        loop {
            check_still_open(close)?;
            if let Some(i) = frames.iter().position(|f| f.pts_100ns == pts_100ns) {
                return Ok((frames.swap_remove(i), (!draining).then_some(self)));
            }
            if let Some(text) = self.io.gst.bus_drain(self.io.bus, true) {
                return Err(VideoFileError::new(format!("stream decoder: {text}")));
            }
            if unsafe { (self.io.gst.gst_app_sink_is_eos)(self.io.appsink) } != 0 {
                return Err(VideoFileError::new("stream decoder ended with no picture for the access unit"));
            }
            if !draining {
                if unsafe { (self.io.gst.gst_app_src_end_of_stream)(self.io.appsrc) } != GST_FLOW_OK {
                    return Err(VideoFileError::new("stream decoder refused end of stream"));
                }
                draining = true;
            }
            frames.clear();
            self.drain_into(BUS_LOOK_NS, &mut frames)?;
        }
    }
}

/// The stream decoders kept for stills ([`decode_still`]), by decoder element: a pipeline
/// stands up once and decodes picture after picture whatever their sizes, where a file
/// pipeline built and tore down a decoder session per picture (on a desktop GPU 20 ms to open
/// and 7 ms to close one at a time, 160 ms and 150 ms with ten at once, against under 1 ms of
/// decoding).
///
/// A software decoder is kept for every still decoded at once (each is a CPU's work). A
/// hardware decoder is kept once: on that GPU one warm session decoded 5.3 ms a picture and ten
/// 6.8 ms (the engine was never the limit), each holding about 600 MB of video memory, so
/// a still that finds it busy waits for it.
struct Stills {
    idle: Vec<(String, LinuxStreamDecoder)>,
    /// The hardware elements whose decoder is out (decoding, or being made).
    busy: Vec<String>,
}

static STILLS: Mutex<Stills> = Mutex::new(Stills { idle: Vec::new(), busy: Vec::new() });
static STILL_FREED: Condvar = Condvar::new();

/// The timestamp of the next still: each picture's frame is told from any other by it.
static STILL_PTS: AtomicI64 = AtomicI64::new(1);

/// A hardware element's decoder out of [`STILLS`]: given back (or, failed, dropped) on drop,
/// a panic included, so a still waiting for it is never left waiting.
struct Out {
    element: String,
    hardware: bool,
    decoder: Option<LinuxStreamDecoder>,
}

impl Drop for Out {
    fn drop(&mut self) {
        let mut stills = STILLS.lock().unwrap_or_else(|e| e.into_inner());
        if self.hardware {
            if let Some(i) = stills.busy.iter().position(|e| *e == self.element) {
                stills.busy.swap_remove(i);
            }
        }
        if let Some(decoder) = self.decoder.take() {
            stills.idle.push((std::mem::take(&mut self.element), decoder));
        }
        STILL_FREED.notify_all();
    }
}

/// One picture's access unit (a single intra frame) decoded on a kept stream decoder of the
/// element that takes it, or a new one. The element is chosen per picture as `decodebin`
/// would for its file (a hardware decoder's size range rules some pictures out), since a
/// running pipeline cannot change it. A drained or failed decoder is dropped.
pub(crate) fn decode_still(au: &FirstAccessUnit, close: &CloseRequest) -> Result<DecodedFrame, VideoFileError> {
    check_still_open(close)?;
    let gst = LibGst::get().ok_or_else(|| VideoFileError::new("GStreamer runtime not found"))?;
    let caps = format!(
        "{}, stream-format=(string)byte-stream, alignment=(string)au, width=(int){}, height=(int){}",
        match au.codec {
            StreamVideoCodec::H264 => "video/x-h264",
            StreamVideoCodec::Hevc => "video/x-h265",
            StreamVideoCodec::Vp9 | StreamVideoCodec::Av1 => {
                return Err(VideoFileError::new(format!("Linux GStreamer still decode does not support {:?}", au.codec)));
            }
        },
        au.width,
        au.height
    );
    let (element, hardware) = gst.best_decoder(&caps).ok_or_else(|| VideoFileError::new(format!("no installed decoder takes {caps}")))?;
    let mut out = {
        let mut stills = STILLS.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            check_still_open(close)?;
            if let Some(i) = stills.idle.iter().position(|(e, _)| *e == element) {
                let decoder = stills.idle.swap_remove(i).1;
                if hardware {
                    stills.busy.push(element.clone());
                }
                break Out { element, hardware, decoder: Some(decoder) };
            }
            if !(hardware && stills.busy.contains(&element)) {
                if hardware {
                    stills.busy.push(element.clone());
                }
                break Out { element, hardware, decoder: None };
            }
            stills = STILL_FREED.wait_timeout(stills, Duration::from_nanos(BUS_LOOK_NS))
                .unwrap_or_else(|e| e.into_inner()).0;
        }
    };
    let decoder = match out.decoder.take() {
        Some(decoder) => decoder,
        None => LinuxStreamDecoder::with_decoder(au.codec, &out.element, Mode::Stream)?,
    };
    let (frame, reusable) = decoder.decode_one(&au.annex_b, STILL_PTS.fetch_add(1, Ordering::Relaxed), close)?;
    out.decoder = reusable;
    Ok(frame)
}

// Cancellation ends our polling wait. It cannot release a thread blocked in a decoder
// library call, including pipeline teardown.
fn check_still_open(close: &CloseRequest) -> Result<(), VideoFileError> {
    if close.is_closed() { Err(VideoFileError::new("still decoder closed")) } else { Ok(()) }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Access units from GStreamer's own test source and encoder, decoded back.
    fn encoded_test_units(gst: &'static LibGst, frames: u32) -> Option<Vec<Vec<u8>>> {
        Some(encode_units(gst, frames, "tune=zerolatency key-int-max=10")?
            .into_iter().map(|(unit, _)| unit).collect())
    }

    fn encode_units(gst: &'static LibGst, frames: u32, settings: &str) -> Option<Vec<(Vec<u8>, i64)>> {
        let launch = format!("videotestsrc num-buffers={frames} ! video/x-raw,format=I420,width=320,height=240,framerate=30/1 ! \
            x264enc {settings} ! video/x-h264,stream-format=byte-stream,alignment=au ! appsink name=sink sync=false");
        // SAFETY: Each successful parse owns a pipeline and a named appsink.
        // Mapped sample data is copied before unmapping and unreferencing.
        unsafe {
            let launch_c = CString::new(launch).unwrap();
            let mut err: *mut GError = std::ptr::null_mut();
            let pipeline = (gst.gst_parse_launch)(launch_c.as_ptr(), &mut err);
            if !err.is_null() {
                (gst.g_error_free)(err);
                if !pipeline.is_null() { (gst.gst_object_unref)(pipeline); }
                return None;
            }
            if pipeline.is_null() { return None; }
            let name = CString::new("sink").unwrap();
            let sink = (gst.gst_bin_get_by_name)(pipeline, name.as_ptr());
            (gst.gst_element_set_state)(pipeline, GST_STATE_PLAYING);
            let mut units = Vec::new();
            loop {
                let sample = (gst.gst_app_sink_try_pull_sample)(sink, 5_000_000_000);
                if sample.is_null() { break; }
                let buffer = (gst.gst_sample_get_buffer)(sample);
                let mut map = GstMapInfo::default();
                if (gst.gst_buffer_map)(buffer, &mut map, GST_MAP_READ) != 0 {
                    let pts = (*(buffer as *const GstBufferRepr)).pts;
                    units.push((std::slice::from_raw_parts(map.data, map.size).to_vec(), (pts / 100) as i64));
                    (gst.gst_buffer_unmap)(buffer, &mut map);
                }
                (gst.gst_mini_object_unref)(sample as *mut c_void);
            }
            (gst.gst_element_set_state)(pipeline, GST_STATE_NULL);
            (gst.gst_object_unref)(sink as *mut c_void);
            (gst.gst_object_unref)(pipeline as *mut c_void);
            Some(units)
        }
    }

    #[test]
    fn dropping_a_starved_pipeline_releases_the_source_task() {
        let gst = LibGst::get().expect("GStreamer runtime");
        let (done, completion) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            for _ in 0..8 {
                let decoder = LinuxStreamDecoder::open(gst, StreamVideoCodec::H264, "identity", Mode::Live,
                    "appsrc name=src is-live=true ! identity ! appsink name=sink async=false sync=false").unwrap();
                assert!(decoder.wants_input());
                drop(decoder);
            }
            done.send(()).unwrap();
        });
        completion.recv_timeout(Duration::from_secs(1)).expect("drop stalled waiting for appsrc data");
        worker.join().unwrap();
    }

    pub(crate) fn b_frame_units(count: u32) -> Vec<(Vec<u8>, i64)> {
        encode_units(LibGst::get().expect("GStreamer runtime"), count, "bframes=2 b-adapt=false key-int-max=60")
            .expect("encode reordered H.264 access units")
    }

    #[test]
    fn a_closed_request_ends_a_still_decode() {
        let open = || LinuxStreamDecoder::open(LibGst::get().expect("GStreamer runtime"),
            StreamVideoCodec::H264, "fakesink", Mode::Stream,
            "appsrc name=src is-live=true ! fakesink async=false sync=false \
             appsrc is-live=true ! appsink name=sink async=false sync=false").expect("split pipeline");
        let close = CloseRequest::default();
        close.close();
        assert_eq!(open().decode_one(&[], 1, &close).err().expect("already closed").context, "still decoder closed");
        let decoder = open();
        let close = CloseRequest::default();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_nanos(BUS_LOOK_NS));
                close.close();
            });
            assert_eq!(decoder.decode_one(&[], 1, &close).err().expect("close during wait").context, "still decoder closed");
        });
    }

    pub(crate) fn report_file_open_times() {
        let gst = LibGst::get().expect("GStreamer runtime");
        for codec in [StreamVideoCodec::H264, StreamVideoCodec::Hevc] {
            for &element in LinuxStreamDecoder::file_elements(codec) {
                if !LinuxStreamDecoder::has_element(gst, element) {
                    eprintln!("file decoder {element}: unavailable");
                    continue;
                }
                let start = std::time::Instant::now();
                let decoder = LinuxStreamDecoder::with_decoder(codec, element, Mode::File)
                    .unwrap_or_else(|e| panic!("file decoder {element} could not open: {e}"));
                eprintln!("file decoder {element} opened in {:?}", start.elapsed());
                drop(decoder);
            }
        }
    }

    #[test]
    fn software_avdec_h264_ready_into_collects_late_picture_and_decodes_delta() {
        use crate::annex_b::{nal_unit_type, split_annex_b, NAL_TYPE_IDR, NAL_TYPE_SPS};
        let gst = LibGst::get().expect("GStreamer runtime");
        let units = encoded_test_units(gst, 2).expect("GStreamer test-source and x264 encoder pipeline");
        assert_eq!(units.len(), 2, "the encoder supplies an IDR followed by a delta");
        let profile = split_annex_b(&units[0]).into_iter().find(|nal| nal_unit_type(nal) == NAL_TYPE_SPS)
            .and_then(|nal| nal.get(1)).expect("the first access unit must contain the SPS profile_idc");
        eprintln!("x264 fixture first SPS: profile_idc={profile}");
        let mut decoder = LinuxStreamDecoder::new_low_latency_with(StreamVideoCodec::H264, "avdec_h264").expect("software H.264 decoder");
        decoder.wait_ns = 0;
        for (i, unit) in units.iter().enumerate() {
            let pts = i as i64 * 333_333;
            let idr = split_annex_b(unit).into_iter().any(|nal| nal_unit_type(nal) == NAL_TYPE_IDR);
            assert_eq!(idr, i == 0, "only the first unit can decode independently");
            let mut out = Vec::new();
            decoder.push_packet_into(unit, pts, &mut out).expect("push one unit");
            loop {
                decoder.ready_into(&mut out).expect("collect the picture without another push");
                if !out.is_empty() { break }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            assert_eq!(out.len(), 1, "each push produces exactly one picture");
            assert_eq!((out[0].pts_100ns, out[0].width, out[0].height), (pts, 320, 240), "the picture matches this unit");
        }
    }

    /// A live pipeline's first picture can take longer than a push's usual wait (a 4K IDR on a
    /// cold decoder). The push carrying it waits for it, after an open and after a reopen, so a
    /// still screen shows at once; later pushes keep the short wait.
    #[test]
    fn a_live_decoder_waits_for_a_slow_first_picture() {
        let gst = LibGst::get().expect("GStreamer runtime");
        let units = encoded_test_units(gst, 2).expect("GStreamer test-source and x264 encoder pipeline");
        assert_eq!(units.len(), 2, "the encoder supplies an IDR followed by a delta");
        // Each picture takes 60 ms, three times a push's usual wait.
        let slow = "avdec_h264 thread-type=slice ! identity sleep-time=60000";
        let mut decoder = LinuxStreamDecoder::with_decoder(StreamVideoCodec::H264, slow, Mode::Live).expect("slow live decoder");
        let mut out = Vec::new();
        for key_pts in [0, 1_000_000] {
            decoder.push_packet_into(&units[0], key_pts, &mut out).expect("push the key picture");
            assert_eq!(out.iter().map(|f| f.pts_100ns).collect::<Vec<_>>(), [key_pts], "the first picture comes out of its own push");
            out.clear();
            decoder.push_packet_into(&units[1], key_pts + 333_333, &mut out).expect("push the delta");
            assert!(out.iter().all(|f| f.pts_100ns != key_pts + 333_333), "a later push keeps the short wait");
            // Ending the stream drains it; the next push reopens the pipeline.
            decoder.flush_into(&mut out).expect("drain");
            out.clear();
        }
    }

    #[test]
    fn live_decoder_falls_back_in_order() {
        let codec = StreamVideoCodec::H264;
        const MISSING: &str = "makepad_missing_live_decoder";
        let error = LinuxStreamDecoder::from_elements(codec, &[MISSING], Mode::Live)
            .err().expect("an all-missing list must fail to open");
        assert!(error.to_string().contains(MISSING), "the error must name the missing element: {error}");

        let mut decoder = LinuxStreamDecoder::from_elements(codec, &[MISSING, "avdec_h264"], Mode::Live)
            .expect("the software decoder must open after a missing first choice");
        assert_eq!(decoder.name(), "avdec_h264", "the name must identify the selected fallback");
        assert!(!decoder.take_restart(), "skipping a missing element while opening does not restart the stream");
        let gst = LibGst::get().expect("an open decoder has a GStreamer runtime");
        let units = encoded_test_units(gst, 2).expect("the test encoder must produce H.264 access units");
        assert_eq!(units.len(), 2, "the test encoder must supply both units");
        let mut frames = Vec::new();
        for (i, unit) in units.iter().enumerate() {
            decoder.push_packet_into(unit, i as i64 * 333_333, &mut frames)
                .expect("the fallback must accept each access unit");
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        while frames.len() < units.len() && std::time::Instant::now() < deadline {
            decoder.drain_into(BUS_LOOK_NS, &mut frames).expect("the fallback must deliver its pending pictures");
        }
        assert_eq!(frames.len(), 2, "the fallback must decode both pictures");
        assert!(!decoder.take_restart(), "decoding both units on the selected element must not request a key");
    }

    const REFUSING: &str = "capsfilter caps=video/x-h264,profile=constrained-baseline ! avdec_h264";

    #[test]
    fn a_live_decoder_that_refuses_the_stream_gives_way_to_the_next() {
        let gst = LibGst::get().expect("GStreamer must be available to exercise negotiation");
        let units = encoded_test_units(gst, 2).expect("the test encoder must produce H.264 access units");
        assert_eq!(units.len(), 2, "the fixture must supply a key picture and a dependent picture");

        // Exercise refusal during submission and while polling a lone key.
        for poll_after_key in [false, true] {
            let mut decoder = LinuxStreamDecoder::from_elements(StreamVideoCodec::H264, &[REFUSING, "avdec_h264"], Mode::Live)
                .expect("the constrained-baseline pipeline must link and reach PLAYING");
            assert_eq!(decoder.name(), REFUSING, "the first entry must open before the stream negotiates");
            let mut frames = Vec::new();
            decoder.push_packet_into(&units[0], 0, &mut frames).expect("submit the initial key");
            if !poll_after_key && decoder.element == REFUSING {
                decoder.push_packet_into(&units[1], 333_333, &mut frames).expect("submit the delta after the refused key");
            }
            let deadline = std::time::Instant::now() + Duration::from_secs(1);
            while decoder.element == REFUSING && std::time::Instant::now() < deadline {
                decoder.ready_into(&mut frames).expect("poll for the negotiation error");
                if decoder.element == REFUSING { std::thread::sleep(Duration::from_millis(1)); }
            }
            assert_eq!(decoder.name(), "avdec_h264", "the name must identify the decoder that accepted the stream");
            assert!(decoder.take_restart(), "a refusal must signal a restart");
            assert!(!decoder.take_restart(), "one refusal must signal exactly one restart");
            decoder.ready_into(&mut frames).expect("poll the empty replacement");
            assert!(frames.is_empty(), "nothing is replayed into the replacement");

            // Give the new key and its delta distinct timestamps so a late replay is observable too.
            let key_pts = 666_666;
            for (i, unit) in units.iter().enumerate() {
                let pts = key_pts + i as i64 * 333_333;
                decoder.push_packet_into(unit, pts, &mut frames).expect("the replacement must accept the new stream");
                let deadline = std::time::Instant::now() + Duration::from_secs(1);
                while frames.len() <= i && std::time::Instant::now() < deadline {
                    decoder.ready_into(&mut frames).expect("collect the picture without another push");
                    if frames.len() <= i { std::thread::sleep(Duration::from_millis(1)); }
                }
                assert!(frames.iter().all(|f| f.pts_100ns >= key_pts), "nothing is replayed into the replacement");
                assert_eq!(frames.len(), i + 1, "each new unit must give exactly one picture");
                assert_eq!(frames[i].pts_100ns, pts, "the picture must come from the newly submitted unit");
            }
        }
    }

    #[test]
    fn a_flush_gives_up_a_lone_key_picture_and_the_decoder_takes_a_new_stream() {
        let gst = LibGst::get().expect("GStreamer runtime");
        // Reordering makes the decoder hold its first picture until more input or the end.
        let units = encode_units(gst, 1, "bframes=2 b-adapt=false").expect("encode one key picture");
        assert_eq!(units.len(), 1);
        let mut decoder = LinuxStreamDecoder::new(StreamVideoCodec::H264).expect("stream decoder");
        for pts in [0, 333_333] {
            let mut out = Vec::new();
            decoder.push_packet_into(&units[0].0, pts, &mut out).expect("push the key picture");
            decoder.flush_into(&mut out).expect("drain");
            assert_eq!(out.iter().map(|f| (f.pts_100ns, f.width, f.height)).collect::<Vec<_>>(), [(pts, 320, 240)]);
            out.clear();
            decoder.flush_into(&mut out).expect("a second flush has nothing to do");
            assert!(out.is_empty());
        }
    }

    #[test]
    fn a_file_decoder_that_refuses_keeps_nothing_and_is_fed_again() {
        let units = b_frame_units(6);
        assert_eq!(units.len(), 6, "the encoder supplies all six pictures");
        let mut expected: Vec<_> = units.iter().map(|u| u.1).collect();
        expected.sort_unstable();
        let mut decoder = LinuxStreamDecoder::from_elements(StreamVideoCodec::H264, &[REFUSING, "avdec_h264"], Mode::File)
            .expect("open the file decoder before negotiation");
        assert_eq!(decoder.name(), REFUSING, "the refusing element opens first");
        let mut input = units.iter();
        let mut frames = Vec::new();
        let mut restarted = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            decoder.ready_into(&mut frames).expect("poll the file decoder");
            if decoder.take_restart() {
                assert!(!restarted, "one refusal signals one restart");
                assert_eq!(decoder.name(), "avdec_h264", "the next element accepts the stream");
                assert!(frames.is_empty(), "no picture precedes the restart");
                for _ in 0..4 {
                    decoder.ready_into(&mut frames).expect("poll the empty replacement");
                    assert!(frames.is_empty() && decoder.wants_input(), "the decoder replays nothing itself");
                    std::thread::yield_now();
                }
                input = units.iter();
                restarted = true;
            }
            if restarted && decoder.finished() { break; }
            if decoder.wants_input() {
                if let Some((unit, pts)) = input.next() {
                    decoder.push_packet_into(unit, *pts, &mut frames).expect("submit a file unit");
                } else {
                    decoder.end_input().expect("end this pass through the file");
                }
            }
            std::thread::yield_now();
        }
        assert!(restarted, "the refusing element signals a restart");
        assert!(decoder.finished(), "the replacement drains through end of stream");
        assert_eq!(frames.iter().map(|f| f.pts_100ns).collect::<Vec<_>>(), expected, "each picture once after a restart");
        assert!(!decoder.take_restart(), "the restart flag is consumed once");
    }

    #[test]
    fn new_low_latency_reports_missing_decoder_element_without_falling_back() {
        let error = LinuxStreamDecoder::new_low_latency_with(StreamVideoCodec::H264, "makepad_missing_avdec_test")
            .err().expect("a missing low-latency element must fail to open");
        assert_eq!(error.to_string(),
            "low-latency H.264 decode requires GStreamer's makepad_missing_avdec_test element (install gstreamer1.0-libav)",
            "the error identifies the missing element and its package");
    }

    #[test]
    fn decodes_a_live_h264_stream_where_gstreamer_is_installed() {
        let gst = LibGst::get().expect("GStreamer runtime");
        let units = encoded_test_units(gst, 30).expect("GStreamer test-source and x264 encoder pipeline");
        assert_eq!(units.len(), 30);
        let mut decoder = crate::VideoStreamDecoder::new(StreamVideoCodec::H264).expect("stream decoder");
        let mut frames = Vec::new();
        // Burst well beyond the sink capacity, then drain without pacing.
        for (i, unit) in units.iter().enumerate() {
            frames.extend(decoder.push_packet(unit, i as i64 * 333_333).expect("push"));
        }
        // every picture: the flush ends the stream
        frames.extend(decoder.flush().expect("flush"));
        assert_eq!(frames.len(), units.len());
        let f = &frames[0];
        assert_eq!((f.width, f.height), (320, 240));
        assert_eq!(f.nv12.len(), 320 * 240 * 3 / 2);
        // videotestsrc's first bar (white-ish) at the top left: bright luma.
        assert!(f.nv12[10] > 150, "luma {}", f.nv12[10]);
        eprintln!("linux stream decoder: {} of {} pictures", frames.len(), units.len());

        // The low-latency decoder: each picture out of its own push (a busy box may make one
        // late). The first push doesn't wait, so its picture is late on purpose, as a slow first
        // picture after a decoder rebuild is: it comes out with the second push, and the later
        // pictures still come out of their own pushes, not one push late.
        // Every picture's buffer goes back after each push, so the decoder allocates only when
        // more pictures come out of one push than it has spares: as many as the largest batch.
        let mut decoder = LinuxStreamDecoder::new_low_latency(StreamVideoCodec::H264).expect("low-latency stream decoder");
        let (mut own, mut first_by_second) = (0, false);
        let (mut out, mut returned, mut reused, mut largest) = (Vec::new(), Vec::new(), 0, 0);
        for (i, unit) in units.iter().enumerate() {
            let pts = i as i64 * 333_333;
            decoder.wait_ns = if i == 0 { 0 } else { PICTURE_WAIT_NS };
            decoder.push_packet_into(unit, pts, &mut out).expect("push");
            first_by_second |= i <= 1 && out.iter().any(|f| f.pts_100ns == 0);
            own += out.iter().filter(|f| i > 0 && f.pts_100ns == pts).count();
            largest = largest.max(out.len());
            for f in out.drain(..) {
                assert_eq!(f.nv12.len(), 320 * 240 * 3 / 2, "low latency: picture at {}", f.pts_100ns);
                reused += usize::from(returned.contains(&f.nv12.as_ptr()));
                returned.push(f.nv12.as_ptr());
                decoder.recycle(f.nv12);
            }
        }
        eprintln!("live H.264 stream decoder after {} units: {}", units.len(), decoder.name());
        assert!(first_by_second, "low latency: the late first picture didn't come out by the second push");
        assert!(own >= units.len() - 4, "low latency: {own} of {} later pictures came out of their own push", units.len() - 1);
        assert_eq!(decoder.allocated_buffers(), largest as u64, "low latency: buffers allocated against the largest batch of {largest}");
        assert_eq!(reused, returned.len() - largest, "low latency: every picture after the first batch reuses a returned buffer");
    }
}
