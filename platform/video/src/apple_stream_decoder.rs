//! VideoToolbox decode. A change to the stream's parameter sets (H.264/HEVC),
//! VP9 key header or AV1 sequence opens a new session.
//! The default decoder submits asynchronously: only a drain, reconfiguration or
//! teardown waits for outstanding callbacks. A low-latency decoder submits
//! synchronously, so each push returns its own access unit's picture.

use crate::annex_b;
use crate::stream_decoder::{DecodedFrame, DecodedPicture, PictureBuffers, PictureStore};
use crate::stream_encoder::StreamVideoCodec;
use crate::nv12_plane_layout::P010;
use crate::web_video_format::{self, VideoFormat};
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
const DECODE_ASYNC: u32 = 1;

fn codec_type(codec: StreamVideoCodec) -> u32 {
    match codec {
        StreamVideoCodec::H264 => kCMVideoCodecType_H264,
        StreamVideoCodec::Hevc => kCMVideoCodecType_HEVC,
        StreamVideoCodec::Vp9 => u32::from_be_bytes(*b"vp09"),
        StreamVideoCodec::Av1 => u32::from_be_bytes(*b"av01"),
    }
}

#[link(name = "CoreMedia", kind = "framework")]
extern "C" {
    fn CMVideoFormatDescriptionCreate(allocator: CFAllocatorRef, codec: u32, width: i32, height: i32,
        extensions: CFDictionaryRef, result: *mut CMFormatDescriptionRef) -> OSStatus;
}

