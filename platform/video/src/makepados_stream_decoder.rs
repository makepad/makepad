#![forbid(unsafe_code)]

//! Bare-metal MakepadOS streaming video decoder: a registered `HwVideoAccel` (NVDEC/RKVDEC) or
//! the host's hardware decoder session (`mkp_hwdec_*`) behind `makepad-platform-video`'s
//! `VideoStreamDecoder` contract. What decodes which codec is [`decode_path`]'s to say: every
//! codec only on hardware that takes it.

use crate::annex_b::{nal_unit_type, split_annex_b};
use crate::color::{VideoColor, VideoMatrix, VideoPrimaries, VideoRange, VideoTransfer};
use crate::makepados_hwdec::{self, HostHwDecError, HostHwDecFrameMeta, HostHwDecSession};
use crate::stream_decoder::{DecodedFrame, DecodedPicture, PictureBuffers, PictureStore};
use crate::stream_encoder::StreamVideoCodec;
use crate::VideoFileError;
use makepad_os_video_codec::bitstream::{parse_annex_b_nals, BitReader, NalUnitType};
use makepad_os_video_codec::h264::slice::{peek_slice_pps_id, SliceHeader};
use makepad_os_video_codec::h264::sps_pps::{Pps, Sps};
use makepad_os_video_codec::hw_accel::{HwDecodeJob, HwDecodeParams, HwDecodedPicture, HwVideoAccel};
use makepad_os_video_codec::vp9_av1::{av1::parse_av1_obus, ObuType};
use makepad_os_video_codec::{ColorMatrix, FrameColorInfo, VideoCodecId};
use std::sync::{Arc, Mutex, RwLock};

pub type HwAccelFactory = fn() -> Box<dyn HwVideoAccel>;

static HW_ACCEL_FACTORY: RwLock<Option<HwAccelFactory>> = RwLock::new(None);

/// Register the platform's hardware video accelerator factory (NVIDIA NVDEC/NVENC or RK3399 RKVDEC).
/// Called once during MakepadOS driver bring-up by `relax_host`.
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

/// What decodes one codec here, best first.
struct DecodePath {
    /// The registered in-process accelerator.
    accel: Option<Box<dyn HwVideoAccel>>,
    /// The host has a hardware decoder session for it.
    host: bool,
}

/// The one answer to whether and how `codec` decodes here: the capability report and opening a
/// decoder both come from it. `None`: no hardware here decodes it.
fn decode_path(codec: StreamVideoCodec) -> Option<DecodePath> {
    let accel = match codec {
        StreamVideoCodec::H264 => create_registered_hw_accel().filter(|hw| hw.caps().decode_h264),
        // The codec crate's VP9 and AV1 decoders make one flat colour of each block, and its header
        // parsers cannot describe a real stream's later frames to the accelerator, whose jobs have
        // no H.265 at all. The host's session reads the stream itself.
        StreamVideoCodec::Hevc | StreamVideoCodec::Vp9 | StreamVideoCodec::Av1 => None,
    };
    let host = accel.is_none() && makepados_hwdec::supports(codec);
    (accel.is_some() || host).then_some(DecodePath { accel, host })
}

pub struct MakepadOsStreamDecoder {
    hw: Option<Arc<Mutex<Box<dyn HwVideoAccel>>>>,
    host_hw: Option<HostHwDecSession>,
    buffers: PictureBuffers,
    use_gpu: bool,
    codec: StreamVideoCodec,
    // Lightweight parameter-set cache for stateless HW decode job construction.
    hw_sps: [Option<Sps>; 32],
    hw_pps: [Option<Pps>; 256],
    host_resync: HostResync,
}

const DEFAULT_HWDEC_BUF_CAP: usize = 64 * 1024;

/// Key pictures the host session fails in a row before it counts as gone.
const HOST_KEY_FAULTS_FATAL: u8 = 3;

/// The host session after it dropped an access unit: the pictures that predict from what the
/// hardware lost wait for the next key picture.
#[derive(Clone, Copy, Debug, Default)]
struct HostResync {
    awaiting_key: bool,
    /// Key pictures failed in a row.
    failed_keys: u8,
}

