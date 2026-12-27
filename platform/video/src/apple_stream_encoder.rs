//! macOS backend for the low-latency stream encoder: `VTCompressionSession`
//! driven directly (not `AVAssetWriter`, which has no raw-NAL seam).
//!
//! GPU picture pushes return the packets VideoToolbox has finished so far.
//! CPU frame pushes, surface pushes and `flush` complete all submitted frames
//! before draining the output callback's queue.

use crate::annex_b;
use crate::apple_encoder::REQUIRE_HARDWARE_ENCODER;
use crate::apple_texture_intake::TextureIntake;
use crate::stream_encoder::{EncodeTimings, EncodedPacket, EncoderCaps, StreamEncoderOs, StreamTile, StreamTuning, StreamVideoCodec, VideoStreamEncoderOptions};
use crate::surface::{GpuCompletion, SurfaceFormat, SurfaceHandle, SurfaceKind};
use crate::VideoFileError;
use makepad_apple_sys::*;
use std::os::raw::c_void;
use std::sync::Mutex;

const HNS_TIMESCALE: CMTimeScale = 10_000_000;

// These keys are here by their values, not their symbols, so an app can start on a system without them.
/// macOS 12+: a CFNumber: the highest frame QP; the encoder drops pictures rather than exceed it.
const MAX_ALLOWED_FRAME_QP: &str = "MaxAllowedFrameQP";
/// macOS 12+: a CFBoolean indicating support for per-frame base QP requests.
const SUPPORTS_BASE_FRAME_QP: &str = "SupportsBaseFrameQP";
/// macOS 12+: a CFNumber requesting the base QP for this picture.
const BASE_FRAME_QP: &str = "BaseFrameQP";
/// macOS 11.3+: the encoder's low-latency mode (no frame reordering, a short rate-control
/// window), set at session creation.
const ENABLE_LOW_LATENCY_RATE_CONTROL: &str = "EnableLowLatencyRateControl";

#[link(name = "VideoToolbox", kind = "framework")]
extern "C" {
    fn VTSessionCopyProperty(
        session: VTCompressionSessionRef,
        key: *const c_void,
        allocator: CFAllocatorRef,
        value_out: *mut CFTypeRef,
    ) -> OSStatus;
}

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

struct EncoderShared {
    packets: Vec<EncodedPacket>,
    done: usize,
    /// First unreported callback failure. A zero status with a null sample means a dropped picture.
    error: Option<OSStatus>,
}

/// True when the sample's attachments array does NOT carry
/// `kCMSampleAttachmentKey_NotSync` — the standard VideoToolbox convention
/// for "this is a sync sample" (keyframe).
unsafe fn sample_is_keyframe(sample_buffer: CMSampleBufferRef) -> bool {
    let attachments = CMSampleBufferGetSampleAttachmentsArray(sample_buffer, 0);
    if attachments.is_null() || CFArrayGetCount(attachments) == 0 {
        return true;
    }
    let dict = CFArrayGetValueAtIndex(attachments, 0) as CFDictionaryRef;
    CFDictionaryContainsKey(dict, kCMSampleAttachmentKey_NotSync as *const c_void) == 0
}

unsafe extern "C" fn encode_output_callback(
    output_callback_ref_con: *mut c_void,
    _source_frame_ref_con: *mut c_void,
    status: OSStatus,
    _info_flags: VTEncodeInfoFlags,
    sample_buffer: CMSampleBufferRef,
) {
    let packet = if status == 0 && !sample_buffer.is_null() {
        Some(packet_from_sample(sample_buffer))
    } else {
        None
    };
    let shared = &*(output_callback_ref_con as *const Mutex<EncoderShared>);
    let mut guard = shared.lock().unwrap_or_else(|error| error.into_inner());
    if let Some(packet) = packet {
        guard.packets.push(packet);
    } else {
        guard.error.get_or_insert(status);
    }
    guard.done += 1;
}

unsafe fn packet_from_sample(sample_buffer: CMSampleBufferRef) -> EncodedPacket {
    let is_key = sample_is_keyframe(sample_buffer);
    let pts_100ns = cmtime_to_hns(CMSampleBufferGetPresentationTimeStamp(sample_buffer));

    let mut out = Vec::new();
    if is_key {
        let format_desc = CMSampleBufferGetFormatDescription(sample_buffer);
        if !format_desc.is_null() {
            let hevc = CMFormatDescriptionGetMediaSubType(format_desc) == kCMVideoCodecType_HEVC;
            let get = if hevc { CMVideoFormatDescriptionGetHEVCParameterSetAtIndex } else { CMVideoFormatDescriptionGetH264ParameterSetAtIndex };
            // the count comes with the first one (H.264: SPS, PPS; H.265: VPS, SPS, PPS)
            let mut count: usize = if hevc { 3 } else { 2 };
            let mut index = 0usize;
            while index < count {
                let mut ptr: *const u8 = std::ptr::null();
                let mut size: usize = 0;
                let mut nal_header_len: i32 = 0;
                let st = get(format_desc, index, &mut ptr, &mut size, &mut count, &mut nal_header_len);
                if st != 0 {
                    break;
                }
                if !ptr.is_null() && size > 0 {
                    let nal = std::slice::from_raw_parts(ptr, size);
                    annex_b::push_annex_b_nal(&mut out, nal);
                }
                index += 1;
            }
        }
    }
    let block = CMSampleBufferGetDataBuffer(sample_buffer);
    if !block.is_null() {
        let len = CMBlockBufferGetDataLength(block);
        if len > 0 {
            let mut avcc = vec![0u8; len as usize];
            let st = CMBlockBufferCopyDataBytes(block, 0, len, avcc.as_mut_ptr() as *mut c_void);
            if st == 0 {
                out.extend_from_slice(&annex_b::avcc_to_annex_b(&avcc));
            }
        }
    }
    EncodedPacket { data: out, pts_100ns, is_key }
}

