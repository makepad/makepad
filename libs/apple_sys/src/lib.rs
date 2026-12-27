// stripped mac core foundation + core audio + metal layer only whats needed

// tvOS shares iOS's frameworks; without it here the whole crate compiled to
// nothing on tvOS and every `msg_send!` user lost the macro.
#![cfg(any(target_os = "macos", target_os = "ios", target_os = "tvos"))]
#![allow(non_camel_case_types)]
#![allow(non_upper_case_globals)]
#![allow(non_snake_case)]

#[cfg(target_os = "macos")]
pub mod accessibility;

#[cfg(any(target_os = "ios", target_os = "tvos"))]
pub mod ui_accessibility;

pub const fn four_char_as_u32(s: &str) -> u32 {
    let b = s.as_bytes();
    ((b[0] as u32) << 24) | ((b[1] as u32) << 16) | ((b[2] as u32) << 8) | (b[3] as u32)
}
pub use {
    makepad_objc_sys::{
        class,
        declare::{ClassDecl, ProtocolDecl},
        msg_send, objc_block, objc_block_invoke,
        runtime::{nil, Class, ObjcId, Object, Protocol, Sel, BOOL, NO, YES},
        sel, sel_impl, Encode, Encoding,
    },
    std::{ffi::c_void, os::raw::c_ulong, ptr::NonNull},
};

//use bitflags::bitflags;

pub struct RcObjcId(NonNull<Object>);

impl RcObjcId {
    pub fn from_owned(id: NonNull<Object>) -> Self {
        Self(id)
    }

    pub fn from_unowned(id: NonNull<Object>) -> Self {
        unsafe {
            let _: () = msg_send![id.as_ptr(), retain];
        }
        Self::from_owned(id)
    }

    pub fn as_id(&self) -> ObjcId {
        self.0.as_ptr()
    }

    pub fn forget(self) -> NonNull<Object> {
        unsafe {
            let _: () = msg_send![self.0.as_ptr(), retain];
        }
        self.0
    }
}

impl Clone for RcObjcId {
    fn clone(&self) -> Self {
        Self::from_unowned(self.0)
    }
}

impl Drop for RcObjcId {
    fn drop(&mut self) {
        unsafe {
            let _: () = msg_send![self.0.as_ptr(), release];
        }
    }
}

unsafe impl Send for RcObjcId {}
unsafe impl Sync for RcObjcId {}

#[link(name = "System")]
extern "C" {
    pub static _NSConcreteStackBlock: [*const c_void; 32];
    pub static _NSConcreteBogusBlock: [*const c_void; 32];
}

#[link(name = "objc")]
extern "C" {
    /// libobjc: replace an instance's class at runtime (isa swizzle).
    /// Returns the previous class.
    pub fn object_setClass(obj: ObjcId, cls: ObjcId) -> ObjcId;
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
extern "C" {
    fn dlopen(path: *const std::ffi::c_char, mode: i32) -> *mut c_void;
    #[cfg(target_os = "macos")]
    fn dlsym(handle: *mut c_void, symbol: *const std::ffi::c_char) -> *mut c_void;
}
#[cfg(any(target_os = "macos", target_os = "ios"))]
const RTLD_LAZY: i32 = 1;

/// Loads ARKit, for its first use. An app that links it starts slower and takes more memory, even if it never uses AR.
#[cfg(target_os = "ios")]
pub fn load_arkit() {
    // SAFETY: a constant path, and loading it only registers its classes.
    unsafe { dlopen(c"/System/Library/Frameworks/ARKit.framework/ARKit".as_ptr(), RTLD_LAZY) };
}

// ARKit returns homogeneous aggregates of SIMD columns in vector registers on arm64.
#[cfg(all(target_os = "ios", target_arch = "aarch64"))]
#[repr(C)]
pub struct simd_float4x4 {
    pub columns: [core::arch::aarch64::float32x4_t; 4],
}

#[cfg(all(target_os = "ios", target_arch = "aarch64"))]
#[repr(C)]
pub struct simd_float3x3 {
    pub columns: [core::arch::aarch64::float32x4_t; 3],
}

#[cfg(target_os = "ios")]
#[link(name = "UIKit", kind = "framework")]
extern "C" {
    pub static UIKeyboardFrameBeginUserInfoKey: ObjcId;
    pub static UIKeyboardFrameEndUserInfoKey: ObjcId;
    pub static UIKeyboardWillShowNotification: ObjcId;
    pub static UIKeyboardWillHideNotification: ObjcId;
    pub static UIKeyboardDidShowNotification: ObjcId;
    pub static UIKeyboardDidHideNotification: ObjcId;
    pub static UIKeyboardDidChangeFrameNotification: ObjcId;
    pub static UIKeyboardWillChangeFrameNotification: ObjcId;
    pub static UIKeyboardAnimationDurationUserInfoKey: ObjcId;
    pub static UIKeyboardAnimationCurveUserInfoKey: ObjcId;
    pub static UITextInputCurrentInputModeDidChangeNotification: ObjcId;
    pub static UIKeyInputUpArrow: ObjcId;
    pub static UIKeyInputDownArrow: ObjcId;
    pub static UIKeyInputLeftArrow: ObjcId;
    pub static UIKeyInputRightArrow: ObjcId;
    pub static UITextContentTypePassword: ObjcId;
    pub static UITextContentTypeNone: ObjcId;
    pub static UITextContentTypeUsername: ObjcId;
    pub static UITextContentTypeNewPassword: ObjcId;
    pub static UITextContentTypeEmailAddress: ObjcId;
    pub static UITextContentTypeURL: ObjcId;
    pub static UITextContentTypeFullStreetAddress: ObjcId;
    pub static UITextContentTypeTelephoneNumber: ObjcId;
    pub static UITextContentTypeOneTimeCode: ObjcId;
}

#[cfg(any(target_os = "ios", target_os = "tvos"))]
#[link(name = "UIKit", kind = "framework")]
extern "C" {
    pub fn UIApplicationMain(
        argc: i32,
        argv: *mut *mut i8,
        principal_class_name: ObjcId,
        delegate_class_name: ObjcId,
    );
}

#[link(name = "Foundation", kind = "framework")]
extern "C" {
    pub fn dispatch_queue_create(label: *const u8, attr: ObjcId) -> ObjcId;
    pub fn dispatch_get_global_queue(ident: u64, flags: u64) -> ObjcId;
    pub fn dispatch_async_f(queue: ObjcId, context: *mut c_void, work: unsafe extern "C" fn(*mut c_void));
    pub fn dispatch_release(object: ObjcId);
    pub fn _NSGetExecutablePath(buf: *mut u8, buf_size: &mut u32);

    pub fn NSLog(format: ObjcId, ...);

    pub static NSNotificationCenter: ObjcId;
    pub static NSRunLoopCommonModes: ObjcId;
    pub static NSDefaultRunLoopMode: ObjcId;
    pub static NSProcessInfo: ObjcId;
    pub fn NSStringFromClass(class: ObjcId) -> ObjcId;

    pub fn __CFStringMakeConstantString(cStr: *const ::std::os::raw::c_char) -> CFStringRef;

    pub fn CFStringGetLength(theString: CFStringRef) -> u64;
    pub fn CFStringGetBytes(
        theString: CFStringRef,
        range: CFRange,
        encoding: u32,
        lossByte: u8,
        isExternalRepresentation: bool,
        buffer: *mut u8,
        maxBufLen: u64,
        usedBufLen: *mut u64,
    ) -> u64;

}

#[link(name = "QuartzCore", kind = "framework")]
extern "C" {
    pub fn CACurrentMediaTime() -> f64;
}

#[link(name = "ImageIO", kind = "framework")]
extern "C" {
    pub static kUTTypePNG: ObjcId;
    pub fn CGImageDestinationCreateWithURL(
        url: ObjcId,
        ty: ObjcId,
        count: u64,
        options: ObjcId,
    ) -> ObjcId;
    pub fn CGImageDestinationAddImage(dest: ObjcId, img: ObjcId, props: ObjcId);
    pub fn CGImageDestinationFinalize(dest: ObjcId) -> bool;
}

#[cfg(target_os = "macos")]
#[link(name = "AppKit", kind = "framework")]
extern "C" {
    pub static NSPasteboardURLReadingFileURLsOnlyKey: ObjcId;
    pub static NSTrackingArea: ObjcId;
    pub static NSStringPboardType: ObjcId;
    pub static NSPasteboardTypeFileURL: ObjcId;
    pub static NSPasteboardTypeURL: ObjcId;
    pub static NSPasteboardTypeString: ObjcId;
    pub static NSAppearanceNameAqua: ObjcId;
    pub static NSAppearanceNameDarkAqua: ObjcId;
}

#[link(name = "Vision", kind = "framework")]
extern "C" {
    pub static VNImageRequestHandler: ObjcId;
    pub static VNRecognizeTextRequest: ObjcId;
}

pub const kCGEventLeftMouseDown: u32 = 1;
pub const kCGEventLeftMouseUp: u32 = 2;
pub const kCGMouseEventClickState: u32 = 1;
/// The process that made or posted an event (0: the hardware, the window server's HID stream).
pub const kCGEventSourceUnixProcessID: u32 = 41;
/// What the poster's event source carries as its own (`CGEventSourceSetUserData`).
pub const kCGEventSourceUserData: u32 = 42;
/// The event source's state: 1 the HID system's, 0 the session's combined, else a private one.
pub const kCGEventSourceStateID: u32 = 45;
//pub const kCGEventSourceStateHIDSystemState: u32 = 1;

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    #[cfg(target_os = "macos")]
    pub fn CGPreflightScreenCaptureAccess() -> bool;
    #[cfg(target_os = "macos")]
    pub fn CGRequestScreenCaptureAccess() -> bool;
    pub fn CGEventSourceCreate(state_id: u32) -> ObjcId;
    pub fn CGEventSetIntegerValueField(event: ObjcId, field: u32, value: u64);
    pub fn CGEventGetIntegerValueField(event: ObjcId, field: u32) -> i64;
    pub fn CGEventCreateMouseEvent(
        source: ObjcId,
        mouse_type: u32,
        pos: NSPoint,
        button: u32,
    ) -> ObjcId;
    pub fn CGEventCreateScrollWheelEvent(
        source: ObjcId,
        is_line: u32,
        wheel_count: u32,
        wheel1: i32,
        wheel2: i32,
        wheel3: i32,
    ) -> ObjcId;
    pub fn CGEventPostToPid(pid: u32, event: ObjcId);
    pub fn CGEventPost(tap: u32, event: ObjcId);

    pub fn CGWindowListCreateImage(
        rect: NSRect,
        options: u32,
        window_id: u32,
        imageoptions: u32,
    ) -> ObjcId;
    pub fn CGMainDisplayID() -> u32;
    pub fn CGDisplayPixelsHigh(display: u32) -> u64;
    #[cfg(target_os = "macos")]
    pub fn CGDisplayCopyDisplayMode(display: u32) -> *mut c_void;
    #[cfg(target_os = "macos")]
    pub fn CGDisplayModeGetWidth(mode: *mut c_void) -> usize;
    #[cfg(target_os = "macos")]
    pub fn CGDisplayModeGetPixelWidth(mode: *mut c_void) -> usize;
    #[cfg(target_os = "macos")]
    pub fn CGDisplayModeRelease(mode: *mut c_void);
    /// Pointer lock (FPS mouse capture): 0 freezes the hardware cursor
    /// while NSEvent deltaX/deltaY keep flowing; nonzero restores normal
    /// cursor-follows-mouse behaviour. boolean_t is a 32-BIT int — declared
    /// as Rust `bool` the register's undefined upper bits made `false`
    /// arrive nonzero and the disassociation silently never engaged.
    pub fn CGAssociateMouseAndMouseCursorPosition(connected: u32) -> i32;
    pub fn CGDisplayHideCursor(display: u32) -> i32;
    pub fn CGDisplayShowCursor(display: u32) -> i32;
    /// Global display coordinates, top-left origin. Generates no events.
    pub fn CGWarpMouseCursorPosition(point: NSPoint) -> i32;
    /// After a warp, macOS suppresses local hardware events for 0.25s by
    /// default — freezing look deltas after every recapture. Zeroing the
    /// interval is the standard pointer-lock companion call (deprecated but
    /// universally used; SDL does the same).
    pub fn CGSetLocalEventsSuppressionInterval(seconds: f64) -> i32;
    pub fn CGColorCreateGenericRGB(red: f64, green: f64, blue: f64, alpha: f64) -> ObjcId;
}