/// Whether the packet's picture decodes alone (`Some(true)`: IDR, IRAP, key frame) or predicts
/// from earlier pictures (`Some(false)`); `None` when it carries no picture (parameter sets).
fn key_picture(codec: StreamVideoCodec, packet: &[u8]) -> Option<bool> {
    match codec {
        // The access unit's first slice: IDR (5), or another (1 to 4).
        StreamVideoCodec::H264 => split_annex_b(packet).into_iter().find_map(|nal| match nal_unit_type(nal) {
            5 => Some(true),
            1..=4 => Some(false),
            _ => None,
        }),
        // Units 0 to 31 carry slices; the random access points (BLA, IDR, CRA) are 16 to 23.
        StreamVideoCodec::Hevc => split_annex_b(packet).into_iter().find_map(|nal| {
            let kind = (nal[0] >> 1) & 0x3f;
            (kind < 32).then_some((16..=23).contains(&kind))
        }),
        // The first frame's uncompressed header: frame marker 2, the profile bits (profile 3 adds a
        // reserved bit), show_existing_frame, then frame_type 0 for a key frame.
        StreamVideoCodec::Vp9 => {
            let header = *packet.first()?;
            if header >> 6 != 2 {
                return None;
            }
            let show_existing_bit = if (header >> 4) & 3 == 3 { 2 } else { 3 };
            Some((header >> (show_existing_bit - 1)) & 3 == 0)
        }
        // The temporal unit's first frame header: show_existing_frame 0 and frame_type KEY_FRAME (0),
        // or any frame of a reduced still picture header.
        StreamVideoCodec::Av1 => {
            let mut reduced_still = false;
            parse_av1_obus(packet).ok()?.into_iter().find_map(|obu| match obu.obu_type {
                ObuType::SequenceHeader => {
                    reduced_still = obu.payload.first().is_some_and(|b| b & 0x08 != 0);
                    None
                }
                ObuType::FrameHeader | ObuType::Frame => Some(reduced_still || obu.payload.first().is_some_and(|b| b & 0xe0 == 0)),
                _ => None,
            })
        }
    }
}

fn host_hw_emit_frame(
    meta: HostHwDecFrameMeta,
    nv12: Vec<u8>,
    out: &mut Vec<DecodedFrame>,
) {
    out.push(DecodedFrame {
        width: meta.width,
        height: meta.height,
        nv12,
        pts_100ns: meta.pts_100ns,
        gpu: None,
        color: meta.video_color(),
    });
}

fn host_hw_decode_step(
    host_hw: &mut HostHwDecSession,
    packet: &[u8],
    pts_100ns: i64,
    buffers: &mut PictureBuffers,
    out: &mut Vec<DecodedFrame>,
) -> Result<(), HostHwDecError> {
    let mut nv12 = buffers.take();
    let want = host_hw.last_nv12_bytes().max(DEFAULT_HWDEC_BUF_CAP);
    if nv12.capacity() < want {
        nv12.reserve(want - nv12.len());
    }
    let first = match host_hw.decode(packet, pts_100ns, &mut nv12) {
        Ok(m) => m,
        Err(HostHwDecError::BufferTooSmall { required_bytes }) => {
            let need = required_bytes.max(want);
            if nv12.capacity() < need {
                nv12.reserve(need - nv12.len());
            }
            // Retry with empty slice to pop the retained frame without re-decoding.
            match host_hw.decode(&[], 0, &mut nv12) {
                Ok(m) => m,
                Err(e) => {
                    buffers.recycle(nv12);
                    return Err(e);
                }
            }
        }
        Err(e) => {
            buffers.recycle(nv12);
            return Err(e);
        }
    };
    let Some(meta) = first else {
        buffers.recycle(nv12);
        return Ok(());
    };
    host_hw_emit_frame(meta, nv12, out);

    // Drain any additional frames released into the ready queue (e.g., reorder drain on IDR).
    loop {
        let mut extra = buffers.take();
        let want = host_hw.last_nv12_bytes().max(DEFAULT_HWDEC_BUF_CAP);
        if extra.capacity() < want {
            extra.reserve(want - extra.len());
        }
        let next = match host_hw.decode(&[], 0, &mut extra) {
            Ok(m) => m,
            Err(HostHwDecError::BufferTooSmall { required_bytes }) => {
                if extra.capacity() < required_bytes {
                    extra.reserve(required_bytes - extra.len());
                }
                match host_hw.decode(&[], 0, &mut extra) {
                    Ok(m) => m,
                    Err(_) => {
                        buffers.recycle(extra);
                        break;
                    }
                }
            }
            Err(_) => {
                buffers.recycle(extra);
                break;
            }
        };
        let Some(meta) = next else {
            buffers.recycle(extra);
            break;
        };
        host_hw_emit_frame(meta, extra, out);
    }
    Ok(())
}

