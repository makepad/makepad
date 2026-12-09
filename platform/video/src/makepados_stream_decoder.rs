#![forbid(unsafe_code)]

//! Bare-metal MakepadOS streaming video decoder bridging `makepad-os-video-codec`
//! (`SwVideoDecoder` + optional registered `HwVideoAccel` for NVDEC/RKVDEC) to
//! `makepad-platform-video`'s `VideoStreamDecoder` contract.

use crate::color::{VideoColor, VideoMatrix, VideoPrimaries, VideoRange, VideoTransfer};
use crate::stream_decoder::{DecodedFrame, DecodedPicture, PictureBuffers, PictureStore};
use crate::stream_encoder::StreamVideoCodec;
use crate::VideoFileError;
use makepad_os_video_codec::bitstream::{parse_annex_b_nals, BitReader, NalUnitType};
use makepad_os_video_codec::h264::slice::{peek_slice_pps_id, SliceHeader};
use makepad_os_video_codec::h264::sps_pps::{Pps, Sps};
use makepad_os_video_codec::hw_accel::{HwDecodeJob, HwDecodeParams, HwDecodedPicture, HwVideoAccel};
use makepad_os_video_codec::vp9_av1::av1::{parse_av1_obus, Av1FrameHeader, Av1SequenceHeader, ObuType};
use makepad_os_video_codec::vp9_av1::vp9::{parse_vp9_superframe, Vp9UncompressedHeader};
use makepad_os_video_codec::{ColorMatrix, FrameColorInfo, SwVideoDecoder, VideoCodecId};
use std::sync::{Arc, Mutex, RwLock};

pub type HwAccelFactory = fn() -> Box<dyn HwVideoAccel>;

static HW_ACCEL_FACTORY: RwLock<Option<HwAccelFactory>> = RwLock::new(None);

/// Register the platform's hardware video accelerator factory (NVIDIA NVDEC/NVENC or RK3399 RKVDEC).
/// Called once during MakepadOS driver bring-up by `jit_host`.
pub fn register_makepados_hw_accel(factory: HwAccelFactory) {
    if let Ok(mut guard) = HW_ACCEL_FACTORY.write() {
        *guard = Some(factory);
    }
}

/// Clear any registered hardware accelerator factory (primarily for host tests).
pub fn clear_makepados_hw_accel() {
    if let Ok(mut guard) = HW_ACCEL_FACTORY.write() {
        *guard = None;
    }
}

pub(crate) fn create_registered_hw_accel() -> Option<Box<dyn HwVideoAccel>> {
    let factory = HW_ACCEL_FACTORY.read().ok().and_then(|g| *g)?;
    Some(factory())
}

fn map_color(c: FrameColorInfo) -> VideoColor {
    let (matrix, primaries) = match c.matrix {
        ColorMatrix::Bt601 => (VideoMatrix::Bt601, VideoPrimaries::Smpte170m),
        ColorMatrix::Bt709 => (VideoMatrix::Bt709, VideoPrimaries::Bt709),
        ColorMatrix::Bt2020 => (VideoMatrix::Bt2020, VideoPrimaries::Bt2020),
    };
    VideoColor {
        matrix,
        range: if c.full_range {
            VideoRange::Full
        } else {
            VideoRange::Limited
        },
        primaries,
        transfer: VideoTransfer::Sdr,
    }
}

struct HwDecodedPictureStore {
    hw: Arc<Mutex<Box<dyn HwVideoAccel>>>,
    pic: HwDecodedPicture,
    color: VideoColor,
}

impl PictureStore for HwDecodedPictureStore {
    fn read_rgb8(&self) -> Result<Vec<u8>, VideoFileError> {
        let mut nv12 = Vec::new();
        let mut hw = self
            .hw
            .lock()
            .map_err(|_| VideoFileError::new("HW video accel lock poisoned"))?;
        hw.readback_nv12(&self.pic, &mut nv12)
            .map_err(|e| VideoFileError::new(format!("HW video readback: {e}")))?;
        let mut rgb = Vec::new();
        crate::nv12::nv12_to_rgb8(&nv12, self.pic.width, self.pic.height, self.color, &mut rgb);
        Ok(rgb)
    }
}