#[link(name = "Metal", kind = "framework")]
extern "C" {
    pub fn MTLCreateSystemDefaultDevice() -> ObjcId;
    #[cfg(target_os = "macos")]
    pub fn MTLCopyAllDevices() -> ObjcId; //TODO: Array
    /// The devices (+1) and, through `observer` (+0), the token `MTLRemoveDeviceObserver` takes;
    /// `handler` is a block `(device, notification name)` the system copies.
    #[cfg(target_os = "macos")]
    pub fn MTLCopyAllDevicesWithObserver(observer: *mut ObjcId, handler: *const c_void) -> ObjcId;
    #[cfg(target_os = "macos")]
    pub fn MTLRemoveDeviceObserver(observer: ObjcId);
    #[cfg(target_os = "macos")]
    pub static MTLDeviceWasRemovedNotification: ObjcId;
}

#[link(name = "AVFoundation", kind = "framework")]
extern "C" {
    pub static AVAudioUnitComponentManager: ObjcId;
    pub static AVAudioUnit: ObjcId;
    pub static AVCaptureDevice: ObjcId;
    pub static AVAudioFormat: ObjcId;
    pub static AVAudioChannelLayout: ObjcId;
    pub static AVAudioSession: ObjcId;
    pub static AVMediaTypeVideo: ObjcId;
    pub static AVMediaTypeAudio: ObjcId;
    pub static AVCaptureSession: ObjcId;
    pub static AVCaptureDeviceInput: ObjcId;
    pub static AVCaptureVideoDataOutput: ObjcId;
    pub static AVAudioSessionCategoryMultiRoute: ObjcId;
    pub static AVAudioSessionRouteChangeNotification: ObjcId;
    pub static AVCaptureDeviceWasConnectedNotification: ObjcId;
    pub static AVCaptureDeviceWasDisconnectedNotification: ObjcId;
}

// AVAssetReader / AVAssetWriter settings keys for the video FILE codec seam
// (platform/src/os/apple/video_file_{encoder,decoder}.rs).
#[link(name = "AVFoundation", kind = "framework")]
extern "C" {
    pub static AVFileTypeMPEG4: ObjcId;
    pub static AVVideoCodecKey: ObjcId;
    pub static AVVideoWidthKey: ObjcId;
    pub static AVVideoHeightKey: ObjcId;
    pub static AVVideoCompressionPropertiesKey: ObjcId;
    pub static AVVideoAverageBitRateKey: ObjcId;
    pub static AVVideoExpectedSourceFrameRateKey: ObjcId;
    pub static AVVideoMaxKeyFrameIntervalKey: ObjcId;
    /// The colour a writer tags (and converts to): a dictionary of the
    /// primaries, transfer function and YCbCr matrix keys below, whose values
    /// are the CoreVideo colour strings (`CV*GetStringForIntegerCodePoint`).
    pub static AVVideoColorPropertiesKey: ObjcId;
    pub static AVVideoColorPrimariesKey: ObjcId;
    pub static AVVideoTransferFunctionKey: ObjcId;
    pub static AVVideoYCbCrMatrixKey: ObjcId;
    pub static AVVideoCodecTypeHEVC: ObjcId;
    pub static AVVideoCodecTypeH264: ObjcId;
    pub static AVFormatIDKey: ObjcId;
    pub static AVSampleRateKey: ObjcId;
    pub static AVNumberOfChannelsKey: ObjcId;
    pub static AVEncoderBitRateKey: ObjcId;
    pub static AVLinearPCMBitDepthKey: ObjcId;
    pub static AVLinearPCMIsFloatKey: ObjcId;
    pub static AVLinearPCMIsBigEndianKey: ObjcId;
    pub static AVLinearPCMIsNonInterleaved: ObjcId;
}

#[link(name = "CoreLocation", kind = "framework")]
extern "C" {
    pub static kCLLocationAccuracyBest: f64;
    pub static kCLLocationAccuracyNearestTenMeters: f64;
}

#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct CLLocationCoordinate2D {
    pub latitude: f64,
    pub longitude: f64,
}

unsafe impl Encode for CLLocationCoordinate2D {
    fn encode() -> Encoding {
        let encoding = format!(
            "{{CLLocationCoordinate2D={}{}}}",
            f64::encode().as_str(),
            f64::encode().as_str()
        );
        unsafe { Encoding::from_str(&encoding) }
    }
}

pub type CMFormatDescriptionRef = ObjcId;
pub const kCMPixelFormat_422YpCbCr8: u32 = four_char_as_u32("2vuy");
pub const kCMPixelFormat_422YpCbCr8_yuvs: u32 = four_char_as_u32("yuvs");
pub const kCMVideoCodecType_H264: u32 = four_char_as_u32("avc1");
pub const kCMVideoCodecType_HEVC: u32 = four_char_as_u32("hvc1");
pub const kCMVideoCodecType_JPEG: u32 = four_char_as_u32("jpeg");
pub const kCMVideoCodecType_JPEG_OpenDML: u32 = four_char_as_u32("dmb1");
pub const kCMPixelFormat_8IndexedGray_WhiteIsZero: u32 = 0x00000028;
pub const kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange: u32 = four_char_as_u32("420v");
pub const kCVPixelFormatType_444YpCbCr8BiPlanarVideoRange: u32 = four_char_as_u32("444v");
pub const kCVPixelFormatType_420YpCbCr8BiPlanarFullRange: u32 = four_char_as_u32("420f");
pub const kCVPixelFormatType_420YpCbCr8Planar: u32 = four_char_as_u32("y420");
pub const kCVPixelFormatType_32BGRA: u32 = four_char_as_u32("BGRA");

#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub struct CMVideoDimensions {
    pub width: i32,
    pub height: i32,
}

pub type CMTimeValue = i64;
pub type CMTimeScale = i32;
pub type CMTimeEpoch = i64;
pub type CMTimeFlags = u32;

pub const kCMTimeFlags_Valid: CMTimeFlags = 1 << 0;
pub const kCMTimeFlags_HasBeenRounded: CMTimeFlags = 1 << 1;
pub const kCMTimeFlags_PositiveInfinity: CMTimeFlags = 1 << 2;
pub const kCMTimeFlags_NegativeInfinity: CMTimeFlags = 1 << 3;
pub const kCMTimeFlags_Indefinite: CMTimeFlags = 1 << 4;
pub const kCMTimeFlags_ImpliedValueFlagsMask: CMTimeFlags =
    kCMTimeFlags_PositiveInfinity | kCMTimeFlags_NegativeInfinity | kCMTimeFlags_Indefinite;

#[repr(C)]
#[derive(Debug, Copy, Clone, Default)]
pub struct CMTime {
    pub value: CMTimeValue,
    pub timescale: CMTimeScale,
    pub flags: CMTimeFlags,
    pub epoch: CMTimeEpoch,
}

#[repr(C)]
#[derive(Debug, Copy, Clone, Default)]
pub struct CMTimeRange {
    pub start: CMTime,
    pub duration: CMTime,
}

/// Returns the end time of a `CMTimeRange` (start + duration).
#[inline]
pub fn CMTimeRangeGetEnd(range: CMTimeRange) -> CMTime {
    // Inline the semantics of CMTimeAdd — sufficient for non-edge-case values.
    // Both CMTime values have the same timescale coming from AVFoundation.
    if range.start.timescale == range.duration.timescale {
        CMTime {
            value: range.start.value + range.duration.value,
            timescale: range.start.timescale,
            flags: range.start.flags,
            epoch: range.start.epoch,
        }
    } else {
        // Different timescales: convert to common timescale (start's)
        let ts = range.start.timescale as i64;
        let dur_ts = range.duration.timescale as i64;
        let converted = if dur_ts != 0 {
            range.duration.value * ts / dur_ts
        } else {
            0
        };
        CMTime {
            value: range.start.value + converted,
            timescale: range.start.timescale,
            flags: range.start.flags,
            epoch: range.start.epoch,
        }
    }
}

pub const kCMTimeInvalid: CMTime = CMTime {
    value: 0,
    timescale: 0,
    flags: 0,
    epoch: 0,
};

pub const kCMTimePositiveInfinity: CMTime = CMTime {
    value: 0,
    timescale: 0,
    flags: kCMTimeFlags_Valid | kCMTimeFlags_PositiveInfinity,
    epoch: 0,
};

#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub struct CMSampleTimingInfo {
    pub duration: CMTime,
    pub presentationTimeStamp: CMTime,
    pub decodeTimeStamp: CMTime,
}

pub type CMSampleBufferRef = *mut c_void;
pub type CMBlockBufferRef = *mut c_void;

#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub struct __CVBuffer {
    _unused: [u8; 0],
}
pub type CVBufferRef = *mut __CVBuffer;
pub type CVImageBufferRef = CVBufferRef;
pub type CVPixelBufferRef = CVImageBufferRef;
pub type CVPixelBufferLockFlags = u64;
pub type CVReturn = i32;
pub type CVMetalTextureCacheRef = *mut c_void;
pub type CVMetalTextureRef = *mut c_void;