fn host_hw_flush_all(
    host_hw: &mut HostHwDecSession,
    buffers: &mut PictureBuffers,
    out: &mut Vec<DecodedFrame>,
) {
    loop {
        let mut nv12 = buffers.take();
        let want = host_hw.last_nv12_bytes().max(DEFAULT_HWDEC_BUF_CAP);
        if nv12.capacity() < want {
            nv12.reserve(want - nv12.len());
        }
        let next = match host_hw.flush(&mut nv12) {
            Ok(m) => m,
            Err(HostHwDecError::BufferTooSmall { required_bytes }) => {
                if nv12.capacity() < required_bytes {
                    nv12.reserve(required_bytes - nv12.len());
                }
                match host_hw.flush(&mut nv12) {
                    Ok(m) => m,
                    Err(_) => {
                        buffers.recycle(nv12);
                        break;
                    }
                }
            }
            Err(_) => {
                buffers.recycle(nv12);
                break;
            }
        };
        let Some(meta) = next else {
            buffers.recycle(nv12);
            break;
        };
        host_hw_emit_frame(meta, nv12, out);
    }
}

impl MakepadOsStreamDecoder {
    pub fn decodes(codec: StreamVideoCodec) -> bool {
        decode_path(codec).is_some()
    }

    pub fn new(codec: StreamVideoCodec, gpu: bool) -> Result<Self, VideoFileError> {
        let Some(path) = decode_path(codec) else {
            return Err(VideoFileError::new(format!("MakepadOS stream decoder: {codec:?} is not supported here")));
        };
        let host_hw = if path.host { HostHwDecSession::open(codec) } else { None };
        if path.accel.is_none() && host_hw.is_none() {
            return Err(VideoFileError::new(format!(
                "MakepadOS stream decoder: the hardware {codec:?} decoder did not open"
            )));
        }
        Ok(Self {
            hw: path.accel.map(|b| Arc::new(Mutex::new(b))),
            host_hw,
            buffers: PictureBuffers::default(),
            use_gpu: gpu,
            codec,
            hw_sps: std::array::from_fn(|_| None),
            hw_pps: std::array::from_fn(|_| None),
            host_resync: HostResync::default(),
        })
    }

    pub fn name(&self) -> String {
        if let Some(hw) = &self.hw {
            if let Ok(g) = hw.lock() {
                return format!("makepados-hw-{:?}-{:?}", g.caps().backend, self.codec);
            }
        }
        if let Some(host_hw) = &self.host_hw {
            return format!("makepados-hw-{}-{:?}", host_hw.name(), self.codec);
        }
        format!("makepados-none-{:?}", self.codec)
    }

    pub fn hardware(&self) -> Option<bool> {
        Some(self.hw.is_some() || self.host_hw.is_some())
    }

    pub fn push_packet_into(
        &mut self,
        packet: &[u8],
        pts_100ns: i64,
        out: &mut Vec<DecodedFrame>,
    ) -> Result<(), VideoFileError> {
        // The host's hardware decoder session, while it takes the stream.
        if let Some(host_hw) = self.host_hw.as_mut() {
            let resyncing = self.host_resync.awaiting_key;
            let key = if resyncing { key_picture(self.codec, packet) } else { None };
            if resyncing && key == Some(false) {
                // Its reference pictures went with the dropped access unit.
                return Ok(());
            }
            return match host_hw_decode_step(host_hw, packet, pts_100ns, &mut self.buffers, out) {
                Ok(()) => {
                    if key == Some(true) {
                        self.host_resync = HostResync::default();
                    }
                    Ok(())
                }
                Err(e) => {
                    let key = if resyncing { key } else { key_picture(self.codec, packet) };
                    Err(self.host_fault(e, key == Some(true)))
                }
            };
        }

        // The registered in-process accelerator.
        let Some(hw_arc) = self.hw.as_ref().cloned() else {
            return Err(VideoFileError::new(format!(
                "MakepadOS stream decoder: nothing decodes {:?} any longer",
                self.codec
            )));
        };
        // A packet of parameter sets alone has no picture to decode.
        let Some(params) = self.build_hw_params(packet)? else { return Ok(()) };
        let job = HwDecodeJob {
            codec: VideoCodecId::H264,
            pts_100ns,
            bitstream: packet,
            params,
        };
        let hw_err = |e| VideoFileError::new(format!("MakepadOS hardware decode of {:?}: {e}", self.codec));
        let mut hw = hw_arc
            .lock()
            .map_err(|_| VideoFileError::new("HW video accel lock poisoned"))?;
        let zero_copy = hw.caps().zero_copy_layout.is_some();
        let Some(pic) = hw.submit_decode(&job).map_err(hw_err)? else { return Ok(()) };
        let color = map_color(pic.color);
        if self.use_gpu && zero_copy {
            let (handle, width, height, pts) = (pic.surface_handle, pic.width, pic.height, pic.pts_100ns);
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
        }
        let mut nv12 = self.buffers.take();
        let read = hw.readback_nv12(&pic, &mut nv12);
        hw.release_dpb_slot(pic.dpb_slot_token, 0);
        if let Err(e) = read {
            self.buffers.recycle(nv12);
            return Err(hw_err(e));
        }
        out.push(DecodedFrame {
            width: pic.width,
            height: pic.height,
            nv12,
            pts_100ns: pic.pts_100ns,
            gpu: None,
            color,
        });
        Ok(())
    }