unsafe fn set_bool_property(session: VTCompressionSessionRef, key: CFStringRef, value: bool) {
    let v = if value { kCFBooleanTrue } else { kCFBooleanFalse };
    VTSessionSetProperty(session as *mut c_void, key, v as *const c_void);
}

unsafe fn supports_base_frame_qp(session: VTCompressionSessionRef) -> bool {
    let mut value = std::ptr::null();
    let status = makepad_objc_sys::rc::autoreleasepool(|| VTSessionCopyProperty(
        session, str_to_nsstring(SUPPORTS_BASE_FRAME_QP) as *const c_void, std::ptr::null(), &mut value,
    ));
    let supported = status == 0 && value == kCFBooleanTrue;
    if !value.is_null() {
        CFRelease(value);
    }
    supported
}

/// The fast mode's bound on bursts: at most twice the rate over any four display periods (the
/// standard rate control averages over a longer window than a live view's link buffers).
unsafe fn set_data_rate_limit(session: VTCompressionSessionRef, kbps: u32, fps: u32) {
    let seconds: f64 = 4.0 / fps.max(1) as f64;
    let bytes: i64 = (kbps as f64 * 1000.0 / 8.0 * 2.0 * seconds) as i64;
    let b = CFNumberCreate(std::ptr::null(), kCFNumberSInt64Type, &bytes as *const i64 as *const c_void);
    let s = CFNumberCreate(std::ptr::null(), kCFNumberFloat64Type, &seconds as *const f64 as *const c_void);
    if !b.is_null() && !s.is_null() {
        let values = [b as *const c_void, s as *const c_void];
        let array = CFArrayCreate(std::ptr::null(), values.as_ptr(), 2, &kCFTypeArrayCallBacks as *const u8 as *const c_void);
        if !array.is_null() {
            VTSessionSetProperty(session as *mut c_void, kVTCompressionPropertyKey_DataRateLimits, array as *const c_void);
            CFRelease(array as *const c_void);
        }
    }
    for n in [b, s] {
        if !n.is_null() {
            CFRelease(n as *const c_void);
        }
    }
}

/// The session's answer (0: taken).
unsafe fn set_i32_property(session: VTCompressionSessionRef, key: CFStringRef, value: i32) -> OSStatus {
    let num = CFNumberCreate(std::ptr::null(), kCFNumberSInt32Type, &value as *const i32 as *const c_void);
    if num.is_null() {
        return -1;
    }
    let status = VTSessionSetProperty(session as *mut c_void, key, num as *const c_void);
    CFRelease(num as *const c_void);
    status
}

pub struct AppleStreamEncoder {
    session: VTCompressionSessionRef,
    shared: Box<Mutex<EncoderShared>>,
    pushed: usize,
    width: u32,
    height: u32,
    frame_duration: CMTime,
    force_keyframe: bool,
    hevc: bool,
    full_chroma: bool,
    bitrate_kbps: u32,
    fps: u32,
    /// The fastest encode (see `new`): its burst limit follows the rate.
    fast: bool,
    /// The low-latency controller's capability, or None for another controller.
    low_latency_frame_qp: Option<bool>,
    frame_qp: Option<i32>,
    /// The QP ceiling asked for and the session's answer to it (0: taken), for the description.
    max_qp: Option<(u32, OSStatus)>,
    /// Packed NV12 surfaces into the encoder's NV12 buffers (made on the first one).
    intake: Option<TextureIntake>,
    timings: EncodeTimings,
}