#[link(name = "CoreMedia", kind = "framework")]
extern "C" {
    pub static kCMSampleAttachmentKey_NotSync: CFStringRef;

    pub fn CMVideoFormatDescriptionGetDimensions(
        videoDesc: CMFormatDescriptionRef,
    ) -> CMVideoDimensions;
    pub fn CMFormatDescriptionGetMediaSubType(desc: CMFormatDescriptionRef) -> u32;

    pub fn CMVideoFormatDescriptionCreateFromH264ParameterSets(
        allocator: *const c_void,
        parameterSetCount: usize,
        parameterSetPointers: *const *const u8,
        parameterSetSizes: *const usize,
        nalUnitHeaderLength: i32,
        formatDescriptionOut: *mut CMFormatDescriptionRef,
    ) -> OSStatus;

    pub fn CMVideoFormatDescriptionCreateFromHEVCParameterSets(
        allocator: *const c_void,
        parameterSetCount: usize,
        parameterSetPointers: *const *const u8,
        parameterSetSizes: *const usize,
        nalUnitHeaderLength: i32,
        extensions: CFDictionaryRef,
        formatDescriptionOut: *mut CMFormatDescriptionRef,
    ) -> OSStatus;

    pub fn CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
        videoDesc: CMFormatDescriptionRef,
        parameterSetIndex: usize,
        parameterSetPointerOut: *mut *const u8,
        parameterSetSizeOut: *mut usize,
        parameterSetCountOut: *mut usize,
        nalUnitHeaderLengthOut: *mut i32,
    ) -> OSStatus;

    pub fn CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
        videoDesc: CMFormatDescriptionRef,
        parameterSetIndex: usize,
        parameterSetPointerOut: *mut *const u8,
        parameterSetSizeOut: *mut usize,
        parameterSetCountOut: *mut usize,
        nalUnitHeaderLengthOut: *mut i32,
    ) -> OSStatus;

    pub fn CMSampleBufferGetImageBuffer(sbuf: CMSampleBufferRef) -> CVImageBufferRef;
    pub fn CMSampleBufferGetNumSamples(sbuf: CMSampleBufferRef) -> isize;
    pub fn CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
        sbuf: CMSampleBufferRef,
        size_needed: *mut usize,
        list: *mut AudioBufferList,
        size: usize,
        structure_allocator: CFAllocatorRef,
        block_allocator: CFAllocatorRef,
        flags: u32,
        block: *mut CMBlockBufferRef,
    ) -> OSStatus;
    /// The codec's own sample-description extensions — for HEVC this is where
    /// the ready-made `hvcC` atom lives, which an mp4 needs verbatim.
    pub fn CMFormatDescriptionGetExtension(
        desc: CMFormatDescriptionRef,
        extensionKey: CFStringRef,
    ) -> *const c_void;
    pub fn CMSampleBufferGetFormatDescription(sbuf: CMSampleBufferRef) -> CMFormatDescriptionRef;
    pub fn CMSampleBufferGetDataBuffer(sbuf: CMSampleBufferRef) -> CMBlockBufferRef;
    pub fn CMSampleBufferDataIsReady(sbuf: CMSampleBufferRef) -> BOOL;
    // CoreMedia declares this parameter as CoreFoundation `Boolean` (a u8 on
    // every Apple arch), not Objective-C `BOOL` (`bool` on arm64, `signed
    // char` on x86_64) — the old signature only compiled on arm64.
    pub fn CMSampleBufferGetSampleAttachmentsArray(
        sbuf: CMSampleBufferRef,
        createIfNecessary: Boolean,
    ) -> CFArrayRef;
    pub fn CMSampleBufferGetPresentationTimeStamp(sbuf: CMSampleBufferRef) -> CMTime;

    pub fn CMBlockBufferGetDataLength(theBuffer: CMBlockBufferRef) -> i32;
    pub fn CMBlockBufferCopyDataBytes(
        theSourceBuffer: CMBlockBufferRef,
        offsetToData: i32,
        dataLength: i32,
        destination: *mut c_void,
    ) -> OSStatus;

    pub fn CMBlockBufferCreateWithMemoryBlock(
        structureAllocator: *const c_void,
        memoryBlock: *mut c_void,
        blockLength: usize,
        blockAllocator: *const c_void,
        customBlockSource: *const c_void,
        offsetToData: usize,
        dataLength: usize,
        flags: u32,
        blockBufferOut: *mut CMBlockBufferRef,
    ) -> OSStatus;

    pub fn CMSampleBufferCreateReady(
        allocator: *const c_void,
        dataBuffer: CMBlockBufferRef,
        formatDescription: CMFormatDescriptionRef,
        numSamples: i32,
        numSampleTimingEntries: i32,
        sampleTimingArray: *const CMSampleTimingInfo,
        numSampleSizeEntries: i32,
        sampleSizeArray: *const usize,
        sampleBufferOut: *mut CMSampleBufferRef,
    ) -> OSStatus;

    pub fn CMTimeMakeWithSeconds(seconds: f64, preferredTimescale: i32) -> CMTime;
    pub fn CMTimeGetSeconds(time: CMTime) -> f64;
    pub static kCMTimeZero: CMTime;
    pub fn CMTimeRangeGetIntersection(range: CMTimeRange, other: CMTimeRange) -> CMTimeRange;
    pub fn CMTimeAdd(lhs: CMTime, rhs: CMTime) -> CMTime;
    pub fn CMTimeCompare(lhs: CMTime, rhs: CMTime) -> i32;

    // Video file codec seam (AVAssetReader/Writer backends).
    pub fn CMAudioFormatDescriptionCreate(
        allocator: *const c_void,
        asbd: *const CAudioStreamBasicDescription,
        layoutSize: usize,
        layout: *const c_void,
        magicCookieSize: usize,
        magicCookie: *const c_void,
        extensions: CFDictionaryRef,
        formatDescriptionOut: *mut CMFormatDescriptionRef,
    ) -> OSStatus;

    pub fn CMAudioFormatDescriptionGetStreamBasicDescription(
        desc: CMFormatDescriptionRef,
    ) -> *const CAudioStreamBasicDescription;

    pub fn CMAudioSampleBufferCreateReadyWithPacketDescriptions(
        allocator: *const c_void,
        dataBuffer: CMBlockBufferRef,
        formatDescription: CMFormatDescriptionRef,
        numSamples: isize,
        presentationTimeStamp: CMTime,
        packetDescriptions: *const c_void,
        sampleBufferOut: *mut CMSampleBufferRef,
    ) -> OSStatus;

    pub fn CMBlockBufferAssureBlockMemory(theBuffer: CMBlockBufferRef) -> OSStatus;

    pub fn CMBlockBufferReplaceDataBytes(
        sourceBytes: *const c_void,
        destinationBuffer: CMBlockBufferRef,
        offsetIntoDestination: usize,
        dataLength: usize,
    ) -> OSStatus;
}

#[link(name = "CoreVideo", kind = "framework")]
extern "C" {
    pub static kCVPixelBufferWidthKey: CFStringRef;
    pub static kCVPixelBufferHeightKey: CFStringRef;
    pub static kCVPixelBufferPixelFormatTypeKey: CFStringRef;
    pub static kCVPixelBufferIOSurfacePropertiesKey: CFStringRef;
    pub static kCVPixelBufferOpenGLESCompatibilityKey: CFStringRef;
    pub static kCVPixelBufferMetalCompatibilityKey: CFStringRef;
    /// Colour attachments of an image buffer (and, under the same names, the
    /// extensions of a video format description).
    pub static kCVImageBufferColorPrimariesKey: CFStringRef;
    pub static kCVImageBufferTransferFunctionKey: CFStringRef;
    pub static kCVImageBufferYCbCrMatrixKey: CFStringRef;
    /// H.273 code points of the CoreVideo colour strings, both ways
    /// (0 / null for one CoreVideo does not name).
    pub fn CVColorPrimariesGetIntegerCodePointForString(s: CFStringRef) -> i32;
    pub fn CVTransferFunctionGetIntegerCodePointForString(s: CFStringRef) -> i32;
    pub fn CVYCbCrMatrixGetIntegerCodePointForString(s: CFStringRef) -> i32;
    pub fn CVColorPrimariesGetStringForIntegerCodePoint(code: i32) -> CFStringRef;
    pub fn CVTransferFunctionGetStringForIntegerCodePoint(code: i32) -> CFStringRef;
    pub fn CVYCbCrMatrixGetStringForIntegerCodePoint(code: i32) -> CFStringRef;
    pub fn CVBufferCopyAttachment(buffer: CVPixelBufferRef, key: CFStringRef, mode: *mut u32) -> *const c_void;
    /// `mode`: 1 = kCVAttachmentMode_ShouldPropagate.
    pub fn CVBufferSetAttachment(buffer: CVPixelBufferRef, key: CFStringRef, value: *const c_void, mode: u32);
    /// A pixel buffer over an existing IOSurface (no copy).
    pub fn CVPixelBufferCreateWithIOSurface(
        allocator: CFAllocatorRef,
        surface: *mut c_void,
        pixel_buffer_attributes: CFDictionaryRef,
        pixel_buffer_out: *mut CVPixelBufferRef,
    ) -> CVReturn;
    pub fn CVPixelBufferCreate(
        allocator: *const c_void,
        width: usize,
        height: usize,
        pixelFormatType: u32,
        pixelBufferAttributes: *const c_void,
        pixelBufferOut: *mut CVPixelBufferRef,
    ) -> CVReturn;
    pub fn CVPixelBufferLockBaseAddress(
        pixelBuffer: CVPixelBufferRef,
        lockFlags: CVPixelBufferLockFlags,
    ) -> CVReturn;
    pub fn CVPixelBufferUnlockBaseAddress(
        pixelBuffer: CVPixelBufferRef,
        unlockFlags: CVPixelBufferLockFlags,
    ) -> CVReturn;
    pub fn CVPixelBufferGetDataSize(pixelBuffer: CVPixelBufferRef) -> std::os::raw::c_ulong;
    pub fn CVPixelBufferGetBaseAddress(pixelBuffer: CVPixelBufferRef) -> *mut c_void;
    pub fn CVPixelBufferGetWidth(pixelBuffer: CVPixelBufferRef) -> usize;
    pub fn CVPixelBufferGetHeight(pixelBuffer: CVPixelBufferRef) -> usize;
    pub fn CVPixelBufferGetBytesPerRow(pixelBuffer: CVPixelBufferRef) -> usize;
    pub fn CVPixelBufferGetPixelFormatType(pixelBuffer: CVPixelBufferRef) -> u32;
    pub fn CVPixelBufferIsPlanar(pixelBuffer: CVPixelBufferRef) -> bool;
    pub fn CVPixelBufferGetPlaneCount(pixelBuffer: CVPixelBufferRef) -> usize;
    pub fn CVPixelBufferGetWidthOfPlane(pixelBuffer: CVPixelBufferRef, planeIndex: usize) -> usize;
    pub fn CVPixelBufferGetHeightOfPlane(pixelBuffer: CVPixelBufferRef, planeIndex: usize)
        -> usize;
    pub fn CVPixelBufferGetBytesPerRowOfPlane(
        pixelBuffer: CVPixelBufferRef,
        planeIndex: usize,
    ) -> usize;
    pub fn CVPixelBufferGetBaseAddressOfPlane(
        pixelBuffer: CVPixelBufferRef,
        planeIndex: usize,
    ) -> *mut c_void;
    pub fn CVPixelBufferRelease(pixelBuffer: CVPixelBufferRef);
    pub fn CVPixelBufferRetain(pixelBuffer: CVPixelBufferRef) -> CVPixelBufferRef;
    pub fn CVPixelBufferGetIOSurface(pixelBuffer: CVPixelBufferRef) -> IOSurfaceRef;
    pub fn CVPixelBufferCreateWithPlanarBytes(
        allocator: *const c_void,
        width: usize,
        height: usize,
        pixelFormatType: u32,
        dataPtr: *mut c_void,
        dataSize: usize,
        numberOfPlanes: usize,
        planeBaseAddress: *mut *mut c_void,
        planeWidth: *mut usize,
        planeHeight: *mut usize,
        planeBytesPerRow: *mut usize,
        releaseCallback: Option<
            unsafe extern "C" fn(*mut c_void, *const c_void, usize, usize, *const *const c_void),
        >,
        releaseRefCon: *mut c_void,
        pixelBufferAttributes: *const c_void,
        pixelBufferOut: *mut CVPixelBufferRef,
    ) -> CVReturn;

    pub fn CVMetalTextureCacheCreate(
        allocator: *mut c_void,
        cacheAttributes: *mut c_void,
        metalDevice: ObjcId,
        textureAttributes: *mut c_void,
        cacheOut: *mut CVMetalTextureCacheRef,
    ) -> CVReturn;

    pub fn CVMetalTextureCacheCreateTextureFromImage(
        allocator: *mut c_void,
        textureCache: CVMetalTextureCacheRef,
        sourceImage: CVImageBufferRef,
        textureAttributes: *mut c_void,
        pixelFormat: u64,
        width: usize,
        height: usize,
        planeIndex: usize,
        textureOut: *mut CVMetalTextureRef,
    ) -> CVReturn;

    pub fn CVMetalTextureGetTexture(texture: CVMetalTextureRef) -> ObjcId;

    pub fn CVMetalTextureCacheFlush(textureCache: CVMetalTextureCacheRef, options: u64);
}

pub type VTCompressionSessionRef = *mut c_void;
pub type VTDecompressionSessionRef = *mut c_void;
pub type VTEncodeInfoFlags = u32;
pub type VTDecodeInfoFlags = u32;

pub type VTCompressionOutputCallback = Option<
    unsafe extern "C" fn(
        outputCallbackRefCon: *mut c_void,
        sourceFrameRefCon: *mut c_void,
        status: OSStatus,
        infoFlags: VTEncodeInfoFlags,
        sampleBuffer: CMSampleBufferRef,
    ),
>;

pub type VTDecompressionOutputCallback = Option<
    unsafe extern "C" fn(
        decompressionOutputRefCon: *mut c_void,
        sourceFrameRefCon: *mut c_void,
        status: OSStatus,
        infoFlags: VTDecodeInfoFlags,
        imageBuffer: CVImageBufferRef,
        presentationTimeStamp: CMTime,
        presentationDuration: CMTime,
    ),
>;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VTDecompressionOutputCallbackRecord {
    pub decompressionOutputCallback: VTDecompressionOutputCallback,
    pub decompressionOutputRefCon: *mut c_void,
}