    /// The host dropped an access unit: the session waits for the next key picture, unless the
    /// fault is one the host does not recover from or key pictures keep failing.
    fn host_fault(&mut self, e: HostHwDecError, key: bool) -> VideoFileError {
        let (codec, failed_keys) = (self.codec, self.host_resync.failed_keys + u8::from(key));
        if e.recoverable() && failed_keys < HOST_KEY_FAULTS_FATAL {
            eprintln!("[hwdec] {codec:?}: access unit dropped ({e:?}); resuming at the next key picture");
            self.host_resync = HostResync { awaiting_key: true, failed_keys };
            return VideoFileError::new(format!("MakepadOS hardware decode of {codec:?}: {e:?}; resuming at the next key picture"));
        }
        // An unsupported stream feature (e.g. 10-bit or interlaced), a decoder that is gone, or
        // key pictures that keep failing: the session ends.
        eprintln!("[hwdec] {codec:?}: session closed ({e:?}, {failed_keys} key pictures failed in a row)");
        self.host_hw = None;
        self.host_resync = HostResync::default();
        VideoFileError::new(format!("MakepadOS hardware decode of {codec:?}: {e:?}"))
    }

    /// The host's H.264 session puts its pictures in order within the push: at an IDR those still
    /// waiting come out, or are dropped (`no_output_of_prior_pics_flag`).
    pub fn settles_earlier(&self, packet: &[u8]) -> bool {
        self.host_hw.is_some() && self.codec == StreamVideoCodec::H264 && key_picture(self.codec, packet) == Some(true)
    }

    pub fn ready_into(&mut self, _out: &mut Vec<DecodedFrame>) -> Result<(), VideoFileError> {
        Ok(())
    }

    pub fn flush_into(&mut self, out: &mut Vec<DecodedFrame>) -> Result<(), VideoFileError> {
        if let Some(host_hw) = self.host_hw.as_mut() {
            host_hw_flush_all(host_hw, &mut self.buffers, out);
        }
        Ok(())
    }

    pub fn recycle(&mut self, nv12: Vec<u8>) {
        self.buffers.recycle(nv12);
    }

    pub fn allocated_buffers(&self) -> u64 {
        self.buffers.allocated
    }

    /// The job parameters of the packet's last slice, with the parameter sets it names. `None`: the
    /// packet has no slice (parameter sets alone, which are kept for the slices after them).
    fn build_hw_params(&mut self, packet: &[u8]) -> Result<Option<HwDecodeParams>, VideoFileError> {
        let bad = |what: &str| VideoFileError::new(format!("MakepadOS H.264 slice header: {what}"));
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
                            let pps_id = peek_slice_pps_id(&nal.rbsp).map_err(|e| bad(&e.to_string()))?;
                            let pps = self.hw_pps[usize::from(pps_id)].clone().ok_or_else(|| bad("no PPS before it"))?;
                            let sps = self.hw_sps[usize::from(pps.sps_id)].clone().ok_or_else(|| bad("no SPS before it"))?;
                            let mut br = BitReader::new(&nal.rbsp);
                            let slice = SliceHeader::parse(&mut br, nal.nal_ref_idc, nal.nal_type, &sps, &pps)
                                .map_err(|e| bad(&e.to_string()))?;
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
                Ok(slice_out)
            }
            StreamVideoCodec::Hevc | StreamVideoCodec::Vp9 | StreamVideoCodec::Av1 => Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_video_codec::bitstream::BitWriter;
    use makepad_os_video_codec::h264::slice::SliceType;

