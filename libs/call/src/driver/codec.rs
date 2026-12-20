//! The video codecs a call encodes and decodes with, behind two small traits: the platform's
//! hardware codecs for a real call, and a test codec that needs no device for tests on any box.

use crate::guard::Rung;
use std::sync::Arc;

/// A video stream's codec and chroma.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct StreamFormat {
    pub hevc: bool,
    pub full_chroma: bool,
}

impl StreamFormat {
    pub const H264: Self = Self { hevc: false, full_chroma: false };
    pub const H264_FULL: Self = Self { hevc: false, full_chroma: true };
    pub const HEVC: Self = Self { hevc: true, full_chroma: false };
    pub const HEVC_FULL: Self = Self { hevc: true, full_chroma: true };
    /// Best first.
    pub const ORDER: [Self; 4] = [Self::HEVC_FULL, Self::HEVC, Self::H264_FULL, Self::H264];

    pub fn label(self) -> &'static str {
        match (self.hevc, self.full_chroma) {
            (false, false) => "H.264 · 4:2:0",
            (false, true) => "H.264 · 4:4:4",
            (true, false) => "H.265 · 4:2:0",
            (true, true) => "H.265 · 4:4:4",
        }
    }

    pub fn codec_word(self) -> &'static str {
        if self.hevc { "hevc" } else { "h264" }
    }

    /// The format named by the leading Annex-B parameter sets in a key access unit.
    pub fn of_key(au: &[u8]) -> Option<Self> {
        key_parameters(au).map(|(format, _)| format)
    }
}

/// The format and its SPS, if present. Walk the leading NALs without allocating a list
/// or scanning past the headers into an IDR slice.
fn key_parameters(au: &[u8]) -> Option<(StreamFormat, &[u8])> {
    use makepad_video::annex_b::{hevc_nal_unit_type, nal_unit_type, HEVC_NAL_TYPE_SPS, HEVC_NAL_TYPE_VPS, NAL_TYPE_IDR, NAL_TYPE_SPS};
    use makepad_video::hevc_config::sps_chroma_format_idc;

    let mut starts = au.windows(3).enumerate()
        .filter_map(|(at, bytes)| (bytes == [0, 0, 1]).then_some(at)).peekable();
    let mut result = None;
    while let Some(at) = starts.next() {
        let start = at + 3;
        let header = &au[start..];
        if header.len() < 2 || header[0] & 0x80 != 0 { continue }
        let hevc = match hevc_nal_unit_type(header) {
            // A VPS has layer and temporal IDs of zero. An H.264 non-IDR header (0x41)
            // also reads as HEVC type 32, but has a nonzero HEVC layer ID.
            HEVC_NAL_TYPE_VPS if header.starts_with(&[0x40, 1]) => {
                result = Some((StreamFormat::HEVC, &au[0..0]));
                continue;
            }
            HEVC_NAL_TYPE_SPS if header[1] & 7 != 0 => true,
            _ if nal_unit_type(header) == NAL_TYPE_IDR => break,
            _ if nal_unit_type(header) == NAL_TYPE_SPS && result.is_none() => false,
            _ => continue,
        };
        // The next start code can have a fourth, leading zero.
        let end = starts.peek().map_or(au.len(), |&next| next - usize::from(next > start && au[next - 1] == 0));
        let sps = &au[start..end];
        if hevc {
            let full_chroma = sps_chroma_format_idc(sps) == Some(3);
            return Some((StreamFormat { hevc, full_chroma }, sps));
        }
        if let Some(&profile) = sps.get(1) {
            result = Some((StreamFormat { hevc, full_chroma: profile == 244 }, sps));
        }
    }
    result
}

/// One encoded access unit.
pub struct Packet {
    pub data: Vec<u8>,
    pub key: bool,
    pub pts_100ns: i64,
}

/// One decoded picture. GPU pictures keep their native planes and leave `nv12` empty.
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub nv12: Vec<u8>,
    pub gpu: Option<makepad_video::DecodedPicture>,
    pub color: makepad_video::VideoColor,
    pub pts_100ns: i64,
}

pub trait Encoder: Send {
    /// One picture of the rung's size; returns what the encoder has finished.
    fn push(&mut self, nv12: &[u8], pts_100ns: i64) -> Result<Vec<Packet>, String>;
    fn request_key(&mut self);
    fn set_kbps(&mut self, kbps: u32);
    /// The highest QP from the next picture on (0: the encoder's own range): a quality floor the
    /// rate control keeps, at the cost of pictures or rate. Where the encoder takes one.
    fn set_max_qp(&mut self, _qp: u32) {}
    fn name(&self) -> String;
}