#[link(name = "VideoToolbox", kind = "framework")]
extern "C" {
    pub static kVTCompressionPropertyKey_RealTime: CFStringRef;
    pub static kVTCompressionPropertyKey_AverageBitRate: CFStringRef;
    pub static kVTCompressionPropertyKey_ExpectedFrameRate: CFStringRef;
    pub static kVTCompressionPropertyKey_MaxKeyFrameInterval: CFStringRef;
    pub static kVTCompressionPropertyKey_AllowFrameReordering: CFStringRef;
    pub static kVTCompressionPropertyKey_ProfileLevel: CFStringRef;
    pub static kVTCompressionPropertyKey_ColorPrimaries: CFStringRef;
    pub static kVTCompressionPropertyKey_TransferFunction: CFStringRef;
    pub static kVTCompressionPropertyKey_YCbCrMatrix: CFStringRef;
    pub static kVTProfileLevel_H264_Main_AutoLevel: CFStringRef;
    pub static kVTProfileLevel_H264_High_AutoLevel: CFStringRef;
    pub static kVTProfileLevel_HEVC_Main_AutoLevel: CFStringRef;
    pub static kVTCompressionPropertyKey_Quality: CFStringRef;
    /// macOS 12+: a CFBoolean: the encoder spends less time per picture at some cost in quality.
    pub static kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality: CFStringRef;
    /// macOS 10.14+: a CFBoolean: the encoder saves power (and runs slower) where it can.
    pub static kVTCompressionPropertyKey_MaximizePowerEfficiency: CFStringRef;
    /// A CFArray of byte count, seconds pairs: hard limits on the stream's rate over those windows.
    pub static kVTCompressionPropertyKey_DataRateLimits: CFStringRef;
    /// macOS 12+: a CFNumber: the highest frame QP; the encoder drops pictures rather than exceed it.
    pub static kVTCompressionPropertyKey_MaxAllowedFrameQP: CFStringRef;
    /// A CFBoolean indicating support for per-frame base QP requests.
    pub static kVTCompressionPropertyKey_SupportsBaseFrameQP: CFStringRef;
    /// A CFNumber requesting the base QP for this picture.
    pub static kVTEncodeFrameOptionKey_BaseFrameQP: CFStringRef;
    /// The dictionary of codec atoms hung off a format description, keyed by
    /// atom name (`hvcC` for HEVC).
    pub static kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms: CFStringRef;
    /// A CFBoolean: the stream's samples are full range.
    pub static kCMFormatDescriptionExtension_FullRangeVideo: CFStringRef;
    pub static kVTEncodeFrameOptionKey_ForceKeyFrame: CFStringRef;

    pub fn VTCompressionSessionCreate(
        allocator: *const c_void,
        width: u32,
        height: u32,
        codecType: u32,
        encoderSpecification: *const c_void,
        imageBufferAttributes: *const c_void,
        compressedDataAllocator: *mut c_void,
        outputCallback: VTCompressionOutputCallback,
        refcon: *mut c_void,
        compressionSessionOut: *mut VTCompressionSessionRef,
    ) -> OSStatus;

    pub fn VTCompressionSessionPrepareToEncodeFrames(session: VTCompressionSessionRef) -> OSStatus;

    pub fn VTCompressionSessionEncodeFrame(
        session: VTCompressionSessionRef,
        imageBuffer: CVImageBufferRef,
        presentationTimeStamp: CMTime,
        duration: CMTime,
        frameProperties: *const c_void,
        sourceFrameRefcon: *mut c_void,
        infoFlagsOut: *mut VTEncodeInfoFlags,
    ) -> OSStatus;

    pub fn VTCompressionSessionCompleteFrames(
        session: VTCompressionSessionRef,
        completeUntilPresentationTimeStamp: CMTime,
    ) -> OSStatus;

    pub fn VTCompressionSessionInvalidate(session: VTCompressionSessionRef);

    pub fn VTDecompressionSessionCreate(
        allocator: *const c_void,
        videoFormatDescription: CMFormatDescriptionRef,
        videoDecoderSpecification: *const c_void,
        destinationImageBufferAttributes: *const c_void,
        outputCallback: *const VTDecompressionOutputCallbackRecord,
        decompressionSessionOut: *mut VTDecompressionSessionRef,
    ) -> OSStatus;

    pub fn VTDecompressionSessionDecodeFrame(
        session: VTDecompressionSessionRef,
        sampleBuffer: CMSampleBufferRef,
        decodeFlags: u32,
        sourceFrameRefCon: *mut c_void,
        infoFlagsOut: *mut VTDecodeInfoFlags,
    ) -> OSStatus;

    pub fn VTDecompressionSessionWaitForAsynchronousFrames(
        session: VTDecompressionSessionRef,
    ) -> OSStatus;

    pub fn VTDecompressionSessionInvalidate(session: VTDecompressionSessionRef);

    pub fn VTSessionSetProperty(
        session: *mut c_void,
        propertyKey: CFStringRef,
        propertyValue: *const c_void,
    ) -> OSStatus;

    pub fn VTIsHardwareEncodeSupported(codecType: u32) -> BOOL;
    pub fn VTIsHardwareDecodeSupported(codecType: u32) -> BOOL;

    // Video file codec seam: hardware-encoder probe (the public API —
    // VTIsHardwareEncodeSupported above is NOT an exported symbol on macOS,
    // see apple_media.rs's dlsym workaround).
    pub static kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder: CFStringRef;
    /// macOS 11.3+: the encoder's low-latency mode (no frame reordering, a short rate-control
    /// window), set at session creation.
    pub static kVTVideoEncoderSpecification_EnableLowLatencyRateControl: CFStringRef;
    pub fn VTCopySupportedPropertyDictionaryForEncoder(
        width: i32,
        height: i32,
        codecType: u32,
        encoderSpecification: CFDictionaryRef,
        encoderIDOut: *mut CFStringRef,
        supportedPropertiesOut: *mut CFDictionaryRef,
    ) -> OSStatus;
}

// Foundation

#[repr(C)]
#[derive(Copy, Clone)]
pub struct CFRange {
    pub location: u64,
    pub length: u64,
}

pub const kCFStringEncodingUTF8: u32 = 134217984;
pub const kCGWindowListOptionIncludingWindow: u32 = 1 << 3;
pub const kCGWindowImageBoundsIgnoreFraming: u32 = 1 << 0;

#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct NSPoint {
    pub x: f64,
    pub y: f64,
}

unsafe impl Encode for NSPoint {
    fn encode() -> Encoding {
        let encoding = format!(
            "{{CGPoint={}{}}}",
            f64::encode().as_str(),
            f64::encode().as_str()
        );
        unsafe { Encoding::from_str(&encoding) }
    }
}

#[repr(C)]
#[derive(Copy, Debug, Clone)]
pub struct NSSize {
    pub width: f64,
    pub height: f64,
}

unsafe impl Encode for NSSize {
    fn encode() -> Encoding {
        let encoding = format!(
            "{{CGSize={}{}}}",
            f64::encode().as_str(),
            f64::encode().as_str()
        );
        unsafe { Encoding::from_str(&encoding) }
    }
}

#[repr(C)]
#[derive(Copy, Debug, Clone)]
pub struct NSRect {
    pub origin: NSPoint,
    pub size: NSSize,
}

unsafe impl Encode for NSRect {
    fn encode() -> Encoding {
        let encoding = format!(
            "{{CGRect={}{}}}",
            NSPoint::encode().as_str(),
            NSSize::encode().as_str()
        );
        unsafe { Encoding::from_str(&encoding) }
    }
}

#[repr(C)]
#[derive(Copy, Debug, Clone)]
pub struct UIEdgeInsets {
    pub top: f64,
    pub left: f64,
    pub bottom: f64,
    pub right: f64,
}

unsafe impl Encode for UIEdgeInsets {
    fn encode() -> Encoding {
        let encoding = format!(
            "{{UIEdgeInsets={}{}{}{}}}",
            f64::encode().as_str(),
            f64::encode().as_str(),
            f64::encode().as_str(),
            f64::encode().as_str()
        );
        unsafe { Encoding::from_str(&encoding) }
    }
}

pub const NSURLSessionResponseAllow: u64 = 1;

#[repr(u64)] // NSUInteger
pub enum NSEventModifierFlags {
    NSAlphaShiftKeyMask = 1 << 16,
    NSShiftKeyMask = 1 << 17,
    NSControlKeyMask = 1 << 18,
    NSAlternateKeyMask = 1 << 19,
    NSCommandKeyMask = 1 << 20,
    NSNumericPadKeyMask = 1 << 21,
    NSHelpKeyMask = 1 << 22,
    NSFunctionKeyMask = 1 << 23,
    NSDeviceIndependentModifierFlagsMask = 0xffff0000,
}
pub const NSTrackignActiveAlways: u64 = 0x80;
pub const NSTrackingInVisibleRect: u64 = 0x200;
pub const NSTrackingMouseEnteredAndExited: u64 = 0x01;
pub const NSTrackingMouseMoved: u64 = 0x02;
pub const NSTrackingCursorUpdate: u64 = 0x04;

pub const UTF8_ENCODING: usize = 4;

pub fn nsstring_to_string(string: ObjcId) -> String {
    unsafe {
        let utf8_string: *const std::os::raw::c_uchar = msg_send![string, UTF8String];
        let utf8_len: usize = msg_send![string, lengthOfBytesUsingEncoding: UTF8_ENCODING];
        let slice = std::slice::from_raw_parts(utf8_string, utf8_len);
        std::str::from_utf8_unchecked(slice).to_owned()
    }
}

pub fn str_to_nsstring(input: &str) -> ObjcId {
    unsafe {
        let ns_string: ObjcId = msg_send![class!(NSString), alloc];
        let ns_string: ObjcId = msg_send![
            ns_string,
            initWithBytes: input.as_ptr()
            length: input.len()
            encoding: UTF8_ENCODING as ObjcId
        ];
        let _: () = msg_send![ns_string, autorelease];
        ns_string
    }
}

// NSSearchPathDirectory constants for iOS
pub const NSApplicationSupportDirectory: u64 = 14;
pub const NSCachesDirectory: u64 = 13;
pub const NSUserDomainMask: u64 = 1;

#[repr(u64)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum NSWindowTitleVisibility {
    NSWindowTitleVisible = 0,
    NSWindowTitleHidden = 1,
}

#[derive(Clone, Copy, Debug, PartialEq)]
#[repr(u64)] // NSUInteger
pub enum NSEventType {
    NSLeftMouseDown = 1,
    NSLeftMouseUp = 2,
    NSRightMouseDown = 3,
    NSRightMouseUp = 4,
    NSMouseMoved = 5,
    NSLeftMouseDragged = 6,
    NSRightMouseDragged = 7,
    NSMouseEntered = 8,
    NSMouseExited = 9,
    NSKeyDown = 10,
    NSKeyUp = 11,
    NSFlagsChanged = 12,
    NSAppKitDefined = 13,
    NSSystemDefined = 14,
    NSApplicationDefined = 15,
    NSPeriodic = 16,
    NSCursorUpdate = 17,
    NSScrollWheel = 22,
    NSTabletPoint = 23,
    NSTabletProximity = 24,
    NSOtherMouseDown = 25,
    NSOtherMouseUp = 26,
    NSOtherMouseDragged = 27,
    NSEventTypeGesture = 29,
    NSEventTypeMagnify = 30,
    NSEventTypeSwipe = 31,
    NSEventTypeRotate = 18,
    NSEventTypeBeginGesture = 19,
    NSEventTypeEndGesture = 20,
    NSEventTypePressure = 34,
}

#[repr(u64)] // NSUInteger
pub enum NSEventMask {
    NSLeftMouseDownMask = 1 << NSEventType::NSLeftMouseDown as u64,
    NSLeftMouseUpMask = 1 << NSEventType::NSLeftMouseUp as u64,
    NSRightMouseDownMask = 1 << NSEventType::NSRightMouseDown as u64,
    NSRightMouseUpMask = 1 << NSEventType::NSRightMouseUp as u64,
    NSMouseMovedMask = 1 << NSEventType::NSMouseMoved as u64,
    NSLeftMouseDraggedMask = 1 << NSEventType::NSLeftMouseDragged as u64,
    NSRightMouseDraggedMask = 1 << NSEventType::NSRightMouseDragged as u64,
    NSMouseEnteredMask = 1 << NSEventType::NSMouseEntered as u64,
    NSMouseExitedMask = 1 << NSEventType::NSMouseExited as u64,
    NSKeyDownMask = 1 << NSEventType::NSKeyDown as u64,
    NSKeyUpMask = 1 << NSEventType::NSKeyUp as u64,
    NSFlagsChangedMask = 1 << NSEventType::NSFlagsChanged as u64,
    NSAppKitDefinedMask = 1 << NSEventType::NSAppKitDefined as u64,
    NSSystemDefinedMask = 1 << NSEventType::NSSystemDefined as u64,
    NSApplicationDefinedMask = 1 << NSEventType::NSApplicationDefined as u64,
    NSPeriodicMask = 1 << NSEventType::NSPeriodic as u64,
    NSCursorUpdateMask = 1 << NSEventType::NSCursorUpdate as u64,
    NSScrollWheelMask = 1 << NSEventType::NSScrollWheel as u64,
    NSTabletPointMask = 1 << NSEventType::NSTabletPoint as u64,
    NSTabletProximityMask = 1 << NSEventType::NSTabletProximity as u64,
    NSOtherMouseDownMask = 1 << NSEventType::NSOtherMouseDown as u64,
    NSOtherMouseUpMask = 1 << NSEventType::NSOtherMouseUp as u64,
    NSOtherMouseDraggedMask = 1 << NSEventType::NSOtherMouseDragged as u64,
    NSEventMaskGesture = 1 << NSEventType::NSEventTypeGesture as u64,
    NSEventMaskSwipe = 1 << NSEventType::NSEventTypeSwipe as u64,
    NSEventMaskRotate = 1 << NSEventType::NSEventTypeRotate as u64,
    NSEventMaskBeginGesture = 1 << NSEventType::NSEventTypeBeginGesture as u64,
    NSEventMaskEndGesture = 1 << NSEventType::NSEventTypeEndGesture as u64,
    NSEventMaskPressure = 1 << NSEventType::NSEventTypePressure as u64,
    NSAnyEventMask = 0xffffffffffffffff,
}

