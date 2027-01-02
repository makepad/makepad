#![forbid(unsafe_code)]

//! Bare-metal MakepadOS streaming video encoder: the host's zero-copy surface encoder
//! (`mkp_hwenc_*`) or a registered `HwVideoAccel` (NVENC/VEPU) behind
//! `makepad-platform-video`'s `StreamEncoderOs` contract. Without either nothing encodes here.

use crate::makepados_stream_decoder::create_registered_hw_accel;
use crate::stream_encoder::{
    EncodeTimings, EncodedPacket, EncoderCaps, StreamEncoderOs, StreamTile, StreamTuning,
    StreamVideoCodec, VideoStreamEncoderOptions,
};
use crate::surface::{GpuCompletion, SurfaceFormat, SurfaceHandle, SurfaceKind};
use crate::VideoFileError;
use makepad_os_video_codec::hw_accel::HwVideoAccel;
#[cfg(any(makepad_os, test))]
use std::time::Duration;
#[cfg(any(makepad_os, test))]
use std::sync::mpsc::{channel, Receiver, Sender};

pub struct MakepadOsStreamEncoder {
    hw: Option<Box<dyn HwVideoAccel>>,
    #[cfg(any(makepad_os, test))]
    host_surface_enc: Option<crate::makepados_hwenc::HostHwEncCaps>,
    #[cfg(any(makepad_os, test))]
    session: Option<std::sync::Arc<crate::makepados_hwenc::SurfaceSession>>,
    #[cfg(any(makepad_os, test))]
    out_buf: Vec<u8>,
    timings: EncodeTimings,
    width: u32,
    height: u32,
    bitrate_kbps: u32,
    force_idr_hw: bool,
}

#[cfg(any(makepad_os, test))]
struct SurfaceTicket {
    host: crate::makepados_hwenc::HostTicket,
    pts_100ns: i64,
    _surface: SurfaceHandle,
}

#[cfg(any(makepad_os, test))]
impl SurfaceTicket {
    fn finish(self, scratch: &mut Vec<u8>) -> Result<EncodedPacket, VideoFileError> {
        let is_key = self.host.finish(scratch)
            .map_err(|errno| VideoFileError::with_code("mkp_hwenc_finish_surface", errno))?;
        Ok(EncodedPacket { data: scratch.clone(), pts_100ns: self.pts_100ns, is_key })
    }
}

/// How long an encode waits for the frame's GPU work.
#[cfg(any(makepad_os, test))]
const COMPLETION_WAIT: Duration = Duration::from_secs(2);

/// Whether the frame's GPU work is done within `limit`. A GPU still busy then is late, not
/// broken: the picture is left out and the stream goes on. Only failed work is an error.
#[cfg(any(makepad_os, test))]
pub(crate) fn completed(ready: &GpuCompletion, limit: Duration) -> Result<bool, VideoFileError> {
    let answer = match ready.wait(limit) {
        Ok(()) => Some(Ok(())),
        Err(_) => ready.poll(),
    };
    match answer {
        Some(Ok(())) => Ok(true),
        Some(Err(e)) => Err(VideoFileError::new(format!("MakepadOS frame completion: {e}"))),
        None => Ok(false),
    }
}

#[cfg(any(makepad_os, test))]
type Submitted<T> = (T, Result<Option<SurfaceTicket>, VideoFileError>);

/// Submit on the capture worker and collect on one worker in the same domain.
/// Only the receiver can finish a ticket, always in submission order.
#[cfg(any(makepad_os, test))]
pub struct SurfacePipeline<T> {
    encoder: MakepadOsStreamEncoder,
    tx: Sender<Submitted<T>>,
}

#[cfg(any(makepad_os, test))]
pub struct SurfaceCompletions<T> {
    rx: Receiver<Submitted<T>>,
    scratch: Vec<u8>,
}

#[cfg(any(makepad_os, test))]
impl<T> SurfaceCompletions<T> {
    pub fn finish(&mut self) -> Option<(T, Result<Vec<EncodedPacket>, VideoFileError>)> {
        let (tag, result) = self.rx.recv().ok()?;
        let packets = result.and_then(|ticket| match ticket {
            Some(ticket) => ticket.finish(&mut self.scratch).map(|p| vec![p]),
            None => Ok(Vec::new()),
        });
        Some((tag, packets))
    }
}

#[cfg(any(makepad_os, test))]
impl<T> SurfacePipeline<T> {
    pub fn open(options: &VideoStreamEncoderOptions, surface: &SurfaceHandle) -> Result<Option<(Self, SurfaceCompletions<T>)>, VideoFileError> {
        if !crate::makepados_hwenc::caps().is_some_and(|c| c.pipelined_surface && c.zero_copy_surface && c.codec == options.codec) {
            return Ok(None);
        }
        let tile = StreamTile { x0: 0, y0: 0, engine: 0, source_height: options.height };
        let encoder = MakepadOsStreamEncoder::open(options, tile, StreamTuning::default())?;
        if !encoder.is_pipelined_surface(surface) { return Ok(None); }
        let (tx, rx) = channel();
        Ok(Some((Self { encoder, tx }, SurfaceCompletions { rx, scratch: Vec::new() })))
    }

