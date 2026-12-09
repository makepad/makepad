//! macOS backend for the low-latency stream decoder: `VTDecompressionSession`
//! driven directly from Annex-B access units. H.264 and HEVC.
//!
//! The decoder (re)builds its `CMFormatDescription`/`VTDecompressionSession`
//! whenever it sees SPS/PPS NALs (every keyframe packet carries them, per
//! [`crate::stream_encoder`]'s contract) — this both bootstraps the very
//! first session and transparently handles a mid-stream parameter change
//! (e.g. the encoder side resizing). Driven synchronously, mirroring the
//! encoder: `push_packet` waits for the decode callback before returning.

use crate::annex_b;
use crate::stream_decoder::{DecodedFrame, DecodedPicture, PictureBuffers, PictureStore};
use crate::stream_encoder::StreamVideoCodec;
use crate::{VideoColor, VideoFileError};
use makepad_apple_sys::*;
use std::os::raw::c_void;
use std::sync::Mutex;

const HNS_TIMESCALE: CMTimeScale = 10_000_000;

fn hns_time(value_100ns: i64) -> CMTime {
    CMTime {
        value: value_100ns,
        timescale: HNS_TIMESCALE,
        flags: kCMTimeFlags_Valid,
        epoch: 0,
    }
}

fn cmtime_to_hns(t: CMTime) -> i64 {
    if t.timescale == 0 {
        0
    } else {
        (t.value as i128 * HNS_TIMESCALE as i128 / t.timescale as i128) as i64
    }
}

struct DecoderShared {
    /// Frames stay the decoder's IOSurface-backed pixel buffers (no CPU copy).
    gpu: bool,
    frames: Vec<DecodedFrame>,
    buffers: PictureBuffers,
    /// A picture the decoder could not deliver: the caller hears it (and asks for a
    /// key frame) instead of decoding on from a damaged reference.
    failed: Option<VideoFileError>,
    /// The colour the stream's parameter sets declare (its SPS VUI): pictures without colour
    /// attachments of their own are this.
    stream_color: VideoColor,
}

#[link(name = "CoreVideo", kind = "framework")]
extern "C" {
    fn CVPixelBufferGetIOSurface(buffer: CVPixelBufferRef) -> *mut c_void;
}

/// kCVPixelFormatType_444YpCbCr8BiPlanarVideoRange ('444v'): luma, then CbCr at every pixel.
const PIXEL_444V: u32 = u32::from_be_bytes(*b"444v");

#[link(name = "VideoToolbox", kind = "framework")]
extern "C" {
    fn VTSessionCopyProperty(session: *mut c_void, key: *const c_void, allocator: *const c_void, value_out: *mut *const c_void) -> OSStatus;
    static kVTDecompressionPropertyKey_UsingHardwareAcceleratedVideoDecoder: *const c_void;
}

/// A decoded pixel buffer held for a `DecodedPicture`: back to the decoder's pool when released.
struct HeldPixelBuffer {
    buffer: CVPixelBufferRef,
    size: (u32, u32),
    color: VideoColor,
}

// SAFETY: CoreVideo retains the buffer through every read and readback locks it read-only.
unsafe impl Send for HeldPixelBuffer {}
unsafe impl Sync for HeldPixelBuffer {}

impl Drop for HeldPixelBuffer {
    fn drop(&mut self) {
        unsafe { CVPixelBufferRelease(self.buffer) };
    }
}