#[repr(u64)] // NSUInteger
pub enum NSWindowStyleMask {
    NSBorderlessWindowMask = 0,
    NSTitledWindowMask = 1 << 0,
    NSClosableWindowMask = 1 << 1,
    NSMiniaturizableWindowMask = 1 << 2,
    NSResizableWindowMask = 1 << 3,
    NSUtilityWindowMask = 1 << 4,

    NSTexturedBackgroundWindowMask = 1 << 8,
    NSNonactivatingPanelWindowMask = 1 << 7,

    NSUnifiedTitleAndToolbarWindowMask = 1 << 12,

    NSFullScreenWindowMask = 1 << 14,

    NSFullSizeContentViewWindowMask = 1 << 15,
}

pub const NSWindowCollectionBehaviorCanJoinAllSpaces: u64 = 1 << 0;
pub const NSWindowCollectionBehaviorFullScreenAuxiliary: u64 = 1 << 8;

pub const NSNormalWindowLevel: i64 = 0;
pub const NSFloatingWindowLevel: i64 = 3;
pub const NSStatusWindowLevel: i64 = 25;
pub const NSPopUpMenuWindowLevel: i64 = 101;

#[repr(u64)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum NSApplicationActivationOptions {
    NSApplicationActivateAllWindows = 1 << 0,
    NSApplicationActivateIgnoringOtherApps = 1 << 1,
}

#[repr(i64)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum NSApplicationActivationPolicy {
    NSApplicationActivationPolicyRegular = 0,
    NSApplicationActivationPolicyAccessory = 1,
    NSApplicationActivationPolicyProhibited = 2,
    NSApplicationActivationPolicyERROR = -1,
}

#[repr(u64)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum NSBackingStoreType {
    NSBackingStoreRetained = 0,
    NSBackingStoreNonretained = 1,
    NSBackingStoreBuffered = 2,
}

#[repr(C)]
pub struct NSRange {
    pub location: u64,
    pub length: u64,
}
/*
impl NSRange {
    #[inline]
    pub fn new(location: u64, length: u64) -> NSRange {
        NSRange {location, length}
    }
}*/

unsafe impl Encode for NSRange {
    fn encode() -> Encoding {
        let encoding = format!(
            // TODO: Verify that this is correct
            "{{NSRange={}{}}}",
            u64::encode().as_str(),
            u64::encode().as_str(),
        );
        unsafe { Encoding::from_str(&encoding) }
    }
}

pub trait NSMutableAttributedString: Sized {
    unsafe fn alloc(_: Self) -> ObjcId {
        msg_send![class!(NSMutableAttributedString), alloc]
    }

    unsafe fn init(self) -> ObjcId;
    // *mut NSMutableAttributedString
    unsafe fn init_with_string(self, string: ObjcId) -> ObjcId;
    unsafe fn init_with_attributed_string(self, string: ObjcId) -> ObjcId;

    unsafe fn string(self) -> ObjcId;
    // *mut NSString
    unsafe fn mutable_string(self) -> ObjcId;
    // *mut NSMutableString
    unsafe fn length(self) -> u64;
}

impl NSMutableAttributedString for ObjcId {
    unsafe fn init(self) -> ObjcId {
        msg_send![self, init]
    }

    unsafe fn init_with_string(self, string: ObjcId) -> ObjcId {
        msg_send![self, initWithString: string]
    }

    unsafe fn init_with_attributed_string(self, string: ObjcId) -> ObjcId {
        msg_send![self, initWithAttributedString: string]
    }

    unsafe fn string(self) -> ObjcId {
        msg_send![self, string]
    }

    unsafe fn mutable_string(self) -> ObjcId {
        msg_send![self, mutableString]
    }

    unsafe fn length(self) -> u64 {
        msg_send![self, length]
    }
}

// Metal API

#[repr(u64)]
#[derive(Clone, Debug)]
pub enum MTLLoadAction {
    DontCare = 0,
    Load = 1,
    Clear = 2,
}

#[repr(u64)]
#[derive(Clone, Debug)]
pub enum MTLStoreAction {
    DontCare = 0,
    Store = 1,
    MultisampleResolve = 2,
    StoreAndMultisampleResolve = 3,
    Unknown = 4,
    CustomSampleDepthStore = 5,
}

#[repr(C)]
#[derive(Clone, Debug)]
pub struct MTLClearColor {
    pub red: f64,
    pub green: f64,
    pub blue: f64,
    pub alpha: f64,
}

#[repr(u64)]
#[allow(non_camel_case_types)]
#[derive(Debug, Copy, Clone, Hash, PartialEq, Eq)]
pub enum MTLPixelFormat {
    Invalid = 0,
    R8Unorm = 10,
    R16Float = 25,
    RG8Unorm = 30,
    R32Uint = 53,
    R32Float = 55,
    RG16Float = 65,
    RGBA8Unorm = 70,
    BGRA8Unorm = 80,
    BGRA8Unorm_sRGB = 81,
    RGBA16Float = 115,
    RGBA32Float = 125,
    BC5_RGUnorm = 142,
    BC7_RGBAUnorm = 152,
    ASTC_4x4_LDR = 204,
    Depth32Float = 252,
    //Stencil8 = 253,
    //Depth24Unorm_Stencil8 = 255,
    //Depth32Float_Stencil8 = 260,
}

#[repr(u64)]
#[allow(non_camel_case_types)]
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum MTLBlendFactor {
    Zero = 0,
    One = 1,
    SourceColor = 2,
    OneMinusSourceColor = 3,
    SourceAlpha = 4,
    OneMinusSourceAlpha = 5,
    DestinationColor = 6,
    OneMinusDestinationColor = 7,
    DestinationAlpha = 8,
    OneMinusDestinationAlpha = 9,
    SourceAlphaSaturated = 10,
    BlendColor = 11,
    OneMinusBlendColor = 12,
    BlendAlpha = 13,
    OneMinusBlendAlpha = 14,
    Source1Color = 15,
    OneMinusSource1Color = 16,
    Source1Alpha = 17,
    OneMinusSource1Alpha = 18,
}

#[repr(u64)]
#[allow(non_camel_case_types)]
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum MTLBlendOperation {
    Add = 0,
    Subtract = 1,
    ReverseSubtract = 2,
    Min = 3,
    Max = 4,
}

#[repr(u64)]
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum MTLPrimitiveType {
    Point = 0,
    Line = 1,
    LineStrip = 2,
    Triangle = 3,
    TriangleStrip = 4,
}

#[repr(u64)]
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum MTLIndexType {
    UInt16 = 0,
    UInt32 = 1,
}

#[repr(u64)]
pub enum MTLCompareFunction {
    Never = 0,
    Less = 1,
    Equal = 2,
    LessEqual = 3,
    Greater = 4,
    NotEqual = 5,
    GreaterEqual = 6,
    Always = 7,
}

#[repr(u64)]
#[allow(non_camel_case_types)]
#[derive(Copy, Clone, Debug, Hash, PartialEq, Eq)]
pub enum MTLTextureType {
    D1 = 0,
    D1Array = 1,
    D2 = 2,
    D2Array = 3,
    D2Multisample = 4,
    Cube = 5,
    CubeArray = 6,
    D3 = 7,
    D2MultisampleArray = 8,
}

#[repr(u64)]
#[allow(non_camel_case_types)]
pub enum MTLTextureUsage {
    Unknown = 0x0000,
    ShaderRead = 0x0001,
    ShaderWrite = 0x0002,
    RenderTarget = 0x0004,
    PixelFormatView = 0x0010,
}

#[repr(u64)]
#[allow(non_camel_case_types)]
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum MTLStorageMode {
    Shared = 0,
    Managed = 1,
    Private = 2,
    Memoryless = 3,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct MTLOrigin {
    pub x: u64,
    pub y: u64,
    pub z: u64,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct MTLSize {
    pub width: u64,
    pub height: u64,
    pub depth: u64,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct MTLRegion {
    pub origin: MTLOrigin,
    pub size: MTLSize,
}

#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct MTLViewport {
    pub originX: f64,
    pub originY: f64,
    pub width: f64,
    pub height: f64,
    pub znear: f64,
    pub zfar: f64,
}

#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct MTLScissorRect {
    pub x: u64,
    pub y: u64,
    pub width: u64,
    pub height: u64,
}

#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct CGSize {
    pub width: f64,
    pub height: f64,
}

#[repr(u64)]
#[allow(non_camel_case_types)]
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum MTLCPUCacheMode {
    DefaultCache = 0,
    WriteCombined = 1,
}

#[repr(u64)]
#[allow(non_camel_case_types)]
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum MTLHazardTrackingMode {
    Default = 0,
    Untracked = 1,
    Tracked = 2,
}

pub const MTLResourceCPUCacheModeShift: u64 = 0;
pub const MTLResourceCPUCacheModeMask: u64 = 0xf << MTLResourceCPUCacheModeShift;

pub const MTLResourceStorageModeShift: u64 = 4;
pub const MTLResourceStorageModeMask: u64 = 0xf << MTLResourceStorageModeShift;

pub const MTLResourceHazardTrackingModeShift: u64 = 8;
pub const MTLResourceHazardTrackingModeMask: u64 = 0x3 << MTLResourceHazardTrackingModeShift;

#[allow(non_upper_case_globals)]
pub struct MTLResourceOptions;
impl MTLResourceOptions {
    pub const CPUCacheModeDefaultCache: u64 =
        (MTLCPUCacheMode::DefaultCache as u64) << MTLResourceCPUCacheModeShift;
    pub const CPUCacheModeWriteCombined: u64 =
        (MTLCPUCacheMode::WriteCombined as u64) << MTLResourceCPUCacheModeShift;

    pub const HazardTrackingModeUntracked: u64 =
        (MTLHazardTrackingMode::Untracked as u64) << MTLResourceHazardTrackingModeShift;
    pub const HazardTrackingModeTracked: u64 =
        (MTLHazardTrackingMode::Tracked as u64) << MTLResourceHazardTrackingModeShift;

    pub const StorageModeShared: u64 =
        (MTLStorageMode::Shared as u64) << MTLResourceStorageModeShift;
    pub const StorageModeManaged: u64 =
        (MTLStorageMode::Managed as u64) << MTLResourceStorageModeShift;
    pub const StorageModePrivate: u64 =
        (MTLStorageMode::Private as u64) << MTLResourceStorageModeShift;
    pub const StorageModeMemoryless: u64 =
        (MTLStorageMode::Memoryless as u64) << MTLResourceStorageModeShift;
}

#[repr(u64)]
pub enum NSDragOperation {
    None = 0,
    Copy = 1,
    Link = 2,
    Move = 16,
}

unsafe impl Encode for NSDragOperation {
    fn encode() -> Encoding {
        let encoding = format!("Q");
        unsafe { Encoding::from_str(&encoding) }
    }
}

#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub struct __CFString {
    _unused: [u8; 0],
}
pub type CFStringRef = *const __CFString;
pub type CFTypeRef = *const c_void;
pub type CFArrayRef = *const c_void;
pub type CFSetRef = *const c_void;
pub type CFDictionaryRef = *const c_void;
pub type CFAllocatorRef = *const c_void;
pub type CFNumberRef = *const c_void;
pub type CFBooleanRef = *const c_void;
pub type CFDataRef = *const c_void;
pub type CFErrorRef = *const c_void;
pub type CFRunLoopRef = *mut c_void;
pub type CFIndex = isize;
pub type Boolean = u8;
pub type CFTypeID = usize;