pub trait Decoder: Send {
    /// Append decoded pictures to the caller's reusable output.
    fn push_into(&mut self, au: &[u8], pts_100ns: i64, out: &mut Vec<Picture>) -> Result<(), String>;
    /// Append pictures finished since the last push, without waiting.
    fn ready_into(&mut self, _out: &mut Vec<Picture>) -> Result<(), String> { Ok(()) }
    /// True once when the decoder switched elements and needs a fresh key frame.
    fn take_restart(&mut self) -> bool { false }
    /// Return a CPU picture buffer to use on a later decode.
    fn recycle(&mut self, nv12: Vec<u8>);
    /// Picture buffers allocated because no returned buffer was available.
    fn allocated(&self) -> u64;
    fn name(&self) -> String;
    fn format(&self) -> StreamFormat;
    /// A key frame arrived: false when it starts a stream this decoder can't continue (a new
    /// size or format), so the caller opens a new one. The first call records the stream.
    fn accepts(&mut self, _key_au: &[u8]) -> bool {
        true
    }
}

pub trait Codecs: Send + Sync {
    fn encoder(&self, rung: Rung, kbps: u32) -> Result<Box<dyn Encoder>, String>;
    /// With GPU output allowed a full-chroma stream can retain its native planes.
    /// Passing false always requests CPU NV12.
    fn decoder(&self, key_au: &[u8], gpu: bool) -> Result<Box<dyn Decoder>, String>;
    /// Identify the format even when opening the decoder failed.
    fn key_format(&self, key_au: &[u8]) -> Option<StreamFormat> { StreamFormat::of_key(key_au) }
}

/// The platform's low-latency video codecs.
pub fn platform_codecs() -> Arc<dyn Codecs> {
    Arc::new(PlatformCodecs)
}

struct PlatformCodecs;

mod platform {
    use super::*;
    use makepad_video::{StreamVideoCodec, VideoStreamDecoder, VideoStreamEncoder, VideoStreamEncoderOptions};

    pub(super) struct PlatformEncoder(pub VideoStreamEncoder);
    pub(super) struct PlatformDecoder {
        pub decoder: VideoStreamDecoder,
        pub format: StreamFormat,
        pub frames: Vec<makepad_video::DecodedFrame>,
        /// The stream's sequence parameters, from its first key frame.
        pub sps: Vec<u8>,
    }

    impl Encoder for PlatformEncoder {
        fn push(&mut self, nv12: &[u8], pts_100ns: i64) -> Result<Vec<Packet>, String> {
            let packets = self.0.push_frame_nv12(nv12, pts_100ns).map_err(|e| format!("{e:?}"))?;
            Ok(packets.into_iter().map(|p| Packet { data: p.data, key: p.is_key, pts_100ns: p.pts_100ns }).collect())
        }
        fn request_key(&mut self) {
            self.0.request_keyframe();
        }
        fn set_kbps(&mut self, kbps: u32) {
            self.0.set_bitrate_kbps(kbps);
        }
        fn set_max_qp(&mut self, qp: u32) {
            self.0.set_max_qp(qp);
        }
        fn name(&self) -> String {
            self.0.description()
        }
    }

    impl PlatformDecoder {
        fn take_pictures(&mut self, out: &mut Vec<Picture>) {
            out.extend(self.frames.drain(..).map(|p| Picture { width: p.width, height: p.height, nv12: p.nv12, gpu: p.gpu, color: p.color, pts_100ns: p.pts_100ns }));
        }
    }

    impl Decoder for PlatformDecoder {
        fn push_into(&mut self, au: &[u8], pts_100ns: i64, out: &mut Vec<Picture>) -> Result<(), String> {
            self.frames.clear();
            let result = self.decoder.push_packet_into(au, pts_100ns, &mut self.frames);
            self.take_pictures(out);
            result.map_err(|e| e.to_string())
        }
        fn ready_into(&mut self, out: &mut Vec<Picture>) -> Result<(), String> {
            self.frames.clear();
            let result = self.decoder.ready_into(&mut self.frames);
            self.take_pictures(out);
            result.map_err(|e| e.to_string())
        }
        fn take_restart(&mut self) -> bool { self.decoder.take_restart() }
        fn recycle(&mut self, nv12: Vec<u8>) {
            self.decoder.recycle(nv12);
        }
        fn allocated(&self) -> u64 {
            self.decoder.allocated_buffers()
        }
        fn name(&self) -> String {
            self.decoder.name().unwrap_or_default()
        }
        fn format(&self) -> StreamFormat { self.format }
        fn accepts(&mut self, key_au: &[u8]) -> bool {
            let Some((format, sps)) = key_parameters(key_au) else { return true };
            if format != self.format { return false }
            if sps.is_empty() { return true }
            if self.sps.is_empty() { self.sps.extend_from_slice(sps); }
            self.sps.as_slice() == sps
        }
    }