impl AppleStreamEncoder {
    fn new(options: &VideoStreamEncoderOptions, tuning: StreamTuning) -> Result<Self, VideoFileError> {
        if options.constrained_baseline && (options.codec != StreamVideoCodec::H264 || options.full_chroma) {
            return Err(VideoFileError::new("the constrained baseline profile is H.264 4:2:0 only"));
        }
        let codec_type = match options.codec {
            StreamVideoCodec::H264 if options.full_chroma => return Err(VideoFileError::new("Apple 4:4:4 encoding requires HEVC")),
            StreamVideoCodec::H264 => kCMVideoCodecType_H264,
            StreamVideoCodec::Hevc => kCMVideoCodecType_HEVC,
            StreamVideoCodec::Vp9 | StreamVideoCodec::Av1 => {
                return Err(VideoFileError::new(format!("Apple stream encoder does not support {:?}", options.codec)));
            }
        };
        let shared = Box::new(Mutex::new(EncoderShared { packets: Vec::new(), done: 0, error: None }));
        let refcon = shared.as_ref() as *const Mutex<EncoderShared> as *mut c_void;
        let mut session: VTCompressionSessionRef = std::ptr::null_mut();
        // a live view (`low_latency`): its best pictures per bit (`sharp`) in the encoder's
        // low-latency mode (macOS 11.3+: a short rate-control window); its fastest encode in the
        // standard mode (the low-latency one took 16.6 ms for a 2016x3168 HEVC picture on an M4,
        // the standard one 9.2 ms; it refuses `PrioritizeEncodingSpeedOverQuality`), its bursts
        // bounded by `DataRateLimits` instead
        let fast = options.low_latency && !tuning.sharp;
        let low_latency_controller = options.low_latency && !fast && !options.full_chroma;
        let status = makepad_objc_sys::rc::autoreleasepool(|| unsafe {
            // The low-latency rate controller restricts profile selection. Full chroma uses
            // the hardware encoder's automatic profile, with real-time and no reordering below.
            let key = if options.full_chroma {
                str_to_nsstring(REQUIRE_HARDWARE_ENCODER)
            } else if low_latency_controller {
                str_to_nsstring(ENABLE_LOW_LATENCY_RATE_CONTROL)
            } else { nil };
            let spec: ObjcId = if key.is_null() { nil } else {
                msg_send![class!(NSDictionary), dictionaryWithObject: kCFBooleanTrue as ObjcId forKey: key]
            };
            // Let VideoToolbox select the HEVC range extensions profile from the source format.
            let attrs: ObjcId = if options.full_chroma {
                let format: ObjcId = msg_send![class!(NSNumber), numberWithUnsignedInt: kCVPixelFormatType_444YpCbCr8BiPlanarVideoRange];
                msg_send![class!(NSDictionary), dictionaryWithObject: format forKey: kCVPixelBufferPixelFormatTypeKey as ObjcId]
            } else { nil };
            VTCompressionSessionCreate(
                std::ptr::null(),
                options.width,
                options.height,
                codec_type,
                spec as *const c_void,
                attrs as *const c_void,
                std::ptr::null_mut(),
                Some(encode_output_callback),
                refcon,
                &mut session,
            )
        });
        if status != 0 || session.is_null() {
            return Err(VideoFileError::with_code("VTCompressionSessionCreate", status));
        }
        unsafe {
            set_bool_property(session, kVTCompressionPropertyKey_RealTime, true);
            set_bool_property(session, kVTCompressionPropertyKey_AllowFrameReordering, false);
            // The 4:4:4 encoder schedules a key every 30 pictures for zero, so give it the longest interval.
            let keyint = if options.full_chroma && options.keyint == 0 { i32::MAX } else { options.keyint as i32 };
            set_i32_property(session, kVTCompressionPropertyKey_MaxKeyFrameInterval, keyint);
            set_i32_property(
                session,
                kVTCompressionPropertyKey_AverageBitRate,
                (options.bitrate_kbps as i64 * 1000).min(i32::MAX as i64) as i32,
            );
            set_i32_property(session, kVTCompressionPropertyKey_ExpectedFrameRate, options.fps as i32);
            // the fastest encode: speed over quality (macOS 12+), never slowed down to save power
            // (a picture is due every display period)
            if fast {
                set_bool_property(session, kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality, true);
                set_bool_property(session, kVTCompressionPropertyKey_MaximizePowerEfficiency, false);
                set_data_rate_limit(session, options.bitrate_kbps, options.fps);
            }
            // The VUI says BT.709 (primaries, transfer, matrix) and the source is limited range, as
            // the Linux and Windows hosts write it: viewers show exactly what the stream says.
            let (p, t, m, _) = crate::VideoColor::BT709.h273();
            for (key, value) in [
                (kVTCompressionPropertyKey_ColorPrimaries, CVColorPrimariesGetStringForIntegerCodePoint(p as i32)),
                (kVTCompressionPropertyKey_TransferFunction, CVTransferFunctionGetStringForIntegerCodePoint(t as i32)),
                (kVTCompressionPropertyKey_YCbCrMatrix, CVYCbCrMatrixGetStringForIntegerCodePoint(m as i32)),
            ] {
                VTSessionSetProperty(session as *mut c_void, key, value as *const c_void);
            }
            if matches!(options.codec, StreamVideoCodec::H264) {
                // Constrained baseline by the value of `kVTProfileLevel_H264_ConstrainedBaseline_AutoLevel`
                // (macOS 12), not its symbol, so nothing here needs that system to start: an older
                // one refuses the value below. VideoToolbox's plain baseline level declares
                // profile 66 without constraint_set1, which is not what a decoder was promised.
                // Frame reordering is off above for every stream: no profile has B-frames.
                let profile = if options.constrained_baseline {
                    str_to_nsstring("H264_ConstrainedBaseline_AutoLevel") as *const c_void
                } else {
                    kVTProfileLevel_H264_Main_AutoLevel as *const c_void
                };
                let status = VTSessionSetProperty(session as *mut c_void, kVTCompressionPropertyKey_ProfileLevel, profile);
                // A decoder that takes baseline alone must never get another profile.
                if options.constrained_baseline && status != 0 {
                    VTCompressionSessionInvalidate(session);
                    CFRelease(session as *const c_void);
                    return Err(VideoFileError::with_code("VTSessionSetProperty(ProfileLevel: H.264 constrained baseline)", status));
                }
            }
            let prep_status = VTCompressionSessionPrepareToEncodeFrames(session);
            if prep_status != 0 {
                VTCompressionSessionInvalidate(session);
                CFRelease(session as *const c_void);
                return Err(VideoFileError::with_code("VTCompressionSessionPrepareToEncodeFrames", prep_status));
            }
        }
        Ok(Self {
            session,
            shared,
            pushed: 0,
            width: options.width,
            height: options.height,
            frame_duration: CMTime {
                value: 1,
                timescale: options.fps.max(1) as CMTimeScale,
                flags: kCMTimeFlags_Valid,
                epoch: 0,
            },
            force_keyframe: false,
            hevc: options.codec == StreamVideoCodec::Hevc,
            full_chroma: options.full_chroma,
            bitrate_kbps: options.bitrate_kbps,
            fps: options.fps,
            fast,
            low_latency_frame_qp: low_latency_controller.then(|| unsafe { supports_base_frame_qp(session) }),
            frame_qp: None,
            max_qp: None,
            intake: None,
            timings: EncodeTimings::default(),
        })
    }