    /// A 64x64 Baseline SPS and PPS (`with_sets`) and an IDR I-slice header naming PPS 0.
    fn h264_idr(with_sets: bool) -> Vec<u8> {
        let mut out = Vec::new();
        if with_sets {
            let mut sps = BitWriter::new();
            sps.write_bits(66, 8); // profile_idc: Baseline
            sps.write_bits(0xc0, 8); // constraint_set0/1
            sps.write_bits(30, 8); // level 3.0
            for ue in [0, 0, 2, 1] { sps.write_ue(ue); } // sps_id, log2_max_frame_num-4, poc type 2, max refs
            sps.write_bit(0); // gaps
            sps.write_ue(3); // 4 macroblocks wide
            sps.write_ue(3); // 4 macroblocks high
            for bit in [1, 1, 0, 0] { sps.write_bit(bit); } // frame_mbs_only, direct_8x8, crop, vui
            sps.write_rbsp_trailing_bits();
            sps.finish_annex_b_nal(3, 7, &mut out);
            let mut pps = BitWriter::new();
            for ue in [0, 0] { pps.write_ue(ue); } // pps_id, sps_id
            for bit in [0, 0] { pps.write_bit(bit); } // CAVLC, bottom_field_pic_order
            for ue in [0, 0, 0] { pps.write_ue(ue); } // slice groups, refs l0 / l1
            pps.write_bit(0); // weighted_pred
            pps.write_bits(0, 2); // weighted_bipred
            for se in [0, 0, 0] { pps.write_se(se); } // pic_init_qp/qs, chroma_qp_offset
            for bit in [1, 0, 0] { pps.write_bit(bit); } // deblocking control, constrained intra, redundant
            pps.write_rbsp_trailing_bits();
            pps.finish_annex_b_nal(3, 8, &mut out);
        }
        let mut slice = BitWriter::new();
        for ue in [0, 7, 0] { slice.write_ue(ue); } // first_mb, I slice, pps_id
        slice.write_bits(0, 4); // frame_num
        slice.write_ue(0); // idr_pic_id
        for bit in [0, 0] { slice.write_bit(bit); } // no_output_of_prior_pics, long_term_reference
        slice.write_se(0); // slice_qp_delta
        slice.write_ue(1); // deblocking off
        slice.write_rbsp_trailing_bits();
        slice.finish_annex_b_nal(3, 5, &mut out);
        out
    }

    /// The accelerator's job comes from the headers alone: parameter sets wait for their slices, and
    /// a slice without them is an error, never a picture made some other way.
    #[test]
    fn makepados_hw_params_come_from_parsed_headers() {
        let mut dec = MakepadOsStreamDecoder {
            hw: None,
            host_hw: None,
            buffers: PictureBuffers::default(),
            use_gpu: false,
            codec: StreamVideoCodec::H264,
            hw_sps: std::array::from_fn(|_| None),
            hw_pps: std::array::from_fn(|_| None),
            host_resync: HostResync::default(),
        };
        let err = dec.build_hw_params(&h264_idr(false)).unwrap_err();
        assert!(err.to_string().contains("no PPS"), "{err}");
        let idr = h264_idr(true);
        let sets = &idr[..idr.windows(5).rposition(|w| w == [0, 0, 0, 1, 0x65]).unwrap()];
        assert!(dec.build_hw_params(sets).unwrap().is_none(), "parameter sets alone");
        let Some(HwDecodeParams::H264 { sps, slice, .. }) = dec.build_hw_params(&h264_idr(false)).unwrap() else {
            panic!("an H.264 job")
        };
        assert_eq!((sps.pic_width_in_mbs, sps.pic_height_in_map_units, slice.idr_pic_id, slice.slice_qp), (4, 4, Some(0), 26));
        assert!(dec.push_packet_into(&idr, 0, &mut Vec::new()).unwrap_err().to_string().contains("nothing decodes"));

        // A non-reference B slice: its direct mode, list sizes and per-list reordering.
        let mut b = BitWriter::new();
        for ue in [0, 6, 0] { b.write_ue(ue); } // first_mb, B slice, pps_id
        b.write_bits(3, 4); // frame_num
        for bit in [0, 1] { b.write_bit(bit); } // temporal direct, num_ref_idx override
        for ue in [1, 0] { b.write_ue(ue); } // two L0 references, one L1
        b.write_bit(0); // L0 in its initial order
        b.write_bit(1); // L1 reordered
        for ue in [0, 1, 3] { b.write_ue(ue); } // abs_diff_pic_num_minus1 = 1, end
        b.write_se(2); // slice_qp_delta
        b.write_ue(1); // deblocking off
        b.write_rbsp_trailing_bits();
        let mut packet = Vec::new();
        b.finish_annex_b_nal(0, 1, &mut packet);
        assert_eq!(key_picture(StreamVideoCodec::H264, &packet), Some(false));
        let Some(HwDecodeParams::H264 { slice, .. }) = dec.build_hw_params(&packet).unwrap() else {
            panic!("an H.264 job")
        };
        assert_eq!(slice.slice_type, SliceType::B);
        assert_eq!((slice.frame_num, slice.idr_pic_id, slice.slice_qp), (3, None, 28));
        assert_eq!((slice.direct_spatial_mv_pred, slice.num_ref_idx_l0, slice.num_ref_idx_l1), (false, 2, 1));
        assert_eq!((slice.ref_mod_l0.len(), slice.ref_mod_l1.len()), (0, 1));
    }

    #[cfg(not(makepad_os))]
    mod mock {
        use super::*;
        use crate::makepados_hwdec::test_hook::{self, TestHwDecHost};
        use crate::makepados_hwdec::{codec_code, codec_mask_bit, HostHwDecCaps};
        use std::collections::VecDeque;