    pub(super) fn encoder(rung: Rung, kbps: u32) -> Result<Box<dyn Encoder>, String> {
        let options = VideoStreamEncoderOptions {
            codec: StreamVideoCodec::H264,
            width: rung.width,
            height: rung.height,
            fps: rung.fps,
            bitrate_kbps: kbps,
            keyint: 0,
            low_latency: true,
            full_chroma: false, constrained_baseline: false,
        };
        VideoStreamEncoder::new(options).map(|e| Box::new(PlatformEncoder(e)) as Box<dyn Encoder>).map_err(|e| format!("{e:?}"))
    }

    pub(super) fn decoder(format: StreamFormat, gpu: bool) -> Result<Box<dyn Decoder>, String> {
        let codec = if format.hevc { StreamVideoCodec::Hevc } else { StreamVideoCodec::H264 };
        let decoder = if gpu && format.full_chroma { VideoStreamDecoder::new_low_latency_gpu(codec) } else { VideoStreamDecoder::new_low_latency(codec) };
        decoder.map(|decoder| Box::new(PlatformDecoder { decoder, format, frames: Vec::new(), sps: Vec::new() }) as Box<dyn Decoder>)
            .map_err(|e| e.to_string())
    }
}

impl Codecs for PlatformCodecs {
    fn encoder(&self, rung: Rung, kbps: u32) -> Result<Box<dyn Encoder>, String> {
        if cfg!(any(target_os = "macos", target_os = "linux", target_os = "android", windows)) {
            platform::encoder(rung, kbps)
        } else {
            Err(format!("no video encoder on this platform for {rung} at {kbps} kbit/s"))
        }
    }

    fn decoder(&self, key_au: &[u8], gpu: bool) -> Result<Box<dyn Decoder>, String> {
        let format = StreamFormat::of_key(key_au).ok_or("the video key frame has no recognizable parameter sets")?;
        platform::decoder(format, gpu)
    }
}

/// A codec for tests: no device, any box. Its access unit is a 24-byte header (a marker, key,
/// width, height, frame number, format tag, pts) padded to the rung's per-picture budget at the asked rate
/// (key frames four times that), and it decodes to a picture of the right size whose first eight
/// bytes are the frame number. Numbers increase across encoders so picture order stays
/// checkable when a rung change reopens a sender's encoder.
pub struct TestCodecs;

const TEST_MARK: u8 = b'T';
static NEXT_TEST_FRAME: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

struct TestEncoder {
    rung: Rung,
    kbps: u32,
    format: StreamFormat,
    key_due: bool,
}

#[derive(Default)]
struct TestDecoder {
    gpu: bool,
    format: StreamFormat,
    spares: Vec<Vec<u8>>,
    allocated: u64,
}

impl Codecs for TestCodecs {
    fn encoder(&self, rung: Rung, kbps: u32) -> Result<Box<dyn Encoder>, String> {
        Ok(test_encoder(rung, kbps, StreamFormat::H264))
    }
    fn decoder(&self, key_au: &[u8], gpu: bool) -> Result<Box<dyn Decoder>, String> {
        let format = self.key_format(key_au).unwrap_or_default();
        Ok(Box::new(TestDecoder { gpu: gpu && format.full_chroma, format, ..Default::default() }))
    }
    fn key_format(&self, au: &[u8]) -> Option<StreamFormat> {
        if au.len() < 24 || au[0] != TEST_MARK { return None }
        Some(StreamFormat { hevc: au[10] & 1 != 0, full_chroma: au[10] & 2 != 0 })
    }
}

pub fn test_encoder(rung: Rung, kbps: u32, format: StreamFormat) -> Box<dyn Encoder> {
    Box::new(TestEncoder { rung, kbps, format, key_due: true })
}

impl Encoder for TestEncoder {
    fn push(&mut self, nv12: &[u8], pts_100ns: i64) -> Result<Vec<Packet>, String> {
        let (w, h) = (self.rung.width as usize, self.rung.height as usize);
        if nv12.len() != w * h * 3 / 2 {
            return Err(format!("a {}x{} picture needs {} bytes, got {}", w, h, w * h * 3 / 2, nv12.len()));
        }
        let key = std::mem::take(&mut self.key_due);
        let budget = (u64::from(self.kbps) * 1000 / 8 / u64::from(self.rung.fps.max(1))) as usize * if key { 4 } else { 1 };
        let mut data = Vec::with_capacity(budget.max(24));
        data.push(TEST_MARK);
        data.push(key as u8);
        data.extend_from_slice(&(self.rung.width as u16).to_be_bytes());
        data.extend_from_slice(&(self.rung.height as u16).to_be_bytes());
        let frame = NEXT_TEST_FRAME.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        data.extend_from_slice(&frame.to_be_bytes());
        data.push(u8::from(self.format.hevc) | (u8::from(self.format.full_chroma) << 1));
        data.extend_from_slice(&[0; 5]);
        data.extend_from_slice(&pts_100ns.to_be_bytes());
        data.resize(budget.max(24), 0x5a);
        Ok(vec![Packet { data, key, pts_100ns }])
    }
    fn request_key(&mut self) {
        self.key_due = true;
    }
    fn set_kbps(&mut self, kbps: u32) {
        self.kbps = kbps;
    }
    fn name(&self) -> String {
        "test codec".into()
    }
}