impl PictureStore for HeldPixelBuffer {
    fn read_rgb8(&self) -> Result<Vec<u8>, VideoFileError> {
        const READ_ONLY: CVPixelBufferLockFlags = 1;
        struct ReadLock(CVPixelBufferRef);
        impl Drop for ReadLock {
            fn drop(&mut self) { unsafe { CVPixelBufferUnlockBaseAddress(self.0, READ_ONLY); } }
        }
        unsafe {
            let buffer = self.buffer;
            let status = CVPixelBufferLockBaseAddress(buffer, READ_ONLY);
            if status != 0 { return Err(VideoFileError::with_code("CVPixelBufferLockBaseAddress", status)) }
            let _lock = ReadLock(buffer);
            let format = CVPixelBufferGetPixelFormatType(buffer);
            let full = format == PIXEL_444V;
            if !full && format != kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange {
                return Err(VideoFileError::new("RGB readback needs an 8-bit biplanar pixel buffer"));
            }
            if CVPixelBufferGetPlaneCount(buffer) != 2 { return Err(VideoFileError::new("expected two pixel buffer planes")) }
            let (w, h) = (self.size.0 as usize, self.size.1 as usize);
            let (cw, ch) = if full { (w, h) } else { (w.div_ceil(2), h.div_ceil(2)) };
            let plane = |index, width, height, bytes_per_sample| -> Result<_, VideoFileError> {
                let invalid = || VideoFileError::new("invalid pixel buffer plane dimensions or stride");
                let base = CVPixelBufferGetBaseAddressOfPlane(buffer, index).cast::<u8>();
                let stride = CVPixelBufferGetBytesPerRowOfPlane(buffer, index);
                let row = usize::checked_mul(width, bytes_per_sample).ok_or_else(invalid)?;
                if base.is_null() || CVPixelBufferGetWidthOfPlane(buffer, index) < width ||
                    CVPixelBufferGetHeightOfPlane(buffer, index) < height || stride < row ||
                    stride.checked_mul(height).is_none_or(|n| n > isize::MAX as usize) { return Err(invalid()) }
                Ok((base, stride, row))
            };
            let (y, ys, yw) = plane(0, w, h, 1)?;
            let (uv, uvs, uvw) = plane(1, cw, ch, 2)?;
            let len = w.checked_mul(h).and_then(|n| n.checked_mul(3)).ok_or_else(|| VideoFileError::new("RGB picture too large"))?;
            let mut rgb = Vec::new();
            rgb.try_reserve_exact(len).map_err(|e| VideoFileError::new(e.to_string()))?;
            rgb.resize(len, 0);
            let f = self.color.yuv_to_rgb_fixed();
            for (row, out) in rgb.chunks_exact_mut(w * 3).enumerate() {
                let luma = std::slice::from_raw_parts(y.add(row * ys), yw);
                let chroma = std::slice::from_raw_parts(uv.add((if full { row } else { row / 2 }) * uvs), uvw);
                crate::nv12::biplanar_row_to_rgb8(luma, chroma, full, &f, out);
            }
            Ok(rgb)
        }
    }
}

unsafe extern "C" fn decode_output_callback(
    decompression_output_ref_con: *mut c_void,
    _source_frame_ref_con: *mut c_void,
    status: OSStatus,
    _info_flags: VTDecodeInfoFlags,
    image_buffer: CVImageBufferRef,
    presentation_time_stamp: CMTime,
    _presentation_duration: CMTime,
) {
    if status != 0 {
        let shared = &*(decompression_output_ref_con as *const Mutex<DecoderShared>);
        if let Ok(mut guard) = shared.lock() {
            guard.failed = Some(VideoFileError::with_code("VTDecompressionSession decode (picture)", status));
        }
        return;
    }
    if image_buffer.is_null() {
        return;
    }
    let width = CVPixelBufferGetWidth(image_buffer) as u32;
    let height = CVPixelBufferGetHeight(image_buffer) as u32;
    let pts_100ns = cmtime_to_hns(presentation_time_stamp);
    let shared = &*(decompression_output_ref_con as *const Mutex<DecoderShared>);
    let Ok(mut guard) = shared.lock() else { return };
    let Some((width, height)) = crate::nv12::even_size(width, height) else {
        guard.failed = Some(VideoFileError::new("decoded picture has no complete NV12 block"));
        return;
    };
    let color = crate::apple_decoder::buffer_color(image_buffer, guard.stream_color, width, height);
    if guard.gpu {
        let surface = CVPixelBufferGetIOSurface(image_buffer);
        if !surface.is_null() {
            let handle = IOSurfaceGetID(surface) as u64;
            let held = HeldPixelBuffer { buffer: CVPixelBufferRetain(image_buffer), size: (width, height), color };
            let full_chroma = CVPixelBufferGetPixelFormatType(image_buffer) == PIXEL_444V;
            let gpu = Some(DecodedPicture::new(handle, full_chroma, std::sync::Arc::new(held)));
            guard.frames.push(DecodedFrame { width, height, nv12: Vec::new(), pts_100ns, gpu, color });
            return;
        }
    }
    let mut nv12 = guard.buffers.take();
    drop(guard);
    let packed = crate::apple_decoder::pack_pixel_buffer(image_buffer, width, height, &mut nv12);
    if let Ok(mut guard) = shared.lock() {
        match packed {
            Ok((width, height)) => guard.frames.push(DecodedFrame { width, height, nv12, pts_100ns, gpu: None, color }),
            Err(error) => guard.failed = Some(error),
        }
    }
}