    /// Copy the tight NV12 or NV24 planes into CoreVideo's possibly padded rows.
    unsafe fn make_pixel_buffer(&self, frame: &[u8]) -> Result<CVPixelBufferRef, VideoFileError> {
        let mut pixel_buffer: CVPixelBufferRef = std::ptr::null_mut();
        let status = CVPixelBufferCreate(
            std::ptr::null(),
            self.width as usize,
            self.height as usize,
            if self.full_chroma { kCVPixelFormatType_444YpCbCr8BiPlanarVideoRange } else { kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange },
            std::ptr::null(),
            &mut pixel_buffer,
        );
        if status != 0 || pixel_buffer.is_null() {
            return Err(VideoFileError::with_code("CVPixelBufferCreate", status));
        }
        let status = CVPixelBufferLockBaseAddress(pixel_buffer, 0);
        if status != 0 {
            CVPixelBufferRelease(pixel_buffer);
            return Err(VideoFileError::with_code("CVPixelBufferLockBaseAddress", status));
        }
        let width = self.width as usize;
        let height = self.height as usize;
        let y_size = width * height;
        let (y_plane, uv_plane) = frame.split_at(y_size);

        let y_dst = CVPixelBufferGetBaseAddressOfPlane(pixel_buffer, 0) as *mut u8;
        let y_stride = CVPixelBufferGetBytesPerRowOfPlane(pixel_buffer, 0);
        for row in 0..height {
            let src = &y_plane[row * width..(row + 1) * width];
            std::ptr::copy_nonoverlapping(src.as_ptr(), y_dst.add(row * y_stride), src.len());
        }

        let uv_dst = CVPixelBufferGetBaseAddressOfPlane(pixel_buffer, 1) as *mut u8;
        let uv_stride = CVPixelBufferGetBytesPerRowOfPlane(pixel_buffer, 1);
        let (uv_height, uv_row_bytes) = if self.full_chroma { (height, width * 2) } else { (height / 2, width) };
        for row in 0..uv_height {
            let src = &uv_plane[row * uv_row_bytes..(row + 1) * uv_row_bytes];
            std::ptr::copy_nonoverlapping(src.as_ptr(), uv_dst.add(row * uv_stride), src.len());
        }
        let status = CVPixelBufferUnlockBaseAddress(pixel_buffer, 0);
        if status != 0 {
            CVPixelBufferRelease(pixel_buffer);
            return Err(VideoFileError::with_code("CVPixelBufferUnlockBaseAddress", status));
        }
        Ok(pixel_buffer)
    }

    /// The picture in the IOSurface `surface_id` (NV12 '420v'/'420f' or BGRA: a screen
    /// capture's frame, a shared texture), encoded as it lies in GPU memory. The surface must
    /// stay alive (its owner holds it) for the call.
    unsafe fn encode_iosurface(&mut self, surface_id: u64, pts_100ns: i64) -> Result<Vec<EncodedPacket>, VideoFileError> {
        unsafe {
            let surface = IOSurfaceLookup(surface_id as IOSurfaceID);
            if surface.is_null() {
                return Err(VideoFileError::new(format!("no IOSurface {surface_id}")));
            }
            let mut pixel_buffer: CVPixelBufferRef = std::ptr::null_mut();
            let status = CVPixelBufferCreateWithIOSurface(std::ptr::null(), surface, std::ptr::null(), &mut pixel_buffer);
            CFRelease(surface as *const c_void);
            if status != 0 || pixel_buffer.is_null() {
                return Err(VideoFileError::with_code("CVPixelBufferCreateWithIOSurface", status));
            }
            self.encode_pixel_buffer(pixel_buffer, pts_100ns, true)
        }
    }

    /// Submits and releases our reference to `pixel_buffer`. VideoToolbox retains it for encoding.
    unsafe fn encode_pixel_buffer(&mut self, pixel_buffer: CVPixelBufferRef, pts_100ns: i64, wait: bool) -> Result<Vec<EncodedPacket>, VideoFileError> {
        {
            let pts = hns_time(pts_100ns);
            let frame_props: CFDictionaryRef = if let Some(qp) = self.frame_qp {
                makepad_objc_sys::rc::autoreleasepool(|| {
                    let number: ObjcId = msg_send![class!(NSNumber), numberWithInt: qp];
                    let keys = [str_to_nsstring(BASE_FRAME_QP), kVTEncodeFrameOptionKey_ForceKeyFrame as ObjcId];
                    let values = [number, kCFBooleanTrue as ObjcId];
                    let count = if self.force_keyframe { 2usize } else { 1 };
                    let dict: ObjcId = msg_send![class!(NSDictionary), alloc];
                    let dict: ObjcId = msg_send![dict, initWithObjects: values.as_ptr() forKeys: keys.as_ptr() count: count];
                    dict as CFDictionaryRef
                })
            } else if self.force_keyframe {
                let keys = [kVTEncodeFrameOptionKey_ForceKeyFrame as *const c_void];
                let values = [kCFBooleanTrue as *const c_void];
                CFDictionaryCreate(std::ptr::null(), keys.as_ptr(), values.as_ptr(), 1, std::ptr::null(), std::ptr::null())
            } else {
                std::ptr::null()
            };
            self.force_keyframe = false;
            let mut info_flags: VTEncodeInfoFlags = 0;
            let status = VTCompressionSessionEncodeFrame(
                self.session,
                pixel_buffer,
                pts,
                self.frame_duration,
                frame_props,
                std::ptr::null_mut(),
                &mut info_flags,
            );
            if !frame_props.is_null() {
                CFRelease(frame_props as *const c_void);
            }
            CVPixelBufferRelease(pixel_buffer);
            if status != 0 {
                return Err(VideoFileError::with_code("VTCompressionSessionEncodeFrame", status));
            }
        }
        self.pushed += 1;
        if wait { self.flush() } else { self.take_packets() }
    }

    fn take_packets(&self) -> Result<Vec<EncodedPacket>, VideoFileError> {
        let mut guard = self
            .shared
            .lock()
            .map_err(|_| VideoFileError::new("stream encoder output queue poisoned"))?;
        match guard.error.take() {
            Some(0) => Err(VideoFileError::new("VideoToolbox returned no sample for a picture")),
            Some(status) => Err(VideoFileError::with_code("VideoToolbox encoding callback", status)),
            None => Ok(std::mem::take(&mut guard.packets)),
        }
    }
}