impl Drop for HwDecodedPictureStore {
    fn drop(&mut self) {
        if let Ok(mut hw) = self.hw.lock() {
            hw.release_dpb_slot(self.pic.dpb_slot_token, 0);
        }
    }
}

pub struct MakepadOsStreamDecoder {
    sw: Option<SwVideoDecoder>,
    hw: Option<Arc<Mutex<Box<dyn HwVideoAccel>>>>,
    buffers: PictureBuffers,
    use_gpu: bool,
    codec: StreamVideoCodec,
    // Lightweight parameter-set cache for stateless HW decode job construction.
    hw_sps: [Option<Sps>; 32],
    hw_pps: [Option<Pps>; 256],
    hw_av1_seq: Option<Av1SequenceHeader>,
}

impl MakepadOsStreamDecoder {
    pub fn decodes(codec: StreamVideoCodec) -> bool {
        match codec {
            StreamVideoCodec::H264 | StreamVideoCodec::Vp9 | StreamVideoCodec::Av1 => true,
            StreamVideoCodec::Hevc => create_registered_hw_accel()
                .is_some_and(|hw| hw.caps().decode_hevc),
        }
    }

    pub fn new(codec: StreamVideoCodec, gpu: bool) -> Result<Self, VideoFileError> {
        let hw_box = create_registered_hw_accel().filter(|h| {
            let caps = h.caps();
            match codec {
                StreamVideoCodec::H264 => caps.decode_h264,
                StreamVideoCodec::Hevc => caps.decode_hevc,
                StreamVideoCodec::Vp9 => caps.decode_vp9,
                StreamVideoCodec::Av1 => caps.decode_av1,
            }
        });
        let sw = match codec {
            StreamVideoCodec::H264 => Some(SwVideoDecoder::new(VideoCodecId::H264)),
            StreamVideoCodec::Vp9 => Some(SwVideoDecoder::new(VideoCodecId::Vp9)),
            StreamVideoCodec::Av1 => Some(SwVideoDecoder::new(VideoCodecId::Av1)),
            StreamVideoCodec::Hevc => None,
        };
        if sw.is_none() && hw_box.is_none() {
            return Err(VideoFileError::new(format!(
                "MakepadOS stream decoder: {codec:?} requires hardware acceleration"
            )));
        }
        Ok(Self {
            sw,
            hw: hw_box.map(|b| Arc::new(Mutex::new(b))),
            buffers: PictureBuffers::default(),
            use_gpu: gpu,
            codec,
            hw_sps: std::array::from_fn(|_| None),
            hw_pps: std::array::from_fn(|_| None),
            hw_av1_seq: None,
        })
    }

    pub fn name(&self) -> String {
        if let Some(hw) = &self.hw {
            if let Ok(g) = hw.lock() {
                return format!("makepados-hw-{:?}-{:?}", g.caps().backend, self.codec);
            }
        }
        format!("makepados-sw-{:?}", self.codec)
    }

    pub fn hardware(&self) -> Option<bool> {
        Some(self.hw.is_some())
    }