        /// What the mock host saw: the sessions it closed, the time of each packet that reached its
        /// hardware, and the faults the next packets meet.
        #[derive(Default)]
        pub(super) struct MockLog {
            pub(super) closed: usize,
            pub(super) decoded: Vec<i64>,
            pub(super) faults: VecDeque<HostHwDecError>,
        }

        /// A host whose hardware decodes `codec` alone, or refuses every stream of it.
        struct MockHost {
            codec: StreamVideoCodec,
            log: Arc<Mutex<MockLog>>,
            fail_unsupported: bool,
            queue: VecDeque<(HostHwDecFrameMeta, Vec<u8>)>,
        }

        /// Installs the mock host until the guard goes, with what it sees.
        pub(super) fn install(codec: StreamVideoCodec, fail_unsupported: bool) -> (HookGuard, Arc<Mutex<MockLog>>) {
            let log = Arc::new(Mutex::new(MockLog::default()));
            let host = MockHost { codec, log: Arc::clone(&log), fail_unsupported, queue: VecDeque::new() };
            test_hook::install(Some(Box::new(host)));
            (HookGuard, log)
        }

        impl TestHwDecHost for MockHost {
            fn caps(&self) -> Option<HostHwDecCaps> {
                Some(HostHwDecCaps {
                    kind: 8,
                    codec_mask: codec_mask_bit(self.codec),
                    max_width: 3840,
                    max_height: 2160,
                    flags: 0,
                    name: String::from("MockHwDec"),
                })
            }
            fn open(&mut self, codec: u32) -> Result<u64, i32> {
                if codec == codec_code(self.codec) { Ok(1) } else { Err(-95) }
            }
            fn decode(
                &mut self,
                _session: u64,
                pkt: &[u8],
                pts_100ns: i64,
                out_cap: usize,
                out: &mut Vec<u8>,
            ) -> Result<Option<HostHwDecFrameMeta>, HostHwDecError> {
                if self.fail_unsupported {
                    return Err(HostHwDecError::Unsupported);
                }
                if !pkt.is_empty() {
                    let mut log = self.log.lock().unwrap();
                    log.decoded.push(pts_100ns);
                    if let Some(fault) = log.faults.pop_front() {
                        return Err(fault);
                    }
                    // Simulate a 320x240 NV12 frame (> DEFAULT_HWDEC_BUF_CAP = 64 KiB) so the
                    // first call exercises `-ENOSPC` resize retry without re-decoding.
                    let (w, h) = (320u32, 240u32);
                    let nv12 = vec![0x66u8; (w * h * 3 / 2) as usize];
                    let meta = HostHwDecFrameMeta {
                        width: w,
                        height: h,
                        pts_100ns,
                        matrix: 1,
                        full_range: 0,
                        nv12_bytes: nv12.len() as u32,
                        decode_us: 250,
                    };
                    self.queue.push_back((meta, nv12));
                }
                let Some((_, data)) = self.queue.front() else {
                    return Ok(None);
                };
                if out_cap < data.len() {
                    return Err(HostHwDecError::BufferTooSmall { required_bytes: data.len() });
                }
                let (meta, data) = self.queue.pop_front().unwrap();
                out.extend_from_slice(&data);
                Ok(Some(meta))
            }
            fn flush(
                &mut self,
                _session: u64,
                out_cap: usize,
                out: &mut Vec<u8>,
            ) -> Result<Option<HostHwDecFrameMeta>, HostHwDecError> {
                self.decode(1, &[], 0, out_cap, out)
            }
            fn close(&mut self, _session: u64) {
                self.log.lock().unwrap().closed += 1;
            }
        }

        // Guard ensures test hook is always cleared even if an assertion fails.
        pub(super) struct HookGuard;
        impl Drop for HookGuard {
            fn drop(&mut self) {
                test_hook::install(None);
            }
        }
    }

    #[cfg(not(makepad_os))]
    #[test]
    fn platform_video_makepados_hwdec_roundtrip_and_buffer_reuse() {
        // Hardware decode round-trip with `BufferTooSmall` resize, buffer reuse, and drop-close.
        let (_guard, log) = mock::install(StreamVideoCodec::H264, false);
        {
            let mut dec = MakepadOsStreamDecoder::new(StreamVideoCodec::H264, false).unwrap();
            assert_eq!(dec.hardware(), Some(true));
            assert!(dec.name().contains("makepados-hw-MockHwDec"));
            let mut out = Vec::new();
            for i in 0..5i64 {
                out.clear();
                dec.push_packet_into(&[0, 0, 0, 1, 0x65, 0x88], i * 333_333, &mut out).unwrap();
                assert_eq!(out.len(), 1);
                let frame = out.pop().unwrap();
                assert_eq!((frame.width, frame.height, frame.pts_100ns), (320, 240, i * 333_333));
                assert_eq!(frame.nv12.len(), 320 * 240 * 3 / 2);
                dec.recycle(frame.nv12);
            }
            assert!(dec.allocated_buffers() <= 3);
        }
        assert_eq!(log.lock().unwrap().closed, 1);
    }