pub struct AppleStreamDecoder {
    session: VTDecompressionSessionRef,
    format_desc: CMFormatDescriptionRef,
    shared: Box<Mutex<DecoderShared>>,
    gpu: bool,
    codec: StreamVideoCodec,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
    /// HEVC only; H.264 has no VPS.
    vps: Option<Vec<u8>>,
}

impl AppleStreamDecoder {
    pub fn decodes(codec: StreamVideoCodec) -> bool {
        match codec {
            StreamVideoCodec::H264 => true,
            StreamVideoCodec::Hevc => unsafe { VTIsHardwareDecodeSupported(kCMVideoCodecType_HEVC) == YES },
            StreamVideoCodec::Vp9 | StreamVideoCodec::Av1 => false,
        }
    }

    /// `gpu`: frames stay IOSurface-backed pixel buffers (`DecodedFrame::gpu`), no CPU copy.
    pub fn new(codec: StreamVideoCodec, gpu: bool) -> Result<Self, VideoFileError> {
        if matches!(codec, StreamVideoCodec::Vp9 | StreamVideoCodec::Av1) {
            return Err(VideoFileError::new(format!("Apple stream decoder does not support {codec:?}")));
        }
        Ok(Self {
            session: std::ptr::null_mut(),
            format_desc: std::ptr::null_mut(),
            gpu,
            shared: Box::new(Mutex::new(DecoderShared { gpu, frames: Vec::new(), buffers: PictureBuffers::default(), failed: None, stream_color: VideoColor::BT709 })),
            codec,
            sps: None,
            pps: None,
            vps: None,
        })
    }

    unsafe fn recreate_session(&mut self) -> Result<(), VideoFileError> {
        let (Some(sps), Some(pps)) = (&self.sps, &self.pps) else {
            return Ok(());
        };
        if matches!(self.codec, StreamVideoCodec::Hevc) && self.vps.is_none() {
            return Ok(());
        }
        if !self.session.is_null() {
            VTDecompressionSessionInvalidate(self.session);
            CFRelease(self.session as *const c_void);
            self.session = std::ptr::null_mut();
        }
        if !self.format_desc.is_null() {
            CFRelease(self.format_desc as *const c_void);
            self.format_desc = std::ptr::null_mut();
        }
        let mut format_desc: CMFormatDescriptionRef = std::ptr::null_mut();
        let status = match self.codec {
            StreamVideoCodec::H264 => {
                let ptrs: [*const u8; 2] = [sps.as_ptr(), pps.as_ptr()];
                let sizes: [usize; 2] = [sps.len(), pps.len()];
                CMVideoFormatDescriptionCreateFromH264ParameterSets(
                    std::ptr::null(),
                    2,
                    ptrs.as_ptr(),
                    sizes.as_ptr(),
                    4,
                    &mut format_desc,
                )
            }
            StreamVideoCodec::Hevc => {
                let vps = self.vps.as_ref().unwrap();
                let ptrs: [*const u8; 3] = [vps.as_ptr(), sps.as_ptr(), pps.as_ptr()];
                let sizes: [usize; 3] = [vps.len(), sps.len(), pps.len()];
                CMVideoFormatDescriptionCreateFromHEVCParameterSets(
                    std::ptr::null(),
                    3,
                    ptrs.as_ptr(),
                    sizes.as_ptr(),
                    4,
                    std::ptr::null(),
                    &mut format_desc,
                )
            }
            StreamVideoCodec::Vp9 | StreamVideoCodec::Av1 => {
                return Err(VideoFileError::new("unsupported codec in Apple stream decoder"));
            }
        };
        if status != 0 || format_desc.is_null() {
            return Err(VideoFileError::with_code(
                "CMVideoFormatDescriptionCreateFromParameterSets",
                status,
            ));
        }
        self.format_desc = format_desc;
        let dims = CMVideoFormatDescriptionGetDimensions(format_desc);
        let stream_color = crate::apple_decoder::format_color(format_desc, dims.width as u32, dims.height as u32);
        if let Ok(mut guard) = self.shared.lock() {
            guard.stream_color = stream_color;
        }

        let callback_record = VTDecompressionOutputCallbackRecord {
            decompressionOutputCallback: Some(decode_output_callback),
            decompressionOutputRefCon: self.shared.as_ref() as *const Mutex<DecoderShared> as *mut c_void,
        };
        let mut session: VTDecompressionSessionRef = std::ptr::null_mut();
        // GPU output: 420v pixel buffers on global IOSurfaces (the HAL imports them by id) that
        // Metal can sample, plane by plane
        // a 4:4:4 stream (H.264 High 4:4:4 Predictive, profile_idc 244; H.265 chroma_format_idc 3)
        // stays 4:4:4 on the GPU; the CPU
        // form is always tight NV12
        let full_chroma = match self.codec {
            StreamVideoCodec::H264 => sps.get(1) == Some(&244),
            StreamVideoCodec::Hevc => crate::hevc_config::sps_chroma_format_idc(sps) == Some(3),
            StreamVideoCodec::Vp9 | StreamVideoCodec::Av1 => false,
        };
        let number = |v: u32| -> ObjcId { msg_send![class!(NSNumber), numberWithUnsignedInt: v] };
        let destination: ObjcId = if self.gpu {
            let yes: ObjcId = msg_send![class!(NSNumber), numberWithBool: YES];
            let global_key: ObjcId = msg_send![class!(NSString), stringWithUTF8String: c"IOSurfaceIsGlobal".as_ptr()];
            let surface_props: ObjcId = msg_send![class!(NSDictionary), dictionaryWithObject: yes forKey: global_key];
            let keys = [kCVPixelBufferPixelFormatTypeKey as ObjcId, kCVPixelBufferIOSurfacePropertiesKey as ObjcId, kCVPixelBufferMetalCompatibilityKey as ObjcId];
            let values = [number(if full_chroma { PIXEL_444V } else { kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange }), surface_props, yes];
            msg_send![class!(NSDictionary), dictionaryWithObjects: values.as_ptr() forKeys: keys.as_ptr() count: keys.len()]
        } else {
            let keys = [kCVPixelBufferPixelFormatTypeKey as ObjcId];
            let values = [number(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange)];
            msg_send![class!(NSDictionary), dictionaryWithObjects: values.as_ptr() forKeys: keys.as_ptr() count: keys.len()]
        };
        let create_status = VTDecompressionSessionCreate(
            std::ptr::null(),
            format_desc,
            std::ptr::null(),
            destination as *const c_void,
            &callback_record,
            &mut session,
        );
        if create_status != 0 || session.is_null() {
            return Err(VideoFileError::with_code("VTDecompressionSessionCreate", create_status));
        }
        self.session = session;
        Ok(())
    }