/// Open the backend directly: the public constructor consults this probe's result.
fn probe_hevc_chroma_format() -> Option<u32> {
    let options = VideoStreamEncoderOptions {
        codec: StreamVideoCodec::Hevc, full_chroma: true, width: 64, height: 64, keyint: 0, ..Default::default()
    };
    let mut encoder = AppleStreamEncoder::new(&options, StreamTuning::default()).ok()?;
    let key = encoder.encode_nv12(&[128; 64 * 64 * 3], 0).ok()?.into_iter().find(|p| p.is_key)?;
    let sps = annex_b::split_annex_b(&key.data).into_iter().find(|n| annex_b::hevc_nal_unit_type(n) == annex_b::HEVC_NAL_TYPE_SPS)?;
    crate::hevc_config::sps_chroma_format_idc(sps)
}

impl StreamEncoderOs for AppleStreamEncoder {
    fn caps() -> EncoderCaps {
        EncoderCaps { full_chroma: probe_hevc_chroma_format() == Some(3), ..crate::stream_encoder::UNPROBED_CAPS }
    }

    fn open(options: &VideoStreamEncoderOptions, _tile: StreamTile, tuning: StreamTuning) -> Result<Self, VideoFileError> {
        Self::new(options, tuning)
    }

    fn encode_nv12(&mut self, nv12: &[u8], pts_100ns: i64) -> Result<Vec<EncodedPacket>, VideoFileError> {
        let us = |a: std::time::Instant, b: std::time::Instant| (b - a).as_micros().min(u32::MAX as u128) as u32;
        let t0 = std::time::Instant::now();
        let pixel_buffer = unsafe { self.make_pixel_buffer(nv12)? };
        let t1 = std::time::Instant::now();
        let out = unsafe { self.encode_pixel_buffer(pixel_buffer, pts_100ns, true) };
        self.timings = EncodeTimings { copy_us: us(t0, t1), convert_us: 0, encode_us: us(t1, std::time::Instant::now()) };
        out
    }

    fn encode_picture(&mut self, picture: &crate::GpuPicture, pts_100ns: i64) -> Result<Vec<EncodedPacket>, VideoFileError> {
        if self.full_chroma && unsafe { CVPixelBufferGetPixelFormatType(picture.buffer) } != kCVPixelFormatType_32BGRA {
            return Err(VideoFileError::new("a 4:4:4 stream requires a full-colour picture"));
        }
        // encode_pixel_buffer consumes this reference. The caller keeps the picture's reference.
        unsafe { self.encode_pixel_buffer(CVPixelBufferRetain(picture.buffer), pts_100ns, false) }
    }

    fn flush(&mut self) -> Result<Vec<EncodedPacket>, VideoFileError> {
        let status = unsafe { VTCompressionSessionCompleteFrames(self.session, kCMTimePositiveInfinity) };
        if status != 0 {
            return Err(VideoFileError::with_code("VTCompressionSessionCompleteFrames", status));
        }
        self.take_packets()
    }

    fn in_flight(&self) -> usize {
        self.pushed - self.shared.lock().unwrap_or_else(|error| error.into_inner()).done
    }

    /// An IOSurface: a BGRA or NV12 one as it lies in GPU memory; a packed NV12 one copied on the
    /// GPU into the encoder's NV12 buffer once the frame that drew it ran.
    fn encode_surface(&mut self, surface: &SurfaceHandle, tile: StreamTile, ready: &GpuCompletion, pts_100ns: i64) -> Result<Vec<EncodedPacket>, VideoFileError> {
        if surface.kind != SurfaceKind::IoSurface {
            return Err(VideoFileError::new(format!("the stream encoder takes IOSurfaces, not {surface:?}")));
        }
        if self.full_chroma && surface.format != SurfaceFormat::Bgra8 {
            return Err(VideoFileError::new("a 4:4:4 stream requires a full-colour surface"));
        }
        ready.wait(std::time::Duration::from_secs(2)).map_err(VideoFileError::new)?;
        let t1 = std::time::Instant::now();
        let us = |a: std::time::Instant, b: std::time::Instant| (b - a).as_micros().min(u32::MAX as u128) as u32;
        let whole = tile.x0 == 0 && tile.y0 == 0 && tile.source_height == self.height && surface.size[0] == self.width;
        if tile.y0 != 0 || (surface.format != SurfaceFormat::PackedNv12 && !whole) {
            return Err(VideoFileError::new(format!("the stream encoder takes columns of packed NV12 surfaces only, not {tile:?} of {surface:?}")));
        }
        match surface.format {
            SurfaceFormat::Bgra8 | SurfaceFormat::Nv12 => {
                let out = unsafe { self.encode_iosurface(surface.id, pts_100ns) };
                self.timings = EncodeTimings { copy_us: 0, convert_us: 0, encode_us: us(t1, std::time::Instant::now()) };
                out
            }
            SurfaceFormat::PackedNv12 => {
                if self.intake.is_none() {
                    self.intake = Some(TextureIntake::new()?);
                }
                let intake = self.intake.as_mut().unwrap();
                let picture = unsafe { intake.nv12_picture(surface.id, tile.x0, self.width, self.height, false)? };
                let t2 = std::time::Instant::now();
                let out = unsafe { self.encode_pixel_buffer(CVPixelBufferRetain(picture.buffer), pts_100ns, true) };
                self.timings = EncodeTimings { copy_us: us(t1, t2), convert_us: 0, encode_us: us(t2, std::time::Instant::now()) };
                out
            }
        }
    }

    fn request_keyframe(&mut self) {
        self.force_keyframe = true;
    }

    fn set_bitrate_kbps(&mut self, kbps: u32) {
        self.bitrate_kbps = kbps;
        unsafe {
            set_i32_property(self.session, kVTCompressionPropertyKey_AverageBitRate, (kbps as i64 * 1000).min(i32::MAX as i64) as i32);
            if self.fast {
                set_data_rate_limit(self.session, kbps, self.fps);
            }
        }
    }