pub const kCFNumberSInt32Type: i32 = 3;
pub const kCFNumberSInt64Type: i32 = 4;
pub const kCFNumberFloat64Type: i32 = 6;

// CORE AUDIO

pub const kAudioUnitManufacturer_Apple: u32 = 1634758764;

#[repr(C)]
pub struct OpaqueAudioComponent([u8; 0]);
pub type CAudioComponent = *mut OpaqueAudioComponent;

#[repr(C)]
pub struct ComponentInstanceRecord([u8; 0]);
pub type CAudioComponentInstance = *mut ComponentInstanceRecord;
pub type CAudioUnit = CAudioComponentInstance;

pub type OSStatus = i32;

#[repr(C)]
#[derive(Debug)]
pub struct CAudioStreamBasicDescription {
    pub mSampleRate: f64,
    pub mFormatID: AudioFormatId,
    pub mFormatFlags: u32,
    pub mBytesPerPacket: u32,
    pub mFramesPerPacket: u32,
    pub mBytesPerFrame: u32,
    pub mChannelsPerFrame: u32,
    pub mBitsPerChannel: u32,
    pub mReserved: u32,
}

#[repr(C)]
pub struct AudioChannelLayout {
    pub mChannelLayoutTag: AudioLayoutChannelTag,
    pub mChannelBitmap: u32,
    pub mNumberChannelDescriptions: u32,
    pub mChannelDescriptions: [AudioChannelDescription; 2],
}

/*
let channel_layout = AudioChannelLayout {
    mChannelLayoutTag: AudioLayoutChannelTag::Stereo,
    mChannelBitmap: 0,
    mNumberChannelDescriptions: 2,
    mChannelDescriptions: [
        AudioChannelDescription {
            mChannelLabel: AudioChannelLabel::Left,
            mChannelFlags: 0,
            mCoordinates: [0f32; 3]
        },
        AudioChannelDescription {
            mChannelLabel: AudioChannelLabel::Right,
            mChannelFlags: 0,
            mCoordinates: [0f32; 3]
        },
    ]
};
let av_channel_layout: ObjcId = msg_send![class!(AVAudioChannelLayout), alloc];
let () = msg_send![av_channel_layout, initWithLayout: &channel_layout];
*/

#[repr(u32)]
pub enum AudioLayoutChannelTag {
    Stereo = (101 << 16) | 2,
}

#[repr(C)]
pub struct AudioChannelDescription {
    pub mChannelLabel: AudioChannelLabel,
    pub mChannelFlags: u32,
    pub mCoordinates: [f32; 3],
}

#[repr(u32)]
pub enum AudioChannelLabel {
    Left = 1,
    Right = 2,
}

#[derive(Debug)]
#[repr(u32)]
pub enum AudioFormatId {
    LinearPCM = 1819304813,
    AC3 = 1633889587,
    F60958AC3 = 1667326771,
    AppleIMA4 = 1768775988,
    MPEG4AAC = 1633772320,
    MPEG4CELP = 1667591280,
    MPEG4HVXC = 1752594531,
    MPEG4TwinVQ = 1953986161,
    MACE3 = 1296122675,
    MACE6 = 1296122678,
    ULaw = 1970037111,
    ALaw = 1634492791,
    QDesign = 1363430723,
    QDesign2 = 1363430706,
    QUALCOMM = 1365470320,
    MPEGLayer1 = 778924081,
    MPEGLayer2 = 778924082,
    MPEGLayer3 = 778924083,
    TimeCode = 1953066341,
    MIDIStream = 1835623529,
    ParameterValueStream = 1634760307,
    AppleLossless = 1634492771,
    MPEG4AAC_HE = 1633772392,
    MPEG4AAC_LD = 1633772396,
    MPEG4AAC_ELD = 1633772389,
    MPEG4AAC_ELD_SBR = 1633772390,
    MPEG4AAC_ELD_V2 = 1633772391,
    MPEG4AAC_HE_V2 = 1633772400,
    MPEG4AAC_Spatial = 1633772403,
    AMR = 1935764850,
    AMR_WB = 1935767394,
    Audible = 1096107074,
    iLBC = 1768710755,
    DVIIntelIMA = 1836253201,
    MicrosoftGSM = 1836253233,
    AES3 = 1634038579,
}
/*
struct F60958AC3Flags;
impl F60958AC3Flags {
    const IS_FLOAT: u32 = 1;
    const IS_BIG_ENDIAN: u32 = 2;
    const IS_SIGNED_INTEGER: u32 = 4;
    const IS_PACKED: u32 = 8;
    const IS_ALIGNED_HIGH: u32 = 16;
    const IS_NON_INTERLEAVED: u32 = 32;
    const IS_NON_MIXABLE: u32 = 64;
}
*/

#[repr(u32)]
pub enum LinearPcmFlags {
    IS_FLOAT = 1,
    IS_BIG_ENDIAN = 2,
    IS_SIGNED_INTEGER = 4,
    IS_PACKED = 8,
    IS_ALIGNED_HIGH = 16,
    IS_NON_INTERLEAVED = 32,
    IS_NON_MIXABLE = 64,
    FLAGS_SAMPLE_FRACTION_SHIFT = 7,
    FLAGS_SAMPLE_FRACTION_MASK = 8064,
}
/*
pub struct AppleLosslessFlags;
impl AppleLosslessFlags {
    const BIT_16_SOURCE_DATA: u32 = 1;
    const BIT_20_SOURCE_DATA: u32 = 2;
    const BIT_24_SOURCE_DATA: u32 = 3;
    const BIT_32_SOURCE_DATA: u32 = 4;
}
*/
#[repr(u32)]
pub enum Mpeg4ObjectId {
    AAC_Main = 1,
    AAC_LC = 2,
    AAC_SSR = 3,
    AAC_LTP = 4,
    AAC_SBR = 5,
    AAC_Scalable = 6,
    TwinVQ = 7,
    CELP = 8,
    HVXC = 9,
}
/*
pub struct AudioTimeStampFlags;
impl AudioTimeStampFlags {
    const SAMPLE_TIME_VALID: u32 = 1;
    const HOST_TIME_VALID: u32 = 2;
    const RATE_SCALAR_VALID: u32 = 4;
    const WORLD_CLOCK_TIME_VALID: u32 = 8;
    const SMPTE_TIME_VALID: u32 = 16;
}
*/
#[derive(Debug, PartialEq, Copy, Clone)]
#[repr(C)]
pub struct AudioComponentDescription {
    pub componentType: AudioUnitType,
    pub componentSubType: AudioUnitSubType,
    pub componentManufacturer: u32,
    pub componentFlags: u32,
    pub componentFlagsMask: u32,
}

impl AudioComponentDescription {
    pub fn new_apple(ty: AudioUnitType, sub: AudioUnitSubType) -> Self {
        Self {
            componentType: ty,
            componentSubType: sub,
            componentManufacturer: kAudioUnitManufacturer_Apple,
            componentFlags: 0,
            componentFlagsMask: 0,
        }
    }
    pub fn new_all_manufacturers(ty: AudioUnitType, sub: AudioUnitSubType) -> Self {
        Self {
            componentType: ty,
            componentSubType: sub,
            componentManufacturer: 0,
            componentFlags: 0,
            componentFlagsMask: 0,
        }
    }
}

#[derive(Debug, Default)]
#[repr(C)]
pub struct SMPTETime {
    pub mSubframes: i16,
    pub mSubframeDivisor: i16,
    pub mCounter: u32,
    pub mType: u32,
    pub mFlags: u32,
    pub mHours: i16,
    pub mMinutes: i16,
    pub mSeconds: i16,
    pub mFrames: i16,
}

#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct _AudioBuffer {
    pub mNumberChannels: u32,
    pub mDataByteSize: u32,
    pub mData: *mut ::std::os::raw::c_void,
}

pub const MAX_AUDIO_BUFFERS: usize = 8;
#[repr(C)]
#[derive(Debug)]
pub struct AudioBufferList {
    pub mNumberBuffers: u32,
    pub mBuffers: [_AudioBuffer; MAX_AUDIO_BUFFERS],
}

#[derive(Debug)]
#[repr(C)]
pub struct AudioTimeStamp {
    pub mSampleTime: f64,
    pub mHostTime: u64,
    pub mRateScalar: f64,
    pub mWordClockTime: u64,
    pub mSMPTETime: SMPTETime,
    pub mFlags: u32,
    pub mReserved: u32,
}

#[derive(Debug, PartialEq, Copy, Clone)]
#[repr(u32)]
pub enum AudioUnitType {
    Undefined = 0,

    IO = 1635086197,
    MusicDevice = 1635085685,
    MusicEffect = 1635085670,
    FormatConverter = 1635083875,
    Effect = 1635083896,
    Mixer = 1635085688,
    Panner = 1635086446,
    Generator = 1635084142,
    OfflineEffect = 1635086188,
}

#[derive(Debug, PartialEq, Copy, Clone)]
#[repr(u32)]
pub enum AudioUnitSubType {
    Undefined = 0,

    PeakLimiter = 1819112562,
    DynamicsProcessor = 1684237680,
    LowPassFilter = 1819304307,
    HighPassFilter = 1752195443,
    BandPassFilter = 1651532147,
    HighShelfFilter = 1752393830,
    LowShelfFilter = 1819502694,
    ParametricEQ = 1886217585,
    Distortion = 1684632436,
    Delay = 1684368505,
    SampleDelay = 1935961209,
    GraphicEQ = 1735550321,
    MultiBandCompressor = 1835232624,
    MatrixReverb = 1836213622,
    Pitch = 1953329268,
    AUFilter = 1718185076,
    NetSend = 1853058660,
    RogerBeep = 1919903602,
    NBandEQ = 1851942257,

    //pub enum FormatConverterType
    AUConverter = 1668247158,
    NewTimePitch = 1853191280,
    //TimePitch = 1953329268,
    DeferredRenderer = 1684366962,
    Splitter = 1936747636,
    Merger = 1835364967,
    Varispeed = 1986097769,
    AUiPodTimeOther = 1768977519,

    //pub enum MixerType
    MultiChannelMixer = 1835232632,
    StereoMixer = 1936554098,
    Mixer3D = 862219640,
    MatrixMixer = 1836608888,

    //pub enum GeneratorType {
    ScheduledSoundPlayer = 1936945260,
    AudioFilePlayer = 1634103404,

    //pub enum MusicDeviceType {
    DLSSynth = 1684828960,
    Sampler = 1935764848,

    //pub enum IOType {
    GenericOutput = 1734700658,
    HalOutput = 1634230636,
    DefaultOutput = 1684366880,
    SystemOutput = 1937339168,
    VoiceProcessingIO = 1987078511,
    RemoteIO = 1919512419,
}

pub const kAudioComponentInstantiation_LoadInProcess: u32 = 2;
pub const kAudioComponentInstantiation_LoadOutOfProcess: u32 = 1;

pub type ItemCount = u64;
pub type MIDIObjectRef = u32;
pub type MIDIClientRef = MIDIObjectRef;
pub type MIDIPortRef = MIDIObjectRef;
pub type MIDIEndpointRef = MIDIObjectRef;
pub type MIDIProtocolID = i32;
pub type MIDITimeStamp = u64;
pub const kMIDIProtocol_1_0: i32 = 1;
pub const kMIDIProtocol_2_0: i32 = 2;