    pub fn push_packet_into(
        &mut self,
        packet: &[u8],
        pts_100ns: i64,
        out: &mut Vec<DecodedFrame>,
    ) -> Result<(), VideoFileError> {
        // 1. Try registered hardware accelerator first when available.
        if let Some(hw_arc) = self.hw.as_ref().cloned() {
            if let Some(params) = self.build_hw_params(packet) {
                let codec_id = match self.codec {
                    StreamVideoCodec::H264 | StreamVideoCodec::Hevc => VideoCodecId::H264,
                    StreamVideoCodec::Vp9 => VideoCodecId::Vp9,
                    StreamVideoCodec::Av1 => VideoCodecId::Av1,
                };
                let job = HwDecodeJob {
                    codec: codec_id,
                    pts_100ns,
                    bitstream: packet,
                    params,
                };
                if let Ok(mut hw) = hw_arc.lock() {
                    let zero_copy = hw.caps().zero_copy_layout.is_some();
                    if let Ok(Some(pic)) = hw.submit_decode(&job) {
                        let color = map_color(pic.color);
                        if self.use_gpu && zero_copy {
                            let handle = pic.surface_handle;
                            let width = pic.width;
                            let height = pic.height;
                            let pts = pic.pts_100ns;
                            drop(hw);
                            let store = Arc::new(HwDecodedPictureStore {
                                hw: Arc::clone(&hw_arc),
                                pic,
                                color,
                            });
                            out.push(DecodedFrame {
                                width,
                                height,
                                nv12: Vec::new(),
                                pts_100ns: pts,
                                gpu: Some(DecodedPicture::new(handle, false, store)),
                                color,
                            });
                            return Ok(());
                        } else {
                            let mut nv12 = self.buffers.take();
                            if hw.readback_nv12(&pic, &mut nv12).is_ok() {
                                let token = pic.dpb_slot_token;
                                hw.release_dpb_slot(token, 0);
                                out.push(DecodedFrame {
                                    width: pic.width,
                                    height: pic.height,
                                    nv12,
                                    pts_100ns: pic.pts_100ns,
                                    gpu: None,
                                    color,
                                });
                                return Ok(());
                            }
                            self.buffers.recycle(nv12);
                        }
                    }
                }
            }
        }

        // 2. Pure-Rust software fallback with zero-steady-state PictureBuffers recycling.
        let Some(sw) = self.sw.as_mut() else {
            return Err(VideoFileError::new(format!(
                "no software fallback available for {:?}",
                self.codec
            )));
        };
        let mut decoded = Vec::new();
        let buffers = &mut self.buffers;
        sw.decode_packet(packet, pts_100ns, &mut || buffers.take(), &mut decoded)
            .map_err(|e| VideoFileError::new(format!("MakepadOS SW decode: {e}")))?;
        for f in decoded {
            out.push(DecodedFrame {
                width: f.width,
                height: f.height,
                nv12: f.data,
                pts_100ns: f.pts_100ns,
                gpu: None,
                color: map_color(f.color),
            });
        }
        Ok(())
    }

    pub fn ready_into(&mut self, _out: &mut Vec<DecodedFrame>) -> Result<(), VideoFileError> {
        Ok(())
    }

    pub fn flush_into(&mut self, out: &mut Vec<DecodedFrame>) -> Result<(), VideoFileError> {
        if let Some(sw) = self.sw.as_mut() {
            let mut decoded = Vec::new();
            let buffers = &mut self.buffers;
            sw.flush(&mut || buffers.take(), &mut decoded);
            for f in decoded {
                out.push(DecodedFrame {
                    width: f.width,
                    height: f.height,
                    nv12: f.data,
                    pts_100ns: f.pts_100ns,
                    gpu: None,
                    color: map_color(f.color),
                });
            }
        }
        Ok(())
    }

    pub fn recycle(&mut self, nv12: Vec<u8>) {
        self.buffers.recycle(nv12);
    }

    pub fn allocated_buffers(&self) -> u64 {
        self.buffers.allocated
    }