    /// Every codec decodes on hardware that says it can, or not at all: there is no software H.264
    /// decoder, and the packets the codec crate's own VP9 and AV1 decoders make a flat picture of
    /// are refused as a real stream's would be.
    #[cfg(not(makepad_os))]
    #[test]
    fn makepados_decodes_every_codec_on_real_hardware_or_not_at_all() {
        use makepad_os_video_codec::vp9_av1::{av1::encode_av1_keyframe_dc, vp9::encode_vp9_keyframe_dc};
        use makepad_os_video_codec::SwVideoDecoder;

        let flat = [
            (StreamVideoCodec::Vp9, VideoCodecId::Vp9, encode_vp9_keyframe_dc(128, 64, 90, 110, 140)),
            (StreamVideoCodec::Av1, VideoCodecId::Av1, encode_av1_keyframe_dc(128, 64, 90, 110, 140)),
        ];
        for (codec, id, packet) in &flat {
            let mut made = Vec::new();
            SwVideoDecoder::new(*id).unwrap().decode_packet(packet, 0, &mut Vec::new, &mut made).unwrap();
            assert_eq!(made.len(), 1, "{codec:?}: the codec crate does make a picture of this packet");
        }
        assert!(SwVideoDecoder::new(VideoCodecId::H264).is_none());
        let packets = flat.map(|(codec, _, packet)| (codec, packet)).into_iter().chain([
            (StreamVideoCodec::H264, h264_idr(true)),
            (StreamVideoCodec::Hevc, vec![0, 0, 1, 0x28, 0x01, 0xaf]),
        ]);
        for (codec, packet) in packets {
            assert!(!MakepadOsStreamDecoder::decodes(codec), "{codec:?} without hardware");
            let refused = MakepadOsStreamDecoder::new(codec, false).err().expect("no decoder opens");
            assert!(refused.to_string().contains("not supported"), "{refused}");

            let (guard, log) = mock::install(codec, false);
            assert!(MakepadOsStreamDecoder::decodes(codec), "{codec:?} on hardware that takes it");
            let mut dec = MakepadOsStreamDecoder::new(codec, false).unwrap();
            let mut out = Vec::new();
            dec.push_packet_into(&packet, 7, &mut out).unwrap();
            assert_eq!((dec.hardware(), out.len(), out[0].width, out[0].pts_100ns), (Some(true), 1, 320, 7));
            drop((dec, guard));
            assert_eq!(log.lock().unwrap().closed, 1);

            let (_guard, log) = mock::install(codec, true);
            let mut dec = MakepadOsStreamDecoder::new(codec, false).unwrap();
            out.clear();
            for _ in 0..2 {
                assert!(dec.push_packet_into(&packet, 0, &mut out).is_err(), "{codec:?}: no flat picture after a hardware error");
            }
            dec.flush_into(&mut out).unwrap();
            assert!(out.is_empty());
            assert_eq!((dec.hardware(), log.lock().unwrap().closed), (Some(false), 1));
        }
    }

    /// Each codec's key pictures, the pictures that predict from earlier ones, and packets of no
    /// picture.
    #[test]
    fn makepados_key_pictures_of_each_codec() {
        use makepad_os_video_codec::vp9_av1::{av1::encode_av1_keyframe_dc, vp9::encode_vp9_keyframe_dc};

        let idr = h264_idr(true);
        let sets = &idr[..idr.windows(5).rposition(|w| w == [0, 0, 0, 1, 0x65]).unwrap()];
        let cases: [(StreamVideoCodec, &[u8], Option<bool>); 13] = [
            (StreamVideoCodec::H264, &idr, Some(true)),
            (StreamVideoCodec::H264, &[0, 0, 0, 1, 0x41, 0x9a], Some(false)),
            (StreamVideoCodec::H264, sets, None),
            (StreamVideoCodec::Hevc, &[0, 0, 0, 1, 0x40, 0x01, 0x0c, 0, 0, 1, 0x26, 0x01, 0xaf], Some(true)),
            (StreamVideoCodec::Hevc, &[0, 0, 1, 0x02, 0x01, 0xd0], Some(false)),
            (StreamVideoCodec::Hevc, &[0, 0, 1, 0x40, 0x01, 0x0c], None),
            (StreamVideoCodec::Vp9, &encode_vp9_keyframe_dc(64, 64, 90, 110, 140), Some(true)),
            (StreamVideoCodec::Vp9, &[0x84, 0], Some(false)),
            (StreamVideoCodec::Vp9, &[0x88], Some(false)),
            (StreamVideoCodec::Av1, &encode_av1_keyframe_dc(64, 64, 90, 110, 140), Some(true)),
            (StreamVideoCodec::Av1, &[0x12, 0x00, 0x32, 0x01, 0x10], Some(true)),
            (StreamVideoCodec::Av1, &[0x12, 0x00, 0x32, 0x01, 0x20], Some(false)),
            (StreamVideoCodec::Av1, &[0x12, 0x00], None),
        ];
        for (codec, packet, key) in cases {
            assert_eq!(key_picture(codec, packet), key, "{codec:?} {packet:02x?}");
        }
    }