/// The test surface has neutral grey pixels. Allocate the RGB copy only for a readback.
struct TestPictureStore { pixels: usize }

impl makepad_video::stream_decoder::PictureStore for TestPictureStore {
    fn read_rgb8(&self) -> Result<Vec<u8>, makepad_video::VideoFileError> {
        Ok(vec![128; self.pixels * 3])
    }
}

impl Decoder for TestDecoder {
    fn format(&self) -> StreamFormat { self.format }
    fn accepts(&mut self, key_au: &[u8]) -> bool {
        TestCodecs.key_format(key_au).is_none_or(|format| format == self.format)
    }
    fn push_into(&mut self, au: &[u8], pts_100ns: i64, out: &mut Vec<Picture>) -> Result<(), String> {
        if au.len() < 24 || au[0] != TEST_MARK {
            return Err("not a test codec access unit".into());
        }
        let (w, h) = (u16::from_be_bytes([au[2], au[3]]) as u32, u16::from_be_bytes([au[4], au[5]]) as u32);
        if self.gpu {
            let handle = u64::from(u32::from_be_bytes(au[6..10].try_into().unwrap())) + 1;
            let store = TestPictureStore { pixels: w as usize * h as usize };
            let gpu = Some(makepad_video::DecodedPicture::new(handle, true, Arc::new(store)));
            out.push(Picture { width: w, height: h, gpu, color: Default::default(), nv12: Vec::new(), pts_100ns });
            return Ok(());
        }
        let mut nv12 = self.spares.pop().unwrap_or_else(|| {
            self.allocated += 1;
            Vec::new()
        });
        nv12.clear();
        nv12.resize((w * h * 3 / 2) as usize, 128);
        nv12[..8].copy_from_slice(&u64::from(u32::from_be_bytes(au[6..10].try_into().unwrap())).to_be_bytes());
        out.push(Picture { width: w, height: h, gpu: None, color: Default::default(), nv12, pts_100ns });
        Ok(())
    }
    fn recycle(&mut self, nv12: Vec<u8>) {
        if nv12.capacity() != 0 {
            self.spares.push(nv12);
        }
    }
    fn allocated(&self) -> u64 {
        self.allocated
    }
    fn name(&self) -> String {
        format!("test codec {}", self.format.label())
    }
}

#[cfg(test)]
mod tests {
    use super::StreamFormat;
    use makepad_video::annex_b::push_annex_b_nal;

    #[test]
    fn a_key_access_unit_names_its_format() {
        for (profile, format) in [(100, StreamFormat::H264), (244, StreamFormat::H264_FULL)] {
            assert_eq!(StreamFormat::of_key(&[0, 0, 1, 0x67, profile, 0, 0, 1, 0x65, 0x88]),
                Some(format), "the H.264 SPS profile {profile} identifies the chroma");
        }

        // The x265 VPS and the single-layer 16x16 SPS cases from platform/video's hevc_config tests.
        let vps = [0x40, 1, 12, 1, 255, 255, 1, 96, 0, 0, 3, 0, 144, 0, 0, 3, 0, 0, 3, 0, 60, 149, 152, 9];
        for (profile, fields, format) in [
            (1, [0xa0, 0x88, 0x45, 0xde, 0xaf, 0x08, 0x20], StreamFormat::HEVC),
            (4, [0x90, 0x11, 0x08, 0xbb, 0xd5, 0xe1, 0x04], StreamFormat::HEVC_FULL),
        ] {
            // One temporal layer, general profile/tier/level, then SPS id, chroma, and picture fields.
            let mut sps = vec![0x42, 1, 1, profile, 0, 0, 3, 0, 0, 3, 0, 0, 3, 0, 0, 3, 0, 0, 60];
            sps.extend_from_slice(&fields);
            let mut key = Vec::new();
            push_annex_b_nal(&mut key, &vps);
            push_annex_b_nal(&mut key, &sps);
            assert_eq!(StreamFormat::of_key(&key), Some(format), "the HEVC SPS after the VPS identifies {format:?}");
        }
        assert_eq!(StreamFormat::of_key(&[0, 0, 1, 0x41, 0x9a, 0x20]), None, "an H.264 non-IDR slice has no parameter sets");
        assert_eq!(StreamFormat::of_key(&[0x42, 1, 0xff]), None, "unframed bytes cannot identify a stream");
        assert_eq!(StreamFormat::of_key(&[]), None, "an empty access unit has no format");
    }
}