#[link(name = "VideoToolbox", kind = "framework")]
extern "C" {
    #[cfg(target_os = "macos")]
    fn VTRegisterSupplementalVideoDecoderIfAvailable(codec: u32);
    #[cfg(target_os = "macos")]
    static kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder: CFStringRef;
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
    fn read_nv12(&self) -> Result<Vec<u8>, VideoFileError> {
        let mut pixels = Vec::new();
        // SAFETY: this lease retains the buffer. The packer locks both planes
        // read-only and validates their dimensions, sample type and strides.
        unsafe { crate::apple_decoder::pack_pixel_buffer(self.buffer, self.size.0, self.size.1, &mut pixels)? };
        Ok(pixels)
    }

    fn read_rgb8(&self) -> Result<Vec<u8>, VideoFileError> {
        // SAFETY: the retained buffer has immutable format and dimensions.
        if unsafe { CVPixelBufferGetPixelFormatType(self.buffer) } == P010 {
            let mut rgb = Vec::new();
            crate::nv12::nv12_to_rgb8(&self.read_nv12()?, self.size.0, self.size.1, self.color, &mut rgb);
            return Ok(rgb);
        }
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

// SAFETY: AppleStreamDecoder keeps the boxed mutex at a stable address until
// the session has completed all callbacks. The image is borrowed for this call
// and explicitly retained if handed out as a surface.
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
            let format = CVPixelBufferGetPixelFormatType(image_buffer);
            let mut picture = DecodedPicture::new(handle, format == PIXEL_444V, std::sync::Arc::new(held));
            picture.p010 = format == P010;
            let gpu = Some(picture);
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
    /// Decode each access unit before `push_packet_into` returns, for live
    /// callers that show every unit's picture as soon as it arrives.
    low_latency: bool,
    codec: StreamVideoCodec,
    raw: Option<VideoFormat>,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
    /// HEVC only; H.264 has no VPS.
    vps: Option<Vec<u8>>,
}

impl AppleStreamDecoder {
    pub fn decodes(codec: StreamVideoCodec) -> bool {
        // SAFETY: these VideoToolbox queries take a FourCC by value.
        unsafe {
            #[cfg(target_os = "macos")]
            if codec == StreamVideoCodec::Vp9 {
                static REGISTER: std::sync::Once = std::sync::Once::new();
                REGISTER.call_once(|| VTRegisterSupplementalVideoDecoderIfAvailable(codec_type(codec)));
            }
            VTIsHardwareDecodeSupported(codec_type(codec)) == YES
        }
    }

    /// `gpu`: frames stay IOSurface-backed pixel buffers (`DecodedFrame::gpu`), no CPU copy.
    /// Decodes asynchronously: pictures can arrive after a later push, `ready_into` or `flush_into`.
    pub fn new(codec: StreamVideoCodec, gpu: bool) -> Result<Self, VideoFileError> {
        Self::with_mode(codec, gpu, false)
    }

    /// As [`Self::new`], but each push decodes its access unit before returning,
    /// so `push_packet_into` appends that unit's own picture.
    pub fn new_low_latency(codec: StreamVideoCodec, gpu: bool) -> Result<Self, VideoFileError> {
        Self::with_mode(codec, gpu, true)
    }

    fn with_mode(codec: StreamVideoCodec, gpu: bool, low_latency: bool) -> Result<Self, VideoFileError> {
        if !Self::decodes(codec) {
            return Err(VideoFileError::new(format!("Apple stream decoder does not support {codec:?}")));
        }
        Ok(Self {
            session: std::ptr::null_mut(),
            format_desc: std::ptr::null_mut(),
            gpu,
            low_latency,
            shared: Box::new(Mutex::new(DecoderShared { gpu, frames: Vec::new(), buffers: PictureBuffers::default(), failed: None, stream_color: VideoColor::BT709 })),
            codec,
            raw: None,
            sps: None,
            pps: None,
            vps: None,
        })
    }

    fn close_session(&mut self) -> Result<(), VideoFileError> {
        let result = self.wait_for_frames();
        // SAFETY: the decoder owns both +1 references and the callback
        // context remains alive through the final wait and invalidation.
        unsafe {
            if !self.session.is_null() {
                VTDecompressionSessionInvalidate(self.session);
                CFRelease(self.session as *const c_void);
                self.session = std::ptr::null_mut();
            }
            if !self.format_desc.is_null() {
                CFRelease(self.format_desc as *const c_void);
                self.format_desc = std::ptr::null_mut();
            }
        }
        result
    }

    // SAFETY: the arrays and sample bytes below live through the synchronous
    // format/session construction calls, which copy or retain their inputs.
    unsafe fn recreate_session(&mut self) -> Result<(), VideoFileError> {
        if self.raw.is_none() && (self.sps.is_none() || self.pps.is_none()
            || (self.codec == StreamVideoCodec::Hevc && self.vps.is_none())) {
            return Ok(());
        }
        self.close_session()?;
        let _pool = crate::apple_decoder::AutoreleasePool::new();
        let sps = self.sps.as_deref().unwrap_or_default();
        let pps = self.pps.as_deref().unwrap_or_default();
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
                let raw = self.raw.as_ref().ok_or_else(|| VideoFileError::new("missing video sequence header"))?;
                let name = if self.codec == StreamVideoCodec::Vp9 { c"vpcC" } else { c"av1C" };
                let atom_key: ObjcId = msg_send![class!(NSString), stringWithUTF8String: name.as_ptr()];
                let data: ObjcId = msg_send![class!(NSData), dataWithBytes: raw.config.as_ptr() length: raw.config.len()];
                let atoms: ObjcId = msg_send![class!(NSDictionary), dictionaryWithObject: data forKey: atom_key];
                let key = kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms as ObjcId;
                // Without explicit colour extensions VideoToolbox can attach
                // default SDR tags even to a BT.2100 PQ sequence.
                let ext: ObjcId = msg_send![class!(NSMutableDictionary), dictionaryWithObject: atoms forKey: key];
                let (p, t, m, full) = raw.color.h273();
                for (key, value) in [
                    (kCVImageBufferColorPrimariesKey, CVColorPrimariesGetStringForIntegerCodePoint(p.into())),
                    (kCVImageBufferTransferFunctionKey, CVTransferFunctionGetStringForIntegerCodePoint(t.into())),
                    (kCVImageBufferYCbCrMatrixKey, CVYCbCrMatrixGetStringForIntegerCodePoint(m.into())),
                ] {
                    if !value.is_null() {
                        let _: () = msg_send![ext, setObject: value as ObjcId forKey: key as ObjcId];
                    }
                }
                if full {
                    let _: () = msg_send![ext, setObject: kCFBooleanTrue as ObjcId forKey: kCMFormatDescriptionExtension_FullRangeVideo as ObjcId];
                }
                CMVideoFormatDescriptionCreate(std::ptr::null(), codec_type(self.codec), raw.width as i32, raw.height as i32,
                    ext as CFDictionaryRef, &mut format_desc)
            }
        };
        if status != 0 || format_desc.is_null() {
            return Err(VideoFileError::with_code(
                "CMVideoFormatDescriptionCreate",
                status,
            ));
        }
        self.format_desc = format_desc;
        let dims = CMVideoFormatDescriptionGetDimensions(format_desc);
        let stream_color = crate::apple_decoder::format_color(format_desc, dims.width as u32, dims.height as u32);
        if let Ok(mut guard) = self.shared.lock() {
            guard.stream_color = self.raw.as_ref().map_or(stream_color, |raw| raw.color);
        }

        let callback_record = VTDecompressionOutputCallbackRecord {
            decompressionOutputCallback: Some(decode_output_callback),
            decompressionOutputRefCon: self.shared.as_ref() as *const Mutex<DecoderShared> as *mut c_void,
        };
        let mut session: VTDecompressionSessionRef = std::ptr::null_mut();
        // Keep 4:4:4 or 10-bit samples on the GPU. The CPU path requests
        // 8-bit 4:2:0 matching the NV12 contract.
        let full_chroma = match self.codec {
            StreamVideoCodec::H264 => sps.get(1) == Some(&244),
            StreamVideoCodec::Hevc => crate::hevc_config::sps_chroma_format_idc(sps) == Some(3),
            StreamVideoCodec::Vp9 | StreamVideoCodec::Av1 => false,
        };
        let ten_bit = self.raw.as_ref().map_or_else(
            || self.codec == StreamVideoCodec::Hevc && crate::sps::hevc_ten_bit(sps),
            |raw| raw.ten_bit,
        );
        let pixel = if full_chroma { PIXEL_444V } else if ten_bit { P010 } else { kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange };
        let number = |v: u32| -> ObjcId { msg_send![class!(NSNumber), numberWithUnsignedInt: v] };
        let destination: ObjcId = if self.gpu {
            let yes: ObjcId = msg_send![class!(NSNumber), numberWithBool: YES];
            let global_key: ObjcId = msg_send![class!(NSString), stringWithUTF8String: c"IOSurfaceIsGlobal".as_ptr()];
            let surface_props: ObjcId = msg_send![class!(NSDictionary), dictionaryWithObject: yes forKey: global_key];
            let keys = [kCVPixelBufferPixelFormatTypeKey as ObjcId, kCVPixelBufferIOSurfacePropertiesKey as ObjcId, kCVPixelBufferMetalCompatibilityKey as ObjcId];
            let values = [number(pixel), surface_props, yes];
            msg_send![class!(NSDictionary), dictionaryWithObjects: values.as_ptr() forKeys: keys.as_ptr() count: keys.len()]
        } else {
            let keys = [kCVPixelBufferPixelFormatTypeKey as ObjcId];
            let values = [number(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange)];
            msg_send![class!(NSDictionary), dictionaryWithObjects: values.as_ptr() forKeys: keys.as_ptr() count: keys.len()]
        };
        #[cfg(target_os = "macos")]
        let specification = if self.raw.is_some() {
            let key = kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder as ObjcId;
            let require = kCFBooleanTrue as ObjcId;
            let dict: ObjcId = msg_send![class!(NSDictionary), dictionaryWithObject: require forKey: key];
            dict as *const c_void
        } else {
            std::ptr::null()
        };
        #[cfg(not(target_os = "macos"))]
        let specification = std::ptr::null();
        let create_status = VTDecompressionSessionCreate(
            std::ptr::null(),
            format_desc,
            specification,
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
        if matches!(self.codec, StreamVideoCodec::Vp9 | StreamVideoCodec::Av1) {
            let format = if self.codec == StreamVideoCodec::Vp9 {
                web_video_format::vp9(annex_b_data)
            } else {
                web_video_format::av1(annex_b_data)
            };
            if let Some(format) = format {
                if self.raw.as_ref() != Some(&format) || self.session.is_null() {
                    self.raw = Some(format);
                    // SAFETY: the sequence bytes are owned by the decoder.
                    unsafe { self.recreate_session()? };
                }
            }
            if self.session.is_null() {
                return Err(VideoFileError::new(format!("missing or unsupported {:?} sequence header", self.codec)));
            }
            return self.submit(annex_b_data, pts_100ns, out);
        }
        let nals = annex_b::split_annex_b(annex_b_data);
        let mut vcl_nals: Vec<&[u8]> = Vec::new();
        let mut params_updated = false;
        for &nal in &nals {
            let slot = match self.codec {
                StreamVideoCodec::H264 => match annex_b::nal_unit_type(nal) {
                    annex_b::NAL_TYPE_SPS => &mut self.sps,
                    annex_b::NAL_TYPE_PPS => &mut self.pps,
                    _ => { vcl_nals.push(nal); continue; }
                },
                StreamVideoCodec::Hevc => match annex_b::hevc_nal_unit_type(nal) {
                    annex_b::HEVC_NAL_TYPE_VPS => &mut self.vps,
                    annex_b::HEVC_NAL_TYPE_SPS => &mut self.sps,
                    annex_b::HEVC_NAL_TYPE_PPS => &mut self.pps,
                    _ => { vcl_nals.push(nal); continue; }
                },
                StreamVideoCodec::Vp9 | StreamVideoCodec::Av1 => continue,
            };
            // Keyframes often repeat the active parameter sets. Preserve
            // the decoder and its pending pictures across identical headers.
            if slot.as_deref() != Some(nal) {
                *slot = Some(nal.to_vec());
                params_updated = true;
            }
        }
        if params_updated || self.session.is_null() {
            // SAFETY: every parameter set used by the session is owned here.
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
        self.submit(&annex_b::annex_b_to_avcc(&vcl_nals), pts_100ns, out)
    }

    fn submit(&mut self, bytes: &[u8], pts_100ns: i64, out: &mut Vec<DecodedFrame>) -> Result<(), VideoFileError> {
        // SAFETY: copy the packet into a CoreMedia-owned block. The sample
        // owns the block and VideoToolbox holds the sample through decode.
        unsafe {
            let mut block: CMBlockBufferRef = std::ptr::null_mut();
            let status = CMBlockBufferCreateWithMemoryBlock(
                std::ptr::null(),
                std::ptr::null_mut(),
                bytes.len(),
                std::ptr::null(),
                std::ptr::null(),
                0,
                bytes.len(),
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
            let replace_status = CMBlockBufferReplaceDataBytes(bytes.as_ptr() as *const c_void, block, 0, bytes.len());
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
            let sample_size: usize = bytes.len();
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

            // Without the asynchronous and temporal-processing flags VideoToolbox
            // delivers the picture through the callback before this call returns.
            let decode_flags = if self.low_latency { 0 } else { DECODE_ASYNC };
            let mut info_flags: VTDecodeInfoFlags = 0;
            let decode_status =
                VTDecompressionSessionDecodeFrame(self.session, sample, decode_flags, std::ptr::null_mut(), &mut info_flags);
            CFRelease(sample as *const c_void);
            if decode_status != 0 {
                return Err(VideoFileError::with_code("VTDecompressionSessionDecodeFrame", decode_status));
            }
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

    fn wait_for_frames(&self) -> Result<(), VideoFileError> {
        if !self.session.is_null() {
            // SAFETY: the decoder retains this session and its callback state.
            let status = unsafe { VTDecompressionSessionWaitForAsynchronousFrames(self.session) };
            if status != 0 {
                return Err(VideoFileError::with_code("VTDecompressionSessionWaitForAsynchronousFrames", status));
            }
        }
        Ok(())
    }

    pub fn flush_into(&mut self, out: &mut Vec<DecodedFrame>) -> Result<(), VideoFileError> {
        self.wait_for_frames()?;
        self.drain_into(out)
    }
}

// SAFETY: see `AppleStreamEncoder`'s identical `Send` impl in
// apple_stream_encoder.rs — same reasoning (opaque refcounted VideoToolbox
// session object, no thread affinity, caller-enforced exclusive access).
unsafe impl Send for AppleStreamDecoder {}

impl Drop for AppleStreamDecoder {
    fn drop(&mut self) {
        let _ = self.close_session();
    }
}