#[repr(C)]
#[derive(Debug, Default, Copy, Clone)]
pub struct MIDINotification {
    pub messageID: i32,
    pub messageSize: u32,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct MIDIEventList {
    pub protocol: MIDIProtocolID,
    pub numPackets: u32,
    pub packet: [MIDIEventPacket; 1usize],
}

#[repr(C, packed(4))]
#[derive(Copy, Clone)]
pub struct MIDIEventPacket {
    pub timeStamp: MIDITimeStamp,
    pub wordCount: u32,
    pub words: [u32; 64usize],
}

#[repr(u32)]
pub enum AudioObjectPropertySelector {
    Devices = four_char_as_u32("dev#"),
    DeviceNameCFString = four_char_as_u32("lnam"),
    StreamConfiguration = four_char_as_u32("slay"),
    DefaultInputDevice = four_char_as_u32("dIn "),
    DefaultOutputDevice = four_char_as_u32("dOut"),
    DeviceIsAlive = four_char_as_u32("livn"),
    NominalSampleRate = four_char_as_u32("nsrt"),
}

#[repr(u32)]
pub enum AudioObjectPropertyScope {
    Global = four_char_as_u32("glob"),
    Output = four_char_as_u32("outp"),
    Input = four_char_as_u32("inpt"),
}
#[repr(usize)]
pub enum AVAudioSessionCategoryOption {
    AllowBluetooth = 0x4,
    DefaultToSpeaker = 0x8,
    AllowBluetoothA2DP = 0x20,
    AllowAirPlay = 0x40,
    MixWithOthers = 0x1,
}

#[repr(u32)]
pub enum AudioObjectPropertyElement {
    Master = 0,
}

#[repr(C)]
pub struct AudioObjectPropertyAddress {
    pub mSelector: AudioObjectPropertySelector,
    pub mScope: AudioObjectPropertyScope,
    pub mElement: AudioObjectPropertyElement,
}

pub const kAudioObjectSystemObject: AudioDeviceID = 1;
pub type AudioObjectID = u32;
pub type AudioDeviceID = u32;

#[link(name = "CoreMIDI", kind = "framework")]
extern "C" {
    pub static kMIDIPropertyManufacturer: CFStringRef;
    pub static kMIDIPropertyDisplayName: CFStringRef;
    pub static kMIDIPropertyUniqueID: CFStringRef;

    pub fn MIDIGetNumberOfSources() -> ItemCount;
    pub fn MIDIGetSource(sourceIndex0: ItemCount) -> MIDIEndpointRef;

    pub fn MIDIGetNumberOfDestinations() -> ItemCount;
    pub fn MIDIGetDestination(sourceIndex0: ItemCount) -> MIDIEndpointRef;

    pub fn MIDISendEventList(
        port: MIDIPortRef,
        dest: MIDIEndpointRef,
        evtlist: *const MIDIEventList,
    ) -> OSStatus;

    pub fn MIDIClientCreateWithBlock(
        name: CFStringRef,
        outClient: *mut MIDIClientRef,
        notifyBlock: ObjcId,
    ) -> OSStatus;

    pub fn MIDIInputPortCreateWithProtocol(
        client: MIDIClientRef,
        portName: CFStringRef,
        protocol: MIDIProtocolID,
        outPort: *mut MIDIPortRef,
        receiveBlock: ObjcId,
    ) -> OSStatus;

    pub fn MIDIOutputPortCreate(
        client: MIDIClientRef,
        portName: CFStringRef,
        outPort: *mut MIDIPortRef,
    ) -> OSStatus;

    pub fn MIDIObjectGetStringProperty(
        obj: MIDIObjectRef,
        propertyID: CFStringRef,
        str_: *mut CFStringRef,
    ) -> OSStatus;

    pub fn MIDIObjectGetIntegerProperty(
        obj: MIDIObjectRef,
        propertyID: CFStringRef,
        outValue: *mut i32,
    ) -> OSStatus;

    pub fn MIDIPortConnectSource(
        port: MIDIPortRef,
        source: MIDIEndpointRef,
        connRefCon: *mut ::std::os::raw::c_void,
    ) -> OSStatus;

    pub fn MIDIPortDisconnectSource(port: MIDIPortRef, source: MIDIEndpointRef) -> OSStatus;

}

pub type AudioObjectPropertyListenerProc = Option<
    unsafe extern "system" fn(
        inObjectID: AudioObjectID,
        inNumberAddresses: u32,
        inAddresses: *const AudioObjectPropertyAddress,
        inClientData: *mut (),
    ) -> OSStatus,
>;

// AVAudioSessionPortOverride values
pub const AVAudioSessionPortOverrideNone: u64 = 0;
pub const AVAudioSessionPortOverrideSpeaker: u64 = 1936747378; // 'spkr'

#[link(name = "CoreAudio", kind = "framework")]
extern "C" {
    pub static AVAudioSessionCategoryPlayAndRecord: ObjcId;
    pub static AVAudioSessionCategoryPlayback: ObjcId;

    pub fn AudioObjectGetPropertyDataSize(
        inObjectId: AudioObjectID,
        inAddress: *const AudioObjectPropertyAddress,
        inQualifierDataSize: u32,
        inQualifierData: *const (),
        outDataSize: *mut u32,
    ) -> OSStatus;

    pub fn AudioObjectGetPropertyData(
        inObjectId: AudioObjectID,
        inAddress: *const AudioObjectPropertyAddress,
        inQualifierDataSize: u32,
        inQualifierData: *const (),
        ioDataSize: *mut u32,
        outData: *mut (),
    ) -> OSStatus;

    pub fn AudioObjectAddPropertyListener(
        inObjectId: AudioObjectID,
        inAddress: *const AudioObjectPropertyAddress,
        inListener: AudioObjectPropertyListenerProc,
        inClientData: *mut (),
    ) -> OSStatus;

}

/// Loads ScreenCaptureKit, for its first use: an app that links it can't start before macOS 12.3. Null if it isn't there.
#[cfg(target_os = "macos")]
pub fn load_screen_capture_kit() -> *mut c_void {
    // SAFETY: a constant path, and loading it only registers its classes.
    unsafe { dlopen(c"/System/Library/Frameworks/ScreenCaptureKit.framework/ScreenCaptureKit".as_ptr(), RTLD_LAZY) }
}

/// ScreenCaptureKit's key for a frame's status, or nil if it isn't there.
#[cfg(target_os = "macos")]
pub fn sc_stream_frame_info_status() -> ObjcId {
    static KEY: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    // SAFETY: null, or the address of a constant in a framework that stays loaded.
    *KEY.get_or_init(|| unsafe {
        let key = dlsym(load_screen_capture_kit(), c"SCStreamFrameInfoStatus".as_ptr()) as *const usize;
        key.as_ref().copied().unwrap_or(0)
    }) as ObjcId
}

#[link(name = "GameController", kind = "framework")]
extern "C" {
    pub static GCController: ObjcId;
    pub static GCExtendedGamepad: ObjcId;
}

#[cfg(target_os = "macos")]
pub type IOOptionBits = u32;
#[cfg(target_os = "macos")]
pub type IOReturn = i32;
#[cfg(target_os = "macos")]
pub type IOHIDManagerRef = *mut c_void;
#[cfg(target_os = "macos")]
pub type IOHIDDeviceRef = *mut c_void;
#[cfg(target_os = "macos")]
pub type IOHIDValueRef = *mut c_void;
#[cfg(target_os = "macos")]
pub type IOHIDElementRef = *mut c_void;
#[cfg(target_os = "macos")]
pub type IOHIDReportType = u32;
#[cfg(target_os = "macos")]
pub const kIOHIDReportTypeInput: IOHIDReportType = 0;
#[cfg(target_os = "macos")]
pub const kIOHIDReportTypeOutput: IOHIDReportType = 1;
#[cfg(target_os = "macos")]
pub const kIOHIDReportTypeFeature: IOHIDReportType = 2;
#[cfg(target_os = "macos")]
pub type IOHIDValueCallback = Option<
    unsafe extern "C" fn(
        context: *mut c_void,
        result: IOReturn,
        sender: *mut c_void,
        value: IOHIDValueRef,
    ),
>;
#[cfg(target_os = "macos")]
#[link(name = "IOKit", kind = "framework")]
extern "C" {
    pub fn IOHIDDeviceSetReport(
        device: IOHIDDeviceRef,
        report_type: IOHIDReportType,
        report_id: CFIndex,
        report: *const u8,
        report_length: CFIndex,
    ) -> IOReturn;
    pub fn IOHIDDeviceRegisterInputValueCallback(
        device: IOHIDDeviceRef,
        callback: IOHIDValueCallback,
        context: *mut c_void,
    );
    pub fn IOHIDValueGetElement(value: IOHIDValueRef) -> IOHIDElementRef;
    pub fn IOHIDValueGetIntegerValue(value: IOHIDValueRef) -> CFIndex;
    pub fn IOHIDElementGetUsagePage(element: IOHIDElementRef) -> u32;
    pub fn IOHIDElementGetUsage(element: IOHIDElementRef) -> u32;
    pub fn IOHIDElementGetLogicalMin(element: IOHIDElementRef) -> CFIndex;
    pub fn IOHIDElementGetLogicalMax(element: IOHIDElementRef) -> CFIndex;
}

#[cfg(target_os = "macos")]
pub type IOHIDCallback =
    Option<unsafe extern "C" fn(context: *mut c_void, result: IOReturn, sender: *mut c_void)>;
#[cfg(target_os = "macos")]
pub type IOHIDDeviceCallback = Option<
    unsafe extern "C" fn(
        context: *mut c_void,
        result: IOReturn,
        sender: *mut c_void,
        device: IOHIDDeviceRef,
    ),
>;
#[cfg(target_os = "macos")]
pub type IOHIDReportCallback = Option<
    unsafe extern "C" fn(
        context: *mut c_void,
        result: IOReturn,
        sender: *mut c_void,
        report_type: IOHIDReportType,
        report_id: u32,
        report: *mut u8,
        report_length: CFIndex,
    ),
>;

// Game Controller Framework (GCController)

#[link(name = "GameController", kind = "framework")]
extern "C" {
    /// Notification name for when a controller connects
    pub static GCControllerDidConnectNotification: ObjcId;
    /// Notification name for when a controller disconnects  
    pub static GCControllerDidDisconnectNotification: ObjcId;
    /// Notification name for when a controller becomes the current controller
    pub static GCControllerDidBecomeCurrentNotification: ObjcId;
    /// Notification name for when a controller stops being the current controller
    pub static GCControllerDidStopBeingCurrentNotification: ObjcId;
}

// IOSurface framework for cross-process texture sharing
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "tvos"))]
pub type IOSurfaceRef = *mut c_void;
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "tvos"))]
pub type IOSurfaceID = u32;
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "tvos"))]
pub type mach_port_t = u32;

#[cfg(any(target_os = "macos", target_os = "ios", target_os = "tvos"))]
pub const MACH_PORT_NULL: mach_port_t = 0;

#[cfg(any(target_os = "macos", target_os = "ios", target_os = "tvos"))]
#[link(name = "IOSurface", kind = "framework")]
extern "C" {
    pub fn IOSurfaceCreate(properties: ObjcId) -> IOSurfaceRef;
    pub fn IOSurfaceGetID(surface: IOSurfaceRef) -> IOSurfaceID;
    pub fn IOSurfaceLookup(surface_id: IOSurfaceID) -> IOSurfaceRef;
    pub fn IOSurfaceCreateMachPort(surface: IOSurfaceRef) -> mach_port_t;
    pub fn IOSurfaceLookupFromMachPort(port: mach_port_t) -> IOSurfaceRef;
    pub fn IOSurfaceGetWidth(surface: IOSurfaceRef) -> usize;
    pub fn IOSurfaceGetHeight(surface: IOSurfaceRef) -> usize;
    pub fn IOSurfaceGetPlaneCount(surface: IOSurfaceRef) -> usize;
    pub fn IOSurfaceGetWidthOfPlane(surface: IOSurfaceRef, plane: usize) -> usize;
    pub fn IOSurfaceGetHeightOfPlane(surface: IOSurfaceRef, plane: usize) -> usize;
    pub fn IOSurfaceIncrementUseCount(surface: IOSurfaceRef);
    pub fn IOSurfaceDecrementUseCount(surface: IOSurfaceRef);
}