    fn build_hw_params(&mut self, packet: &[u8]) -> Option<HwDecodeParams> {
        match self.codec {
            StreamVideoCodec::H264 => {
                let nals = parse_annex_b_nals(packet);
                let mut slice_out = None;
                for nal in &nals {
                    match nal.nal_type {
                        NalUnitType::Sps => {
                            if let Ok(s) = Sps::parse(&nal.rbsp) {
                                let id = usize::from(s.sps_id);
                                self.hw_sps[id] = Some(s);
                            }
                        }
                        NalUnitType::Pps => {
                            if let Ok(p) = Pps::parse(&nal.rbsp) {
                                let id = usize::from(p.pps_id);
                                self.hw_pps[id] = Some(p);
                            }
                        }
                        NalUnitType::IdrSlice | NalUnitType::NonIdrSlice => {
                            let pps_id = peek_slice_pps_id(&nal.rbsp).ok()?;
                            let pps = self.hw_pps[usize::from(pps_id)].clone()?;
                            let sps = self.hw_sps[usize::from(pps.sps_id)].clone()?;
                            let mut br = BitReader::new(&nal.rbsp);
                            let slice =
                                SliceHeader::parse(&mut br, nal.nal_ref_idc, nal.nal_type, &sps, &pps)
                                    .ok()?;
                            slice_out = Some(HwDecodeParams::H264 {
                                sps,
                                pps,
                                slice,
                                dpb_slot_idx: 0,
                                ref_slots_l0: [0; 16],
                                ref_slots_l1: [0; 16],
                            });
                        }
                        _ => {}
                    }
                }
                slice_out
            }
            StreamVideoCodec::Vp9 => {
                let frames = parse_vp9_superframe(packet).ok()?;
                let first = frames.first()?;
                let mut br = BitReader::new(first);
                let hdr = Vp9UncompressedHeader::parse(&mut br, &[None; 8]).ok()?;
                Some(HwDecodeParams::Vp9 {
                    width: hdr.width,
                    height: hdr.height,
                    is_keyframe: hdr.is_keyframe,
                    profile: hdr.profile,
                    refresh_mask: hdr.refresh_frame_flags,
                    ref_indices: hdr.ref_frame_idx,
                })
            }
            StreamVideoCodec::Av1 => {
                let obus = parse_av1_obus(packet).ok()?;
                for obu in obus {
                    if obu.obu_type == ObuType::SequenceHeader {
                        if let Ok(seq) = Av1SequenceHeader::parse(obu.payload) {
                            self.hw_av1_seq = Some(seq);
                        }
                    } else if matches!(obu.obu_type, ObuType::Frame | ObuType::FrameHeader) {
                        let seq = self.hw_av1_seq.as_ref()?;
                        let mut br = BitReader::new(obu.payload);
                        let hdr = Av1FrameHeader::parse(&mut br, seq, &[None; 8]).ok()?;
                        return Some(HwDecodeParams::Av1 {
                            width: hdr.width,
                            height: hdr.height,
                            is_keyframe: hdr.frame_type == 0,
                            ten_bit: seq.color.bit_depth > 8,
                            refresh_mask: hdr.refresh_frame_flags,
                            ref_indices: hdr.ref_frame_idx,
                        });
                    }
                }
                None
            }
            StreamVideoCodec::Hevc => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::makepados_stream_encoder::MakepadOsStreamEncoder;
    use crate::stream_encoder::{StreamEncoderOs, StreamTile, StreamTuning, VideoStreamEncoderOptions};

    #[test]
    fn platform_video_makepados_encode_decode_buffer_recycle() {
        let width = 128u32;
        let height = 96u32;
        let opts = VideoStreamEncoderOptions {
            codec: StreamVideoCodec::H264,
            width,
            height,
            fps: 30,
            bitrate_kbps: 800,
            keyint: 10,
            low_latency: true,
            full_chroma: false,
            constrained_baseline: true,
        };
        let tile = StreamTile {
            engine: 0,
            x0: 0,
            y0: 0,
            source_height: height,
        };
        let mut enc = MakepadOsStreamEncoder::open(&opts, tile, StreamTuning::default())
            .expect("open MakepadOsStreamEncoder");
        let mut dec = MakepadOsStreamDecoder::new(StreamVideoCodec::H264, false)
            .expect("open MakepadOsStreamDecoder");

        assert!(MakepadOsStreamDecoder::decodes(StreamVideoCodec::H264));
        assert!(MakepadOsStreamDecoder::decodes(StreamVideoCodec::Vp9));
        assert!(MakepadOsStreamDecoder::decodes(StreamVideoCodec::Av1));
        assert_eq!(dec.hardware(), Some(false));

        let mut nv12 = vec![128u8; (width * height * 3 / 2) as usize];
        let mut decoded_count = 0usize;
        let mut out_frames = Vec::new();
        for i in 0..20i64 {
            let luma = (48 + (i as u8).wrapping_mul(8)) as u8;
            nv12[..(width * height) as usize].fill(luma);
            let pts = i * 333_333;
            let pkts = enc.encode_nv12(&nv12, pts).expect("encode frame");
            assert_eq!(pkts.len(), 1);
            for pkt in pkts {
                out_frames.clear();
                dec.push_packet_into(&pkt.data, pkt.pts_100ns, &mut out_frames)
                    .expect("decode frame");
                assert_eq!(out_frames.len(), 1);
                let frame = out_frames.pop().unwrap();
                assert_eq!((frame.width, frame.height), (width, height));
                assert_eq!(frame.pts_100ns, pts);
                assert_eq!(frame.nv12.len(), nv12.len());
                dec.recycle(frame.nv12);
                decoded_count += 1;
            }
        }
        assert_eq!(decoded_count, 20);
        assert!(
            dec.allocated_buffers() <= 3,
            "PictureBuffers recycling must keep allocated_buffers <= 3, got {}",
            dec.allocated_buffers()
        );
    }
}