    pub fn push_packet_into(&mut self, annex_b_data: &[u8], pts_100ns: i64, out: &mut Vec<DecodedFrame>) -> Result<(), VideoFileError> {
        let nals = annex_b::split_annex_b(annex_b_data);
        let mut vcl_nals: Vec<&[u8]> = Vec::new();
        let mut params_updated = false;
        for nal in &nals {
            match self.codec {
                StreamVideoCodec::H264 => match annex_b::nal_unit_type(nal) {
                    annex_b::NAL_TYPE_SPS => {
                        self.sps = Some(nal.to_vec());
                        params_updated = true;
                    }
                    annex_b::NAL_TYPE_PPS => {
                        self.pps = Some(nal.to_vec());
                        params_updated = true;
                    }
                    _ => vcl_nals.push(nal),
                },
                StreamVideoCodec::Hevc => match annex_b::hevc_nal_unit_type(nal) {
                    annex_b::HEVC_NAL_TYPE_VPS => {
                        self.vps = Some(nal.to_vec());
                        params_updated = true;
                    }
                    annex_b::HEVC_NAL_TYPE_SPS => {
                        self.sps = Some(nal.to_vec());
                        params_updated = true;
                    }
                    annex_b::HEVC_NAL_TYPE_PPS => {
                        self.pps = Some(nal.to_vec());
                        params_updated = true;
                    }
                    _ => vcl_nals.push(nal),
                },
                StreamVideoCodec::Vp9 | StreamVideoCodec::Av1 => {}
            }
        }
        if params_updated {
            unsafe { self.recreate_session()? };
        }
        if vcl_nals.is_empty() {
            return Ok(());
        }
        if self.session.is_null() {
            return Err(VideoFileError::new(
                "apple stream decoder: no SPS/PPS seen yet — cannot decode a VCL NAL",
            ));
        }
        let avcc = annex_b::annex_b_to_avcc(&vcl_nals);
        unsafe {
            let mut block: CMBlockBufferRef = std::ptr::null_mut();
            let status = CMBlockBufferCreateWithMemoryBlock(
                std::ptr::null(),
                std::ptr::null_mut(),
                avcc.len(),
                std::ptr::null(),
                std::ptr::null(),
                0,
                avcc.len(),
                0,
                &mut block,
            );
            if status != 0 || block.is_null() {
                return Err(VideoFileError::with_code("CMBlockBufferCreateWithMemoryBlock", status));
            }
            let assure_status = CMBlockBufferAssureBlockMemory(block);
            if assure_status != 0 {
                CFRelease(block as *const c_void);
                return Err(VideoFileError::with_code("CMBlockBufferAssureBlockMemory", assure_status));
            }
            let replace_status = CMBlockBufferReplaceDataBytes(avcc.as_ptr() as *const c_void, block, 0, avcc.len());
            if replace_status != 0 {
                CFRelease(block as *const c_void);
                return Err(VideoFileError::with_code("CMBlockBufferReplaceDataBytes", replace_status));
            }

            let pts = hns_time(pts_100ns);
            let timing = CMSampleTimingInfo {
                duration: kCMTimeInvalid,
                presentationTimeStamp: pts,
                decodeTimeStamp: kCMTimeInvalid,
            };
            let sample_size: usize = avcc.len();
            let mut sample: CMSampleBufferRef = std::ptr::null_mut();
            let sb_status = CMSampleBufferCreateReady(
                std::ptr::null(),
                block,
                self.format_desc,
                1,
                1,
                &timing,
                1,
                &sample_size,
                &mut sample,
            );
            CFRelease(block as *const c_void);
            if sb_status != 0 || sample.is_null() {
                return Err(VideoFileError::with_code("CMSampleBufferCreateReady", sb_status));
            }

            let mut info_flags: VTDecodeInfoFlags = 0;
            let decode_status =
                VTDecompressionSessionDecodeFrame(self.session, sample, 0, std::ptr::null_mut(), &mut info_flags);
            CFRelease(sample as *const c_void);
            if decode_status != 0 {
                return Err(VideoFileError::with_code("VTDecompressionSessionDecodeFrame", decode_status));
            }
            VTDecompressionSessionWaitForAsynchronousFrames(self.session);
        }
        self.drain_into(out)
    }