    fn set_max_qp(&mut self, qp: u32) {
        // 0: the encoder's own range, which tops out at 51 for both codecs
        let qp = if qp == 0 { 51 } else { qp.min(51) };
        let status = makepad_objc_sys::rc::autoreleasepool(|| unsafe {
            set_i32_property(self.session, str_to_nsstring(MAX_ALLOWED_FRAME_QP) as CFStringRef, qp as i32)
        });
        self.max_qp = Some((qp, status));
        // Under a max QP the low-latency controller drops pictures to meet its rate. A per-frame
        // QP turns rate control off, and its drops with it; the caller's pacing sets the rate.
        self.frame_qp = (qp < 51 && self.low_latency_frame_qp == Some(true)).then_some(qp as i32);
    }

    fn timings(&self) -> EncodeTimings {
        self.timings
    }

    fn description(&self) -> String {
        let qp_description = match (self.frame_qp, self.max_qp) {
            (Some(qp), _) => format!(", frame QP {qp}"),
            (_, Some((qp, 0))) => format!(", max QP {qp}"),
            (_, Some((qp, status))) => format!(", max QP {qp} refused ({status})"),
            (_, None) => String::new(),
        };
        format!("{} {}{}{}x{} {} fps {} kbit/s{qp_description} (VideoToolbox)", if self.hevc { "H.265" } else { "H.264" }, if self.full_chroma { "4:4:4 " } else { "" }, if self.fast { "fast " } else { "" }, self.width, self.height, self.fps, self.bitrate_kbps)
    }
}

// SAFETY: `VTCompressionSessionRef` is an opaque, atomically-refcounted
// Core Foundation-style object with no thread-affinity requirement (unlike
// e.g. UI objects) — VideoToolbox only requires the CALLER not invoke it
// concurrently from multiple threads, which `AppleStreamEncoder`'s `&mut
// self` API already enforces (exclusive access). Moving the whole struct
// (ownership, not concurrent access) to a different thread between calls is
// sound; `makepad-asset-ai`'s realtime session holds this behind a `Mutex`
// precisely so it is never accessed from two threads at once.
unsafe impl Send for AppleStreamEncoder {}