#[cfg(any(target_os = "macos", target_os = "ios", target_os = "tvos"))]
#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    pub static kCFBooleanTrue: CFBooleanRef;
    pub static kCFBooleanFalse: CFBooleanRef;
    #[cfg(target_os = "macos")]
    pub static kCFRunLoopDefaultMode: CFStringRef;

    pub fn CFRelease(cf: *const c_void);
    pub fn CFRetain(cf: *const c_void) -> *const c_void;
    /// The `CFArrayCallBacks` that retain and release CF values (an opaque struct here).
    pub static kCFTypeArrayCallBacks: u8;
    pub fn CFArrayCreate(
        allocator: CFAllocatorRef,
        values: *const *const c_void,
        numValues: CFIndex,
        callBacks: *const c_void,
    ) -> CFArrayRef;
    pub fn CFArrayGetCount(theArray: CFArrayRef) -> isize;
    pub fn CFArrayGetValueAtIndex(theArray: CFArrayRef, idx: isize) -> *const c_void;
    pub fn CFSetGetCount(theSet: CFSetRef) -> isize;
    pub fn CFSetGetValues(theSet: CFSetRef, values: *mut *const c_void);
    pub fn CFDictionaryContainsKey(theDict: CFDictionaryRef, key: *const c_void) -> u8;
    pub fn CFDictionaryGetValue(theDict: CFDictionaryRef, key: *const c_void) -> *const c_void;
    pub fn CFDictionaryCreate(
        allocator: CFAllocatorRef,
        keys: *const *const c_void,
        values: *const *const c_void,
        numValues: isize,
        keyCallBacks: *const c_void,
        valueCallBacks: *const c_void,
    ) -> CFDictionaryRef;
    pub fn CFDataCreate(allocator: CFAllocatorRef, bytes: *const u8, length: CFIndex) -> CFDataRef;
    pub fn CFDataGetLength(theData: CFDataRef) -> CFIndex;
    pub fn CFDataGetBytePtr(theData: CFDataRef) -> *const u8;
    pub fn CFNumberCreate(
        allocator: CFAllocatorRef,
        theType: i32,
        valuePtr: *const c_void,
    ) -> CFNumberRef;
    pub fn CFNumberGetValue(number: CFNumberRef, theType: i32, valuePtr: *mut c_void) -> Boolean;
    pub fn CFStringCreateWithBytes(
        alloc: CFAllocatorRef,
        bytes: *const u8,
        numBytes: CFIndex,
        encoding: u32,
        isExternalRepresentation: Boolean,
    ) -> CFStringRef;
    #[cfg(target_os = "macos")]
    pub fn CFRunLoopGetCurrent() -> CFRunLoopRef;
    #[cfg(target_os = "macos")]
    pub fn CFRunLoopRun();
    #[cfg(target_os = "macos")]
    pub fn CFRunLoopStop(rl: CFRunLoopRef);
    #[cfg(target_os = "macos")]
    pub fn CFRunLoopGetMain() -> CFRunLoopRef;
    #[cfg(target_os = "macos")]
    pub fn CFRunLoopWakeUp(rl: CFRunLoopRef);
    /// Returns why it returned (`kCFRunLoopRun*`: 1 finished, 2 stopped, 3 timed out, 4 handled a source).
    #[cfg(target_os = "macos")]
    pub fn CFRunLoopRunInMode(mode: CFStringRef, seconds: f64, return_after_source_handled: Boolean) -> i32;
    #[cfg(target_os = "macos")]
    pub fn CFRunLoopSourceCreate(allocator: CFAllocatorRef, order: CFIndex, context: *mut CFRunLoopSourceContext) -> CFRunLoopSourceRef;
    #[cfg(target_os = "macos")]
    pub fn CFRunLoopAddSource(rl: CFRunLoopRef, source: CFRunLoopSourceRef, mode: CFStringRef);
    #[cfg(target_os = "macos")]
    pub fn CFRunLoopSourceSignal(source: CFRunLoopSourceRef);
}

pub type CFRunLoopSourceRef = *mut c_void;

/// A version 0 run loop source's callbacks (`CFRunLoopSourceContext`); unused ones are `None`.
#[repr(C)]
pub struct CFRunLoopSourceContext {
    pub version: CFIndex,
    pub info: *mut c_void,
    pub retain: Option<extern "C" fn(*const c_void) -> *const c_void>,
    pub release: Option<extern "C" fn(*const c_void)>,
    pub copy_description: Option<extern "C" fn(*const c_void) -> CFStringRef>,
    pub equal: Option<extern "C" fn(*const c_void, *const c_void) -> Boolean>,
    pub hash: Option<extern "C" fn(*const c_void) -> usize>,
    pub schedule: Option<extern "C" fn(*mut c_void, CFRunLoopRef, CFStringRef)>,
    pub cancel: Option<extern "C" fn(*mut c_void, CFRunLoopRef, CFStringRef)>,
    pub perform: Option<extern "C" fn(*mut c_void)>,
}

#[cfg(target_os = "macos")]
#[link(name = "IOKit", kind = "framework")]
extern "C" {
    pub fn IOHIDManagerCreate(allocator: CFAllocatorRef, options: IOOptionBits) -> IOHIDManagerRef;
    pub fn IOHIDManagerOpen(manager: IOHIDManagerRef, options: IOOptionBits) -> IOReturn;
    pub fn IOHIDManagerClose(manager: IOHIDManagerRef, options: IOOptionBits) -> IOReturn;
    pub fn IOHIDManagerScheduleWithRunLoop(
        manager: IOHIDManagerRef,
        run_loop: CFRunLoopRef,
        run_loop_mode: CFStringRef,
    );
    pub fn IOHIDManagerUnscheduleFromRunLoop(
        manager: IOHIDManagerRef,
        run_loop: CFRunLoopRef,
        run_loop_mode: CFStringRef,
    );
    pub fn IOHIDManagerSetDeviceMatchingMultiple(manager: IOHIDManagerRef, multiple: CFArrayRef);
    pub fn IOHIDManagerCopyDevices(manager: IOHIDManagerRef) -> CFSetRef;
    pub fn IOHIDManagerRegisterDeviceMatchingCallback(
        manager: IOHIDManagerRef,
        callback: IOHIDDeviceCallback,
        context: *mut c_void,
    );
    pub fn IOHIDManagerRegisterDeviceRemovalCallback(
        manager: IOHIDManagerRef,
        callback: IOHIDDeviceCallback,
        context: *mut c_void,
    );

    pub fn IOHIDDeviceOpen(device: IOHIDDeviceRef, options: IOOptionBits) -> IOReturn;
    pub fn IOHIDDeviceClose(device: IOHIDDeviceRef, options: IOOptionBits) -> IOReturn;
    pub fn IOHIDDeviceGetProperty(device: IOHIDDeviceRef, key: CFStringRef) -> CFTypeRef;
    pub fn IOHIDDeviceRegisterInputReportCallback(
        device: IOHIDDeviceRef,
        report: *mut u8,
        report_length: CFIndex,
        callback: IOHIDReportCallback,
        context: *mut c_void,
    );
}

#[cfg(any(target_os = "macos", target_os = "ios", target_os = "tvos"))]
pub type SSLContextRef = *mut c_void;
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "tvos"))]
pub type SSLConnectionRef = *mut c_void;
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "tvos"))]
pub type SSLProtocol = u32;
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "tvos"))]
pub type SSLProtocolSide = u32;
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "tvos"))]
pub type SSLConnectionType = u32;

#[cfg(any(target_os = "macos", target_os = "ios", target_os = "tvos"))]
pub const kSSLClientSide: SSLProtocolSide = 1;
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "tvos"))]
pub const kSSLServerSide: SSLProtocolSide = 0;
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "tvos"))]
pub const kSSLStreamType: SSLConnectionType = 0;
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "tvos"))]
pub const kSSLDatagramType: SSLConnectionType = 1;
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "tvos"))]
pub const kDTLSProtocol1: SSLProtocol = 9;
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "tvos"))]
pub const kDTLSProtocol12: SSLProtocol = 11;

#[cfg(any(target_os = "macos", target_os = "ios", target_os = "tvos"))]
pub const errSSLWouldBlock: OSStatus = -9803;
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "tvos"))]
pub const errSSLClosedGraceful: OSStatus = -9805;
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "tvos"))]
pub const errSSLClosedAbort: OSStatus = -9806;
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "tvos"))]
pub const errSSLServerAuthCompleted: OSStatus = -9841;
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "tvos"))]
pub const errSSLPeerAuthCompleted: OSStatus = -9841;
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "tvos"))]
pub const errSSLClientAuthCompleted: OSStatus = -9841;
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "tvos"))]
pub const kSSLSessionOptionBreakOnServerAuth: i32 = 0;
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "tvos"))]
pub const kSSLSessionOptionBreakOnClientAuth: i32 = 2;

#[cfg(any(target_os = "macos", target_os = "ios", target_os = "tvos"))]
pub type SecIdentityRef = *const c_void;
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "tvos"))]
pub type SecCertificateRef = *const c_void;
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "tvos"))]
pub type SecKeyRef = *const c_void;
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "tvos"))]
pub type SecTrustRef = *const c_void;

#[cfg(any(target_os = "macos", target_os = "ios", target_os = "tvos"))]
pub type SSLReadFunc = Option<
    unsafe extern "C" fn(
        connection: SSLConnectionRef,
        data: *mut c_void,
        data_len: *mut usize,
    ) -> OSStatus,
>;
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "tvos"))]
pub type SSLWriteFunc = Option<
    unsafe extern "C" fn(
        connection: SSLConnectionRef,
        data: *const c_void,
        data_len: *mut usize,
    ) -> OSStatus,
>;

#[cfg(any(target_os = "macos", target_os = "ios", target_os = "tvos"))]
#[link(name = "Security", kind = "framework")]
extern "C" {
    pub fn SSLCreateContext(
        alloc: *const c_void,
        protocol_side: SSLProtocolSide,
        connection_type: SSLConnectionType,
    ) -> SSLContextRef;
    pub fn SSLSetIOFuncs(
        context: SSLContextRef,
        read_func: SSLReadFunc,
        write_func: SSLWriteFunc,
    ) -> OSStatus;
    pub fn SSLSetConnection(context: SSLContextRef, connection: SSLConnectionRef) -> OSStatus;
    pub fn SSLSetCertificate(context: SSLContextRef, cert_refs: CFArrayRef) -> OSStatus;
    pub fn SSLSetPeerDomainName(
        context: SSLContextRef,
        peer_name: *const c_void,
        peer_name_len: usize,
    ) -> OSStatus;
    pub fn SSLSetPeerID(
        context: SSLContextRef,
        peer_id: *const c_void,
        peer_id_len: usize,
    ) -> OSStatus;
    pub fn SSLSetSessionOption(context: SSLContextRef, option: i32, value: bool) -> OSStatus;
    pub fn SSLSetProtocolVersionMin(context: SSLContextRef, min_version: SSLProtocol) -> OSStatus;
    pub fn SSLSetProtocolVersionMax(context: SSLContextRef, max_version: SSLProtocol) -> OSStatus;
    pub fn SSLHandshake(context: SSLContextRef) -> OSStatus;
    pub fn SSLSetDatagramHelloCookie(
        context: SSLContextRef,
        cookie: *const c_void,
        cookie_len: usize,
    ) -> OSStatus;
    pub fn SSLSetMaxDatagramRecordSize(context: SSLContextRef, max_size: usize) -> OSStatus;
    pub fn SSLGetDatagramWriteSize(context: SSLContextRef, buf_size: *mut usize) -> OSStatus;
    pub fn SSLRead(
        context: SSLContextRef,
        data: *mut c_void,
        data_len: usize,
        processed: *mut usize,
    ) -> OSStatus;
    pub fn SSLWrite(
        context: SSLContextRef,
        data: *const c_void,
        data_len: usize,
        processed: *mut usize,
    ) -> OSStatus;
    pub fn SSLCopyPeerTrust(context: SSLContextRef, trust: *mut SecTrustRef) -> OSStatus;
    pub fn SSLClose(context: SSLContextRef) -> OSStatus;
    pub static kSecAttrKeyType: CFStringRef;
    pub static kSecAttrKeyClass: CFStringRef;
    pub static kSecAttrKeySizeInBits: CFStringRef;
    pub static kSecAttrKeyTypeRSA: CFStringRef;
    pub static kSecAttrKeyClassPrivate: CFStringRef;
    pub fn SecCertificateCreateWithData(
        allocator: CFAllocatorRef,
        data: CFDataRef,
    ) -> SecCertificateRef;
    pub fn SecCertificateCopyData(certificate: SecCertificateRef) -> CFDataRef;
    pub fn SecIdentityCreate(
        allocator: CFAllocatorRef,
        certificate: SecCertificateRef,
        private_key: SecKeyRef,
    ) -> SecIdentityRef;
    pub fn SecIdentityCopyCertificate(
        identity: SecIdentityRef,
        certificate: *mut SecCertificateRef,
    ) -> OSStatus;
    pub fn SecKeyCreateWithData(
        key_data: CFDataRef,
        attributes: CFDictionaryRef,
        error: *mut CFErrorRef,
    ) -> SecKeyRef;
    pub fn SecTrustCopyCertificateChain(trust: SecTrustRef) -> CFArrayRef;
}

#[cfg(target_os = "macos")]
#[link(name = "System")]
extern "C" {
    pub fn mach_port_deallocate(task: mach_port_t, name: mach_port_t) -> i32;
    pub fn mach_task_self() -> mach_port_t;
}