    pub fn is_pipelined_surface(&self, surface: &SurfaceHandle) -> bool {
        self.encoder.is_pipelined_surface(surface)
    }

    pub fn description(&self) -> String {
        self.encoder.description()
    }

    /// False if the completion worker has exited. Every accepted tag receives a
    /// completion, even if the host was busy or submission failed.
    pub fn submit_surface(
        &mut self, surface: &SurfaceHandle, ready: &GpuCompletion, pts_100ns: i64, force_key: bool, kbps: u32, tag: T,
    ) -> bool {
        let result = self.encoder.submit_surface(surface, ready, pts_100ns, force_key, kbps);
        self.tx.send((tag, result)).is_ok()
    }
}

#[cfg(any(makepad_os, test))]
impl MakepadOsStreamEncoder {
    /// Only the host's whole scanout carries the presentation fence into the encoder.
    pub fn is_pipelined_surface(&self, surface: &SurfaceHandle) -> bool {
        self.host_surface_enc.as_ref().is_some_and(|c| c.pipelined_surface)
            && surface.kind == SurfaceKind::DirectScanout && surface.id == 0
            && surface.format == SurfaceFormat::Bgra8 && surface.size == [self.width, self.height]
    }

    /// A busy encoder keeps the keyframe request for the next successful submit.
    fn submit_surface(
        &mut self, surface: &SurfaceHandle, ready: &GpuCompletion, pts_100ns: i64, force_key: bool, kbps: u32,
    ) -> Result<Option<SurfaceTicket>, VideoFileError> {
        let Some(caps) = self.host_surface_enc.as_ref().filter(|_| self.is_pipelined_surface(surface)) else {
            return Err(VideoFileError::new("MakepadOS surface has no GPU-fenced encoder"));
        };
        // The host fences the read itself: only failed work matters here.
        completed(ready, Duration::ZERO)?;
        self.force_idr_hw |= force_key;
        if kbps != 0 { self.bitrate_kbps = kbps; }
        let Some(host) = crate::makepados_hwenc::submit_scanout(
            &mut self.session, self.width, self.height, self.force_idr_hw, caps.codec, self.bitrate_kbps,
        ).map_err(|errno| VideoFileError::with_code("mkp_hwenc_submit_surface_at_rate", errno))? else {
            return Ok(None);
        };
        self.force_idr_hw = false;
        Ok(Some(SurfaceTicket { host, pts_100ns, _surface: surface.clone() }))
    }
}

impl StreamEncoderOs for MakepadOsStreamEncoder {
    fn caps() -> EncoderCaps {
        EncoderCaps {
            engines: 1,
            tiles: false,
            full_chroma: false,
            hevc: Self::max_size(StreamVideoCodec::Hevc, false).is_some(),
        }
    }

    fn max_size(codec: StreamVideoCodec, full_chroma: bool) -> Option<[u32; 2]> {
        if full_chroma { return None; }
        #[cfg(any(makepad_os, test))]
        if let Some(size) = crate::makepados_hwenc::surface_size(codec) { return Some(size); }
        if codec != StreamVideoCodec::H264 { return None; }
        let caps = registered_h264_encoder()?.caps();
        Some([caps.max_width, caps.max_height])
    }

    fn open(
        options: &VideoStreamEncoderOptions,
        _tile: StreamTile,
        _tuning: StreamTuning,
    ) -> Result<Self, VideoFileError> {
        if options.full_chroma {
            return Err(VideoFileError::new(
                "MakepadOS stream encoder does not support 4:4:4 full_chroma",
            ));
        }

        #[cfg(any(makepad_os, test))]
        let host_surface_enc = {
            let caps = crate::makepados_hwenc::caps().filter(|c| c.zero_copy_surface && c.codec == options.codec);
            if let Some(size) = crate::makepados_hwenc::surface_size(options.codec) {
                let Some(caps) = caps else {
                    return Err(VideoFileError::new(format!("MakepadOS {:?} hardware encoder unavailable", options.codec)));
                };
                if caps.fixed_size && size != [options.width, options.height] {
                    return Err(VideoFileError::new(format!("MakepadOS {:?} scanout encoder requires {}x{}", options.codec, size[0], size[1])));
                }
                Some(caps)
            } else { caps }
        };
        #[cfg(any(makepad_os, test))]
        let use_host_surface = host_surface_enc.is_some();
        #[cfg(not(any(makepad_os, test)))]
        let use_host_surface = false;
        let hw = if use_host_surface || options.codec != StreamVideoCodec::H264 {
            None
        } else {
            registered_h264_encoder()
        };
        if !use_host_surface && hw.is_none() {
            return Err(VideoFileError::new(format!("MakepadOS {:?} hardware encoder unavailable", options.codec)));
        }
        Ok(Self {
            hw,
            #[cfg(any(makepad_os, test))]
            host_surface_enc,
            #[cfg(any(makepad_os, test))]
            session: None,
            #[cfg(any(makepad_os, test))]
            out_buf: Vec::new(),
            timings: EncodeTimings::default(),
            width: options.width,
            height: options.height,
            bitrate_kbps: options.bitrate_kbps,
            force_idr_hw: true,
        })
    }