    fn drain_into(&mut self, out: &mut Vec<DecodedFrame>) -> Result<(), VideoFileError> {
        let mut guard = self
            .shared
            .lock()
            .map_err(|_| VideoFileError::new("stream decoder output queue poisoned"))?;
        if let Some(error) = guard.failed.take() {
            guard.frames.clear();
            return Err(error);
        }
        out.append(&mut guard.frames);
        Ok(())
    }

    pub fn recycle(&mut self, nv12: Vec<u8>) {
        self.shared.lock().unwrap_or_else(|e| e.into_inner()).buffers.recycle(nv12);
    }

    pub fn allocated_buffers(&self) -> u64 {
        self.shared.lock().unwrap_or_else(|e| e.into_inner()).buffers.allocated
    }

    /// Whether the session decodes on the hardware decoder (None before a session exists).
    pub fn hardware(&self) -> Option<bool> {
        if self.session.is_null() {
            return None;
        }
        unsafe {
            let mut value: *const c_void = std::ptr::null();
            if VTSessionCopyProperty(self.session as *mut c_void, kVTDecompressionPropertyKey_UsingHardwareAcceleratedVideoDecoder, std::ptr::null(), &mut value) != 0 || value.is_null() {
                return None;
            }
            let on = value == kCFBooleanTrue as *const c_void;
            CFRelease(value);
            Some(on)
        }
    }

    pub fn ready_into(&mut self, out: &mut Vec<DecodedFrame>) -> Result<(), VideoFileError> {
        self.drain_into(out)
    }

    pub fn flush_into(&mut self, out: &mut Vec<DecodedFrame>) -> Result<(), VideoFileError> {
        unsafe {
            if !self.session.is_null() {
                VTDecompressionSessionWaitForAsynchronousFrames(self.session);
            }
        }
        self.drain_into(out)
    }
}

// SAFETY: see `AppleStreamEncoder`'s identical `Send` impl in
// apple_stream_encoder.rs — same reasoning (opaque refcounted VideoToolbox
// session object, no thread affinity, caller-enforced exclusive access).
unsafe impl Send for AppleStreamDecoder {}

impl Drop for AppleStreamDecoder {
    fn drop(&mut self) {
        unsafe {
            if !self.session.is_null() {
                VTDecompressionSessionInvalidate(self.session);
                CFRelease(self.session as *const c_void);
            }
            if !self.format_desc.is_null() {
                CFRelease(self.format_desc as *const c_void);
            }
        }
    }
}