impl Drop for AppleStreamEncoder {
    fn drop(&mut self) {
        unsafe {
            VTCompressionSessionCompleteFrames(self.session, kCMTimePositiveInfinity);
            VTCompressionSessionInvalidate(self.session);
            CFRelease(self.session as *const c_void);
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::StreamVideoCodec;
    use crate::sps::tests::assert_live_encoder_limits;

    #[test]
    fn live_encoder_sps_h264() {
        assert_live_encoder_limits(StreamVideoCodec::H264);
    }

    #[test]
    fn live_encoder_sps_hevc() {
        assert_live_encoder_limits(StreamVideoCodec::Hevc);
    }

    #[test]
    fn live_max_qp_keeps_every_picture() {
        use crate::{VideoStreamEncoder, VideoStreamEncoderOptions};

        const W: usize = 192;
        const H: usize = 128;
        let mut frame = vec![128; W * H * 3 / 2];
        let mut noise = 1u32;
        for y in &mut frame[..W * H] {
            noise = noise.wrapping_mul(1664525).wrapping_add(1013904223);
            *y = 16 + ((noise >> 24) as u8 % 220);
        }
        for codec in [StreamVideoCodec::H264, StreamVideoCodec::Hevc] {
            let options = VideoStreamEncoderOptions {
                codec, width: W as u32, height: H as u32, bitrate_kbps: 300,
                low_latency: true, keyint: 0, ..Default::default()
            };
            let mut encoder = VideoStreamEncoder::new(options).expect("open live encoder");
            encoder.set_max_qp(26);
            for i in 0..32 {
                let pts = i * 10_000_000 / i64::from(options.fps);
                let packets = encoder.push_frame_nv12(&frame, pts).expect("encode scrolling noise");
                assert_eq!(packets.len(), 1, "{codec:?} picture {i}");
                assert_eq!(packets[0].pts_100ns, pts, "{codec:?} timestamp at picture {i}");
                assert_eq!(packets[0].is_key, i == 0, "{codec:?} key at picture {i}");
                frame[..W * H].rotate_left(16 * W);
            }

            // Changing the QP keeps the GOP. An explicit key request also works with a frame QP.
            encoder.set_bitrate_kbps(4_000);
            for (i, qp) in [0, 51, 26, 26, 24].into_iter().enumerate() {
                encoder.set_max_qp(qp);
                let mode = if qp == 0 || qp == 51 { "max QP 51".into() } else { format!("frame QP {qp}") };
                let description = encoder.description();
                assert!(description.contains(&mode), "{codec:?} expected {mode} in {description}");
                let request_key = qp == 24;
                if request_key { encoder.request_keyframe(); }
                let pts = (32 + i as i64) * 10_000_000 / i64::from(options.fps);
                let packets = encoder.push_frame_nv12(&frame, pts).expect("encode after QP change");
                assert_eq!(packets.len(), 1, "{codec:?} after setting QP {qp}");
                assert_eq!(packets[0].is_key, request_key, "{codec:?} key after setting QP {qp} at {i}");
            }
        }
    }

    /// A decoder that takes constrained baseline alone gets it: the keyframe's sequence
    /// parameter set says profile 66 with constraint_set1, where the default says Main (77).
    #[test]
    fn constrained_baseline_is_what_the_stream_declares() {
        use crate::{VideoStreamEncoder, VideoStreamEncoderOptions};

        let frame = vec![128; crate::nv12::nv12_frame_size(128, 128)];
        for (constrained_baseline, profile) in [(true, 66), (false, 77)] {
            let options = VideoStreamEncoderOptions { width: 128, height: 128, keyint: 0, constrained_baseline, ..Default::default() };
            let mut encoder = VideoStreamEncoder::new(options).expect("open live encoder");
            let packets = encoder.push_frame_nv12(&frame, 0).expect("encode the first picture");
            let sps = crate::annex_b::split_annex_b(&packets[0].data).into_iter().find(|nal| crate::annex_b::nal_unit_type(nal) == 7).expect("a keyframe carries its SPS");
            assert_eq!(sps[1], profile, "profile_idc, constrained_baseline={constrained_baseline}");
            assert_eq!(sps[2] & 0x40 != 0, constrained_baseline, "constraint_set1_flag ({:#04x}), constrained_baseline={constrained_baseline}", sps[2]);
        }
        let hevc = VideoStreamEncoderOptions { codec: StreamVideoCodec::Hevc, width: 128, height: 128, constrained_baseline: true, ..Default::default() };
        assert!(VideoStreamEncoder::new(hevc).is_err(), "baseline is an H.264 profile");
    }

    #[test]
    fn live_keyint_zero_makes_only_the_first_key() {
        use crate::{VideoStreamEncoder, VideoStreamEncoderOptions};

        const W: usize = 128;
        for (codec, full_chroma, requested) in [
            (StreamVideoCodec::H264, false, None),
            (StreamVideoCodec::Hevc, false, None),
            (StreamVideoCodec::Hevc, true, None),
            (StreamVideoCodec::Hevc, true, Some(47)),
        ] {
            let options = VideoStreamEncoderOptions {
                codec, full_chroma, width: W as u32, height: W as u32, fps: 30,
                keyint: 0, low_latency: true, ..Default::default()
            };
            let mut encoder = VideoStreamEncoder::new(options).expect("open live encoder");
            encoder.set_max_qp(26);
            let size = if full_chroma { W * W * 3 } else { crate::nv12::nv12_frame_size(options.width, options.height) };
            let mut frame = vec![128; size];
            let mut keys = Vec::new();
            for i in 0..95 {
                // Move a bright horizontal stripe down one row per picture.
                frame[..W * W].fill(128);
                frame[i * W..(i + 4) * W].fill(200);
                if requested == Some(i) {
                    encoder.request_keyframe();
                }
                let pts = i as i64 * 10_000_000 / i64::from(options.fps);
                let packets = encoder.push_frame_nv12(&frame, pts).expect("encode picture");
                assert_eq!(packets.len(), 1, "{codec:?} full_chroma={full_chroma} picture {i}");
                if packets[0].is_key {
                    keys.push(i);
                }
            }
            let mut expected = vec![0];
            expected.extend(requested);
            assert_eq!(keys, expected, "{codec:?} full_chroma={full_chroma} requested={requested:?}");
        }
    }

    #[test]
    fn live_hevc_444_keeps_full_chroma() {
        use crate::{GpuCompletion, SurfaceFormat, SurfaceHandle, SurfaceKind, VideoStreamEncoder, VideoStreamEncoderOptions};

        const W: usize = 64;
        let options = VideoStreamEncoderOptions {
            codec: StreamVideoCodec::Hevc, width: W as u32, height: W as u32,
            keyint: 0, full_chroma: true, ..Default::default()
        };
        assert!(VideoStreamEncoder::new(VideoStreamEncoderOptions { codec: StreamVideoCodec::H264, ..options }).is_err(),
            "H.264 cannot preserve full chroma on Apple");
        let mut encoder = VideoStreamEncoder::new(options).expect("open full-chroma HEVC encoder");
        encoder.set_max_qp(26);
        // Equal luma throughout. The left half changes colour every column, the right every row.
        let mut nv24 = vec![128; W * W * 3];
        for (i, uv) in nv24[W * W..].chunks_exact_mut(2).enumerate() {
            let x = i % W;
            let phase = if x < W / 2 { x } else { i / W };
            uv.copy_from_slice(if phase % 2 == 0 { &[208, 48] } else { &[48, 208] });
        }
        assert_chroma_stripes(encoder.push_frame_nv12(&nv24, 0).expect("encode NV24"), "NV24");

        let bgra = bgra_stripes(W);
        let id = unsafe { super::IOSurfaceGetID(super::CVPixelBufferGetIOSurface(bgra.buffer)) };
        let surface = SurfaceHandle::new(u64::from(id), SurfaceKind::IoSurface, [W as u32; 2], SurfaceFormat::Bgra8);
        for format in [SurfaceFormat::PackedNv12, SurfaceFormat::Nv12] {
            assert!(encoder.push_surface(&surface.with(surface.size, format), &GpuCompletion::done(), 1).is_err(),
                "{format:?} has subsampled chroma");
        }
        encoder.request_keyframe();
        assert_chroma_stripes(encoder.push_surface(&surface, &GpuCompletion::done(), 333_333).expect("encode BGRA IOSurface"), "BGRA");
    }

    fn bgra_stripes(width: usize) -> crate::GpuPicture {
        use makepad_apple_sys::*;
        makepad_objc_sys::rc::autoreleasepool(|| unsafe {
            let properties: ObjcId = msg_send![class!(NSDictionary), dictionary];
            let attrs: ObjcId = msg_send![class!(NSDictionary), dictionaryWithObject: properties forKey: kCVPixelBufferIOSurfacePropertiesKey as ObjcId];
            let mut buffer = std::ptr::null_mut();
            assert_eq!(CVPixelBufferCreate(std::ptr::null(), width, width, kCVPixelFormatType_32BGRA,
                attrs.cast(), &mut buffer), 0);
            let picture = crate::GpuPicture { buffer, width: width as u32, height: width as u32 };
            assert_eq!(CVPixelBufferLockBaseAddress(buffer, 0), 0);
            let base = CVPixelBufferGetBaseAddress(buffer).cast::<u8>();
            let stride = CVPixelBufferGetBytesPerRow(buffer);
            for y in 0..width {
                let row = std::slice::from_raw_parts_mut(base.add(y * stride), width * 4);
                for (x, pixel) in row.chunks_exact_mut(4).enumerate() {
                    let phase = if x < width / 2 { x } else { y };
                    pixel.copy_from_slice(if phase % 2 == 0 { &[240, 146, 32, 255] } else { &[16, 111, 224, 255] });
                }
            }
            assert_eq!(CVPixelBufferUnlockBaseAddress(buffer, 0), 0);
            picture
        })
    }

    #[test]
    fn gpu_pictures_come_back_by_their_times() {
        use crate::{nv12, GpuPictureMaker, VideoStreamDecoder, VideoStreamEncoder, VideoStreamEncoderOptions};

        const FRAME_TIME: i64 = 166_667;
        let source = bgra_stripes(64);
        let id = unsafe { super::IOSurfaceGetID(super::CVPixelBufferGetIOSurface(source.buffer)) };
        let picture = GpuPictureMaker::new().unwrap().picture(u64::from(id), [0, 0, 64, 48]).unwrap();
        let mut encoder = VideoStreamEncoder::new(VideoStreamEncoderOptions {
            width: 64, height: 48, fps: 60, keyint: 1, low_latency: false, ..Default::default()
        }).unwrap();
        assert!(encoder.push_gpu_picture(&source, 0).is_err(), "a 64x64 picture cannot enter the 64x48 stream");

        let times = (0..8).map(|i| i * FRAME_TIME).collect::<Vec<_>>();
        let mut packets = Vec::new();
        for &pts in &times {
            packets.extend(encoder.push_gpu_picture(&picture, pts).unwrap());
        }
        packets.extend(encoder.flush().unwrap());
        let packet_times = |batch: &[super::EncodedPacket]| batch.iter().map(|p| p.pts_100ns).collect::<Vec<_>>();
        assert_eq!(packet_times(&packets), times, "one packet for each of eight GPU pictures, in push order");
        assert!(packets.iter().all(|p| p.is_key), "all eight pictures are keyframes");
        assert_eq!(encoder.in_flight(), 0, "flush completes every submitted picture");
        assert!(encoder.flush().unwrap().is_empty(), "a second flush has no packets left");

        let mut resumed = Vec::new();
        for i in 8..10 {
            resumed.extend(encoder.push_gpu_picture(&picture, i * FRAME_TIME).unwrap());
        }
        resumed.extend(encoder.flush().unwrap());
        assert_eq!(packet_times(&resumed), [8 * FRAME_TIME, 9 * FRAME_TIME], "the encoder accepts new pictures after a flush");

        let frame = vec![128; nv12::nv12_frame_size(64, 48)];
        let mut mixed = encoder.push_gpu_picture(&picture, 10 * FRAME_TIME).unwrap();
        mixed.extend(encoder.push_frame_nv12(&frame, 11 * FRAME_TIME).unwrap());
        assert_eq!(packet_times(&mixed), [10 * FRAME_TIME, 11 * FRAME_TIME], "a GPU picture still in flight comes back before the synchronous push's own");
        assert_eq!(encoder.in_flight(), 0, "a synchronous push completes every submitted picture");

        let mut decoder = VideoStreamDecoder::new(StreamVideoCodec::H264).unwrap();
        let mut frames = decoder.push_packet(&packets[0].data, packets[0].pts_100ns).unwrap();
        decoder.flush_into(&mut frames).unwrap();
        assert_eq!(frames.len(), 1, "one decoded GPU picture");
        assert_eq!((frames[0].width, frames[0].height), (64, 48), "the first packet decodes at the submitted size");
    }

    fn assert_chroma_stripes(packets: Vec<super::EncodedPacket>, input: &str) {
        use crate::{annex_b, hevc_config, VideoStreamDecoder};
        const W: usize = 64;
        let key = packets.into_iter().find(|p| p.is_key).expect("key picture");
        let sps = annex_b::split_annex_b(&key.data).into_iter()
            .find(|n| annex_b::hevc_nal_unit_type(n) == annex_b::HEVC_NAL_TYPE_SPS).expect("key contains SPS");
        assert_eq!(hevc_config::sps_chroma_format_idc(sps), Some(3), "SPS must signal 4:4:4");

        let mut decoder = VideoStreamDecoder::new_gpu(StreamVideoCodec::Hevc).expect("open GPU decoder");
        let mut frames = decoder.push_packet(&key.data, 0).expect("decode key");
        if frames.is_empty() { decoder.flush_into(&mut frames).expect("drain decoder"); }
        let picture = frames.pop().and_then(|p| p.gpu).expect("decoded GPU picture");
        assert!(picture.full_chroma, "GPU chroma plane must be full size");
        let rgb = picture.read_rgb8().expect("read GPU picture");
        assert_eq!(rgb.len(), W * W * 3);
        let blue = |x: usize, y: usize| i32::from(rgb[(y * W + x) * 3 + 2]);
        // The probe retained 159 of 160 Cb levels, spanning the blue channel after clipping.
        // Require half its 255-level swing on average, measured away from the patch edges.
        for (axis, x0, dx, dy) in [("columns", 8, 1, 0), ("rows", 40, 0, 1)] {
            let mut sum = 0;
            for y in (8..56).step_by(2) {
                for x in (x0..x0 + 16).step_by(2) {
                    sum += blue(x, y) - blue(x + dx, y + dy);
                }
            }
            let contrast = sum / (24 * 8);
            eprintln!("{input} {axis}: {contrast} blue levels");
            assert!(contrast >= 128, "{input} {axis} retained {contrast} blue levels, expected at least 128");
        }
    }
}