    /// A fault the host recovers from drops one access unit: the session stays, the pictures that
    /// predict from it never reach the hardware, and the next key picture decodes. A decoder that
    /// is gone, or key pictures that keep failing, close the session.
    #[cfg(not(makepad_os))]
    #[test]
    fn makepados_host_fault_resyncs_at_the_next_key_picture() {
        let (idr, delta) = (h264_idr(true), [0, 0, 0, 1, 0x41, 0x9a]);
        let (_guard, log) = mock::install(StreamVideoCodec::H264, false);
        let mut dec = MakepadOsStreamDecoder::new(StreamVideoCodec::H264, false).unwrap();
        let mut out = Vec::new();
        dec.push_packet_into(&idr, 0, &mut out).unwrap();
        log.lock().unwrap().faults.extend([HostHwDecError::Io(-5), HostHwDecError::InputTooLarge]);
        let err = dec.push_packet_into(&delta, 1, &mut out).unwrap_err();
        assert!(err.to_string().contains("Io(-5)"), "{err}");
        for pts in 2..4 {
            dec.push_packet_into(&delta, pts, &mut out).unwrap();
        }
        // A key picture the hardware drops as well: the next one decodes.
        assert!(dec.push_packet_into(&idr, 4, &mut out).is_err());
        dec.push_packet_into(&delta, 5, &mut out).unwrap();
        dec.push_packet_into(&idr, 6, &mut out).unwrap();
        dec.push_packet_into(&delta, 7, &mut out).unwrap();
        assert_eq!(log.lock().unwrap().decoded, [0, 1, 4, 6, 7], "what predicts from a dropped unit never reaches the hardware");
        assert_eq!(out.iter().map(|f| f.pts_100ns).collect::<Vec<_>>(), [0, 6, 7]);
        assert_eq!((dec.hardware(), log.lock().unwrap().closed), (Some(true), 0), "the session stays");

        // Key pictures that keep failing close the session.
        log.lock().unwrap().faults.extend([HostHwDecError::Io(-5); 3]);
        for (round, pts) in [8, 10, 12].into_iter().enumerate() {
            assert!(dec.push_packet_into(&idr, pts, &mut out).is_err());
            assert_eq!(dec.push_packet_into(&delta, pts + 1, &mut out).is_ok(), round < 2, "dropped until the session closes");
        }
        assert_eq!((dec.hardware(), log.lock().unwrap().closed), (Some(false), 1));
        assert!(dec.push_packet_into(&idr, 14, &mut out).unwrap_err().to_string().contains("nothing decodes"));
        drop(dec);

        // A decoder that is gone closes the session at once.
        let mut dec = MakepadOsStreamDecoder::new(StreamVideoCodec::H264, false).unwrap();
        dec.push_packet_into(&idr, 20, &mut out).unwrap();
        log.lock().unwrap().faults.push_back(HostHwDecError::Io(-19));
        assert!(dec.push_packet_into(&delta, 21, &mut out).is_err());
        assert_eq!((dec.hardware(), log.lock().unwrap().closed), (Some(false), 2));

        // The host drops a B picture, then its recovery fails: the next key picture closes the session.
        let mut dec = MakepadOsStreamDecoder::new(StreamVideoCodec::H264, false).unwrap();
        dec.push_packet_into(&idr, 30, &mut out).unwrap();
        log.lock().unwrap().faults.extend([HostHwDecError::Io(-5), HostHwDecError::Io(-19)]);
        let b = [0, 0, 0, 1, 0x01, 0x9e];
        assert!(dec.push_packet_into(&b, 31, &mut out).unwrap_err().to_string().contains("next key picture"));
        dec.push_packet_into(&b, 32, &mut out).unwrap();
        assert_eq!(dec.hardware(), Some(true));
        assert!(dec.push_packet_into(&idr, 33, &mut out).unwrap_err().to_string().contains("Io(-19)"));
        assert_eq!((dec.hardware(), log.lock().unwrap().closed), (Some(false), 3));
    }
}