    fn encode_surface(
        &mut self,
        surface: &SurfaceHandle,
        _tile: StreamTile,
        ready: &GpuCompletion,
        pts_100ns: i64,
    ) -> Result<Vec<EncodedPacket>, VideoFileError> {
        #[cfg(any(makepad_os, test))]
        {
            if let Some(caps) = self.host_surface_enc.as_ref().filter(|_| surface.kind == SurfaceKind::DirectScanout) {
                let gpu_fenced = self.is_pipelined_surface(surface);
                // A picture left out keeps a keyframe request for the next one.
                let limit = if gpu_fenced { Duration::ZERO } else { COMPLETION_WAIT };
                if !completed(ready, limit)? && !gpu_fenced { return Ok(Vec::new()); }
                let fmt = match surface.format {
                    SurfaceFormat::Bgra8 => crate::makepados_hwenc::FORMAT_BGRA8888,
                    SurfaceFormat::Nv12 => crate::makepados_hwenc::FORMAT_NV12,
                    SurfaceFormat::PackedNv12 => {
                        return Err(VideoFileError::new(
                            "MakepadOS zero-copy encoder takes linear BGRA8 or NV12 surfaces",
                        ));
                    }
                };
                // Use the same monotonic clock as the scanout queue on MakepadOS.
                #[cfg(target_os = "linux")]
                let t0 = makepad_hal::clock_ns();
                #[cfg(not(target_os = "linux"))]
                let t0 = std::time::Instant::now();
                let Some(is_key) = crate::makepados_hwenc::encode_surface(
                    surface.id,
                    0,
                    fmt,
                    self.width,
                    self.height,
                    self.force_idr_hw,
                    caps.codec,
                    self.bitrate_kbps,
                    &mut self.out_buf,
                )
                .map_err(|errno| VideoFileError::new(format!("mkp_hwenc_encode_surface errno {errno}")))? else { return Ok(Vec::new()) };
                if gpu_fenced {
                    self.session.get_or_insert_with(|| std::sync::Arc::new(crate::makepados_hwenc::SurfaceSession));
                }
                #[cfg(target_os = "linux")]
                let encode_us = (makepad_hal::clock_ns().saturating_sub(t0) / 1000).min(u64::from(u32::MAX)) as u32;
                #[cfg(not(target_os = "linux"))]
                let encode_us = t0.elapsed().as_micros().min(u128::from(u32::MAX)) as u32;
                self.timings = EncodeTimings { copy_us: 0, convert_us: 0, encode_us };
                if is_key { self.force_idr_hw = false; }
                return Ok(vec![EncodedPacket {
                    data: self.out_buf.clone(),
                    pts_100ns,
                    is_key,
                }]);
            }
        }
        let _ = (surface, ready, pts_100ns, SurfaceKind::DirectScanout, SurfaceFormat::Bgra8);
        Err(VideoFileError::new(
            "MakepadOS stream encoder takes CPU NV12 frames or a registered DirectScanout HW encoder",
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
        let Some(hw) = self.hw.as_mut() else {
            return Err(VideoFileError::new(
                "MakepadOS zero-copy encoder takes DirectScanout surfaces, not CPU NV12 frames",
            ));
        };
        let au = hw
            .encode_h264_nv12(nv12, self.width, self.height, pts_100ns, self.force_idr_hw)
            .map_err(|e| VideoFileError::new(format!("MakepadOS H.264 hardware encode: {e}")))?;
        let Some(au) = au else { return Ok(Vec::new()) };
        self.force_idr_hw = false;
        Ok(vec![EncodedPacket {
            data: au.annex_b,
            pts_100ns: au.pts_100ns,
            is_key: au.is_key,
        }])
    }

    fn set_bitrate_kbps(&mut self, kbps: u32) {
        self.bitrate_kbps = kbps;
    }

    fn request_keyframe(&mut self) {
        self.force_idr_hw = true;
    }

    fn timings(&self) -> EncodeTimings {
        self.timings
    }

    fn description(&self) -> String {
        #[cfg(any(makepad_os, test))]
        if let Some(c) = &self.host_surface_enc {
            return format!(
                "makepados-{}-hw ({}, kind={}) {}x{} (nominal {}kbps, requested {}kbps)",
                if c.codec == StreamVideoCodec::Hevc { "hevc" } else { "h264" },
                c.name, c.kind, self.width, self.height, c.nominal_kbps, self.bitrate_kbps
            );
        }
        format!(
            "makepados-h264-hw {}x{} {}kbps",
            self.width, self.height, self.bitrate_kbps
        )
    }
}

/// The registered accelerator, when it encodes H.264.
fn registered_h264_encoder() -> Option<Box<dyn HwVideoAccel>> {
    create_registered_hw_accel().filter(|hw| hw.caps().encode_h264)
}
