#![forbid(unsafe_code)]

//! Bare-metal MakepadOS streaming video encoder bridging `makepad-os-video-codec`
//! (`H264BaselineEncoder` + optional registered `HwVideoAccel` for NVENC/VEPU) to
//! `makepad-platform-video`'s `StreamEncoderOs` contract.

use crate::makepados_stream_decoder::create_registered_hw_accel;
use crate::stream_encoder::{
    EncodedPacket, EncoderCaps, StreamEncoderOs, StreamTile, StreamTuning, StreamVideoCodec,
    VideoStreamEncoderOptions,
};
use crate::surface::{GpuCompletion, SurfaceHandle};
use crate::VideoFileError;
use makepad_os_video_codec::hw_accel::HwVideoAccel;
use makepad_os_video_codec::{FrameColorInfo, H264BaselineEncoder, H264EncodeConfig};

pub struct MakepadOsStreamEncoder {
    sw: H264BaselineEncoder,
    hw: Option<Box<dyn HwVideoAccel>>,
    width: u32,
    height: u32,
    bitrate_kbps: u32,
    force_idr_hw: bool,
}

impl StreamEncoderOs for MakepadOsStreamEncoder {
    fn caps() -> EncoderCaps {
        EncoderCaps {
            engines: 1,
            tiles: false,
            full_chroma: false,
            hevc: false,
        }
    }

    fn max_size(codec: StreamVideoCodec, full_chroma: bool) -> Option<[u32; 2]> {
        if codec == StreamVideoCodec::H264 && !full_chroma {
            Some([1920, 1080])
        } else {
            None
        }
    }

    fn open(
        options: &VideoStreamEncoderOptions,
        _tile: StreamTile,
        _tuning: StreamTuning,
    ) -> Result<Self, VideoFileError> {
        if options.codec != StreamVideoCodec::H264 {
            return Err(VideoFileError::new(format!(
                "MakepadOS stream encoder supports H.264 only (requested {:?})",
                options.codec
            )));
        }
        if options.full_chroma {
            return Err(VideoFileError::new(
                "MakepadOS stream encoder does not support 4:4:4 full_chroma",
            ));
        }
        let cfg = H264EncodeConfig {
            width: options.width,
            height: options.height,
            fps: options.fps,
            bitrate_kbps: options.bitrate_kbps.clamp(64, 12_000),
            keyint: options.keyint,
            min_qp: 18,
            max_qp: 44,
            color: FrameColorInfo::default(),
        };
        let sw = H264BaselineEncoder::new(cfg)
            .map_err(|e| VideoFileError::new(format!("MakepadOS H.264 encoder open: {e}")))?;
        let hw = create_registered_hw_accel().filter(|h| h.caps().encode_h264);
        Ok(Self {
            sw,
            hw,
            width: options.width,
            height: options.height,
            bitrate_kbps: cfg.bitrate_kbps,
            force_idr_hw: true,
        })
    }

    fn encode_surface(
        &mut self,
        _surface: &SurfaceHandle,
        _tile: StreamTile,
        _ready: &GpuCompletion,
        _pts_100ns: i64,
    ) -> Result<Vec<EncodedPacket>, VideoFileError> {
        Err(VideoFileError::new(
            "MakepadOS stream encoder takes CPU NV12 frames; use push_frame_nv12",
        ))
    }

    fn encode_picture(
        &mut self,
        _picture: &crate::GpuPicture,
        _pts_100ns: i64,
    ) -> Result<Vec<EncodedPacket>, VideoFileError> {
        Err(VideoFileError::new(
            "MakepadOS stream encoder takes CPU NV12 frames; use push_frame_nv12",
        ))
    }

    fn encode_nv12(
        &mut self,
        nv12: &[u8],
        pts_100ns: i64,
    ) -> Result<Vec<EncodedPacket>, VideoFileError> {
        if let Some(hw) = self.hw.as_mut() {
            let force_idr = self.force_idr_hw;
            if let Ok(Some(au)) =
                hw.encode_h264_nv12(nv12, self.width, self.height, pts_100ns, force_idr)
            {
                self.force_idr_hw = false;
                return Ok(vec![EncodedPacket {
                    data: au.annex_b,
                    pts_100ns: au.pts_100ns,
                    is_key: au.is_key,
                }]);
            }
        }
        let au = self
            .sw
            .encode_nv12(nv12, pts_100ns)
            .map_err(|e| VideoFileError::new(format!("MakepadOS H.264 encode: {e}")))?;
        self.force_idr_hw = false;
        Ok(vec![EncodedPacket {
            data: au.annex_b,
            pts_100ns: au.pts_100ns,
            is_key: au.is_key,
        }])
    }

    fn set_bitrate_kbps(&mut self, kbps: u32) {
        self.bitrate_kbps = kbps;
        self.sw.set_bitrate_kbps(kbps);
    }

    fn request_keyframe(&mut self) {
        self.force_idr_hw = true;
        self.sw.request_keyframe();
    }

    fn set_max_qp(&mut self, qp: u32) {
        if qp > 0 {
            self.sw.set_max_qp(qp.min(51) as u8);
        }
    }

    fn description(&self) -> String {
        let mode = if self.hw.is_some() { "hw" } else { "sw-cavlc" };
        format!(
            "makepados-h264-{mode} {}x{} {}kbps",
            self.width, self.height, self.bitrate_kbps
        )
    }
}
