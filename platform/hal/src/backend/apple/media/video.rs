//! Video and audio-file playback with AVFoundation: an `AVPlayer` with a video output whose
//! frames land in HAL textures named by the app's ids (BGRA through a `CVMetalTextureCache`, or
//! NV12 Y / UV planes, both zero-copy; a CPU BGRA upload when the cache fails).
//!
//! Moved from os/apple/{apple_video_playback, apple_video_player, apple_yuv_metal}.rs and the
//! Metal calls of platform/src/gpu_texture.rs (`adopt_metal_nv12_biplanar`, `MetalNv12Frame`,
//! `MetalNv12PresentCache`). The textures are not Cx pool entries any more: the player gives
//! each frame's Metal textures to the [`Sink`], which installs them in the HAL tables under the
//! ids `VideoPrepare` named.

use super::Sink;
use crate::media::bgra_layout::BgraLayout;
use crate::media::{loop_position, loop_reps, loop_seek_target, LoopSeam, ITEM_SEEK_TIMESCALE};
use crate::session::Session;
use crate::types::{format, Id};
use makepad_apple_sys::*;
use makepad_objc_sys::rc::autoreleasepool;
use std::any::Any;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

relax_api::option_layouts! {
    (u64, f64),
}

/// After a playing seek, AVPlayer surfaces a sync frame before decode can
/// sustain motion. Presenting that lone keyframe before the pipeline can
/// sustain playback is the freeze the user sees.
///
/// Hold the previous texture until either:
/// - two distinct display PTS samples arrive, or
/// - >=1 sample and AVPlayer reports it can keep up / is already playing.
///
/// Same policy for local files and network streams. Hard timeout clears the
/// gate without presenting.
struct PostSeekGate {
    /// Distinct post-seek display PTS samples consumed while holding.
    new_samples: u32,
    last_display_secs: Option<f64>,
    started: Instant,
    /// Where the seek was going, in item time.
    target_secs: f64,
    /// Where the player stood when the seek was made.
    from_secs: f64,
}

/// Escape hatch: drop the gate (keep previous texture) so playback can proceed. Must be
/// reachable even when `hasNew` stays false.
const POST_SEEK_HARD_TIMEOUT: Duration = Duration::from_millis(3000);
/// Distinct display PTS samples that always count as warm.
const POST_SEEK_MIN_SAMPLES: u32 = 2;
const POST_SEEK_PTS_EPS: f64 = 1.0 / 240.0;
/// Preferred forward buffer so keep-up becomes true before we present.
const PREFERRED_FORWARD_BUFFER_SECS: f64 = 2.0;
const PAUSE_AT_ITEM_END: isize = 1;
const ADVANCE_AT_ITEM_END: isize = 0;

/// A picture from before the seek target's own picture. The target's picture starts
/// within one frame before the target; without a frame duration only a picture at or
/// after the target is accepted.
fn before_seek_target(display_secs: f64, target_secs: f64, frame_secs: Option<f64>) -> bool {
    display_secs < target_secs - frame_secs.unwrap_or(0.0) - POST_SEEK_PTS_EPS
}

/// A picture that is not the seek's: from before the target's own picture, or, after a
/// seek backward, from where the seek left.
fn not_the_seeks_picture(display_secs: f64, target_secs: f64, from_secs: f64, frame_secs: Option<f64>) -> bool {
    // Without a frame duration the margin is zero, so the old picture can pass if its PTS
    // precedes the old position by more than the timestamp epsilon.
    let frame = frame_secs.unwrap_or(0.0);
    before_seek_target(display_secs, target_secs, frame_secs)
        || (from_secs - target_secs > 2.0 * frame + POST_SEEK_PTS_EPS && display_secs >= from_secs - frame - POST_SEEK_PTS_EPS)
}

fn cmtime_secs(time: CMTime) -> Option<f64> {
    if (time.flags & kCMTimeFlags_Valid) == 0 {
        return None;
    }
    let secs = unsafe { CMTimeGetSeconds(time) };
    if secs.is_finite() && secs >= 0.0 {
        Some(secs)
    } else {
        None
    }
}

unsafe fn loop_track_range(video: ObjcId, audio: ObjcId) -> CMTimeRange {
    let video_range: CMTimeRange = msg_send![video, timeRange];
    if audio == nil {
        video_range
    } else {
        let audio_range: CMTimeRange = msg_send![audio, timeRange];
        CMTimeRangeGetIntersection(video_range, audio_range)
    }
}

#[repr(C)]
struct CGAffineTransform {
    a: f64,
    b: f64,
    c: f64,
    d: f64,
    tx: f64,
    ty: f64,
}

struct LoopComposition {
    item: RcObjcId,
    output: RcObjcId,
    reps: u64,
    clip_secs: f64,
}

type LoopBuildResult = Result<(LoopComposition, Option<RcObjcId>, Duration), String>;

struct LoopBuild {
    // A file URL for the first build, or the immutable asset with its known timing.
    source: RcObjcId,
    composition_timing: Option<(u64, f64)>,
    sender: mpsc::Sender<LoopBuildResult>,
}

impl LoopBuild {
    fn start(source: RcObjcId, composition_timing: Option<(u64, f64)>) -> mpsc::Receiver<LoopBuildResult> {
        let (sender, receiver) = mpsc::channel();
        let job = Box::new(Self { source, composition_timing, sender });
        unsafe {
            dispatch_async_f(dispatch_get_global_queue(0, 0), Box::into_raw(job).cast(), Self::run);
        }
        receiver
    }

    unsafe extern "C" fn run(context: *mut c_void) {
        // GCD invokes this function once and owns the retained source until the job is done.
        let job = Box::from_raw(context.cast::<Self>());
        let started = Instant::now();
        let result = autoreleasepool(|| match job.composition_timing {
            Some((reps, clip_secs)) => Self::make_item(job.source.as_id(), reps, clip_secs).map(|built| (built, None)),
            None => Self::build(job.source.as_id()),
        });
        let _ = job.sender.send(result.map(|(built, asset)| (built, asset, started.elapsed())));
    }

    unsafe fn build(url: ObjcId) -> Result<(LoopComposition, Option<RcObjcId>), String> {
        let asset: ObjcId = msg_send![class!(AVURLAsset), URLAssetWithURL: url options: nil];
        let videos: ObjcId = msg_send![asset, tracksWithMediaType: AVMediaTypeVideo];
        let video: ObjcId = msg_send![videos, firstObject];
        if video == nil {
            return Err("local asset has no video track".into());
        }
        let audios: ObjcId = msg_send![asset, tracksWithMediaType: AVMediaTypeAudio];
        let audio: ObjcId = msg_send![audios, firstObject];
        let range = loop_track_range(video, audio);
        let clip_secs = cmtime_secs(range.duration).filter(|&s| s > 0.0).ok_or("empty or invalid loop range")?;
        let reps = loop_reps(clip_secs);
        if reps == 0 {
            return Err("loop repetition count is unrepresentable".into());
        }

        let composition: ObjcId = msg_send![class!(AVMutableComposition), composition];
        let video_track = Self::add_track(composition, video, AVMediaTypeVideo, range)?;
        let transform: CGAffineTransform = msg_send![video, preferredTransform];
        let _: () = msg_send![video_track, setPreferredTransform: transform];
        let audio_track = if audio != nil { Self::add_track(composition, audio, AVMediaTypeAudio, range)? } else { nil };
        let tracks = [video_track, audio_track];
        let tracks = if audio == nil { &tracks[..1] } else { &tracks[..] };

        let mut count = 1;
        while count < reps {
            // Release the immutable snapshot and its temporary objects after each doubling.
            autoreleasepool(|| Self::double_tracks(composition, tracks))
                .map_err(|err| format!("doubling {count} repetitions: {err}"))?;
            count *= 2;
        }
        let mut video_end = None;
        for &track in tracks {
            let segments: ObjcId = msg_send![track, segments];
            let segment_count: usize = msg_send![segments, count];
            if segment_count as u64 != reps {
                return Err(format!("expected {reps} track segments, got {segment_count}"));
            }
            let range: CMTimeRange = msg_send![track, timeRange];
            let end = CMTimeAdd(range.start, range.duration);
            if video_end.is_some_and(|video_end| CMTimeCompare(end, video_end) != 0) {
                return Err("audio and video tracks end at different times".into());
            }
            video_end = Some(end);
        }
        let snapshot: ObjcId = msg_send![composition, copy];
        let asset = RcObjcId::from_owned(NonNull::new(snapshot).ok_or("could not copy finished composition")?);
        let built = Self::make_item(asset.as_id(), reps, clip_secs)?;
        Ok((built, Some(asset)))
    }

    unsafe fn make_item(asset: ObjcId, reps: u64, clip_secs: f64) -> Result<LoopComposition, String> {
        let item: ObjcId = msg_send![class!(AVPlayerItem), playerItemWithAsset: asset];
        let item = NonNull::new(item).ok_or("could not create composition player item")?;
        let item = RcObjcId::from_unowned(item);
        let _: () = msg_send![item.as_id(), setPreferredForwardBufferDuration: PREFERRED_FORWARD_BUFFER_SECS];
        let output = Player::new_video_output().ok_or("could not create composition video output")?;
        let built = LoopComposition { item, output, reps, clip_secs };
        let _: () = msg_send![built.item.as_id(), addOutput: built.output.as_id()];
        Ok(built)
    }

    unsafe fn add_track(composition: ObjcId, source: ObjcId, media_type: ObjcId, range: CMTimeRange) -> Result<ObjcId, String> {
        let track: ObjcId = msg_send![composition, addMutableTrackWithMediaType: media_type preferredTrackID: 0i32];
        if track == nil {
            return Err("could not add mutable track".into());
        }
        Self::insert_range(track, source, range, kCMTimeZero)?;
        Ok(track)
    }

    unsafe fn double_tracks(composition: ObjcId, tracks: &[ObjcId]) -> Result<(), String> {
        let snapshot: ObjcId = msg_send![composition, copy];
        let snapshot = RcObjcId::from_owned(NonNull::new(snapshot).ok_or("could not copy composition")?);
        for &track in tracks {
            let id: i32 = msg_send![track, trackID];
            let source: ObjcId = msg_send![snapshot.as_id(), trackWithTrackID: id];
            if source == nil {
                return Err("track missing from immutable copy".into());
            }
            let range: CMTimeRange = msg_send![source, timeRange];
            Self::insert_range(track, source, range, CMTimeAdd(range.start, range.duration))?;
        }
        Ok(())
    }

    unsafe fn insert_range(dest: ObjcId, source: ObjcId, range: CMTimeRange, at: CMTime) -> Result<(), String> {
        let mut error: ObjcId = nil;
        let inserted: BOOL = msg_send![dest, insertTimeRange: range ofTrack: source atTime: at error: &mut error];
        if inserted == NO {
            return Err(format!("insertTimeRange: {}", playback_error(error)));
        }
        Ok(())
    }
}

unsafe fn playback_error(error: ObjcId) -> String {
    if error != nil {
        let desc: ObjcId = msg_send![error, localizedDescription];
        let text: *const i8 = msg_send![desc, UTF8String];
        if !text.is_null() {
            return std::ffi::CStr::from_ptr(text).to_string_lossy().into_owned();
        }
    }
    "Unknown playback error".into()
}

/// The canPlayType answer for a MIME type (AVPlayer backend). AVFoundation supports MP4/MOV/M4V
/// containers with H.264/H.265/AV1 video and AAC/ALAC/FLAC/MP3 audio. It does **not** support
/// WebM, Ogg, or Matroska containers.
pub fn can_play_type(mime: &str) -> &'static str {
    let base = mime.split(';').next().unwrap_or("").trim();
    match base {
        // AVPlayer handles these natively
        "video/mp4" | "video/x-m4v" | "video/quicktime" => "probably",
        "audio/mp4" | "audio/x-m4a" | "audio/aac" => "probably",
        "audio/mpeg" => "probably",
        "audio/wav" | "audio/x-wav" => "probably",
        "audio/flac" | "audio/x-flac" => "probably",
        // AVFoundation cannot play these container formats
        "video/webm" | "video/ogg" | "video/x-matroska" => "",
        "audio/webm" | "audio/ogg" | "audio/vorbis" | "audio/opus" => "",
        // Unknown audio/video type: AVFoundation might handle it
        _ if base.starts_with("video/") || base.starts_with("audio/") => "maybe",
        _ => "",
    }
}

/// Where a player reads from.
pub enum Source {
    Network(String),
    File(String),
    /// the bytes of the file (copied during the submit; written to a temp file AVFoundation reads)
    Memory(Vec<u8>),
}

/// The ids of the textures a player fills; `Id::NONE` for an audio file.
#[derive(Clone, Copy)]
pub struct Targets {
    pub bgra: Id,
    pub y: Id,
    pub u: Id,
    pub v: Id,
}

/// What the player learned when the item became ready.
pub struct Prepared {
    pub width: u32,
    pub height: u32,
    pub duration_ms: u64,
    pub seekable: bool,
    pub video_tracks: Vec<String>,
    pub audio_tracks: Vec<String>,
}

/// What a presented frame is in the textures.
#[derive(Clone, Copy, Default)]
pub struct FrameInfo {
    pub yuv: bool,
    pub full_range: bool,
    /// The `VideoFrame::matrix` selector: 0 BT.709, 1 BT.601, 2 BT.2020.
    pub matrix: f32,
}

/// The matrix selector of a decoded buffer's YCbCr matrix attachment (its
/// H.273 code point); BT.709 when it has none.
unsafe fn buffer_matrix(pixel_buffer: CVPixelBufferRef) -> f32 {
    let value = CVBufferCopyAttachment(pixel_buffer, kCVImageBufferYCbCrMatrixKey, std::ptr::null_mut());
    if value.is_null() {
        return 0.0;
    }
    let code = CVYCbCrMatrixGetIntegerCodePointForString(value as CFStringRef);
    CFRelease(value);
    match code {
        5 | 6 | 7 => 1.0,
        9 | 10 => 2.0,
        _ => 0.0,
    }
}

/// Keeps the CoreVideo objects of a frame alive while its Metal textures may be sampled; it is
/// stored in the texture and released with it.
struct Keep {
    pixel_buffer: CVPixelBufferRef,
    cv: [CVMetalTextureRef; 2],
}

// SAFETY: CoreVideo objects are usable from any thread
unsafe impl Send for Keep {}

impl Drop for Keep {
    fn drop(&mut self) {
        unsafe {
            for cv in self.cv {
                if !cv.is_null() {
                    CFRelease(cv as *const c_void);
                }
            }
            if !self.pixel_buffer.is_null() {
                CFRelease(self.pixel_buffer as *const c_void);
            }
        }
    }
}

pub struct Player {
    player: RcObjcId,
    player_item: RcObjcId,
    video_output: RcObjcId,
    texture_cache: CVMetalTextureCacheRef,
    targets: Targets,
    device: ObjcId,
    is_prepared: bool,
    prepare_notified: bool,
    /// Tracks the most recent user/widget play-vs-pause command. `poll_frame` uses this to decide
    /// whether a rate-0 AVPlayer should be nudged back into playing, and `check_prepared` uses it to
    /// start playback, so a user-initiated pause sticks.
    should_play: AtomicBool,
    /// The item reached its end and the app has yet to be notified.
    completed: bool,
    /// Desired playback rate (1.0 = normal). Restored after seek via `setRate:`.
    playback_rate: AtomicU32,
    is_looping: bool,
    is_queue: bool,
    loop_file_url: Option<RcObjcId>,
    loop_build: Option<mpsc::Receiver<LoopBuildResult>>,
    loop_asset: Option<RcObjcId>,
    next: Option<LoopComposition>,
    first_item: Option<(RcObjcId, f64)>,
    waiting_for_loop_status: bool,
    loop_reps: u64,
    logged_loop_item_end: bool,
    clip_secs: f64,
    last_presented_repetition: Option<u64>,
    temp_file_path: Option<std::path::PathBuf>,
    /// the CPU upload texture, while the cache path is not used
    cpu_texture: Option<(RcObjcId, usize, usize)>,
    /// Last frame was presented via NV12 Y/UV planes (not BGRA).
    presents_yuv: bool,
    yuv_full_range: bool,
    yuv_matrix: f32,
    /// When set, `poll_frame` holds the previous texture until post-seek warm-up completes (or
    /// the hard timeout clears it).
    post_seek_gate: Option<PostSeekGate>,
    /// Nominal video frame duration, when the track reports a frame rate.
    frame_secs: Option<f64>,
    seam: Option<LoopSeam>,
    /// Output timestamps are the app's clock. AVPlayerItem.currentTime can synchronously wait on
    /// MediaToolbox's decoder lock for hundreds of ms.
    position_secs: f64,
    duration_secs: f64,
    frame_pending: bool,
    has_presented_frame: bool,
    cleaned_up: bool,
    /// the 1x1 plane the biplanar shader still binds as V
    dummy_v: bool,
}

// SAFETY: the Hal drives players under its state lock, one thread at a time; the AVFoundation
// objects it holds are usable from any thread
unsafe impl Send for Player {}

impl Player {
    pub fn new(device: ObjcId, targets: Targets, source: Source, autoplay: bool, is_looping: bool) -> Player {
        let seam = LoopSeam::new();
        unsafe {
            let _: () = msg_send![device, retain];

            let mut texture_cache: CVMetalTextureCacheRef = std::ptr::null_mut();
            let status = CVMetalTextureCacheCreate(std::ptr::null_mut(), std::ptr::null_mut(), device, std::ptr::null_mut(), &mut texture_cache);
            if status != 0 {
                eprintln!("[media] CVMetalTextureCacheCreate failed with status {status}");
            }

            let (url, temp_file_path) = Self::url_from_source(&source);
            let loop_file_url = match &source {
                Source::File(path) if is_looping => {
                    let path = path.split(['?', '#']).next().unwrap_or(path).to_ascii_lowercase();
                    if path.ends_with(".m3u8") || path.ends_with(".mpd") {
                        None
                    } else {
                        NonNull::new(url).map(RcObjcId::from_unowned)
                    }
                }
                _ => None,
            };

            let player_item: ObjcId = msg_send![class!(AVPlayerItem), playerItemWithURL: url];
            let _: () = msg_send![player_item, retain];

            let video_output = Self::new_video_output().expect("could not create video output");
            let _: () = msg_send![player_item, addOutput: video_output.as_id()];

            let is_queue = loop_file_url.is_some();
            let player: ObjcId = if is_queue {
                let items: ObjcId = msg_send![class!(NSArray), arrayWithObject: player_item];
                let queue: ObjcId = msg_send![class!(AVQueuePlayer), queuePlayerWithItems: items];
                let _: () = msg_send![queue, setActionAtItemEnd: PAUSE_AT_ITEM_END];
                queue
            } else {
                msg_send![class!(AVPlayer), playerWithPlayerItem: player_item]
            };
            let _: () = msg_send![player, retain];

            // Let AVPlayer delay playback until it can sustain the rate. With `NO`, seek snaps to
            // a sync frame then micro-stalls. The post-seek gate holds the previous texture until
            // samples are warm, so waiting here is the right behaviour.
            let _: () = msg_send![player, setAutomaticallyWaitsToMinimizeStalling: YES];
            let _: () = msg_send![player_item, setPreferredForwardBufferDuration: PREFERRED_FORWARD_BUFFER_SECS];

            Player {
                // Adopt the retains on the two convenience-created objects.
                player: RcObjcId::from_owned(NonNull::new(player).unwrap()),
                player_item: RcObjcId::from_owned(NonNull::new(player_item).unwrap()),
                video_output,
                texture_cache,
                targets,
                device,
                is_prepared: false,
                prepare_notified: false,
                should_play: AtomicBool::new(autoplay),
                completed: false,
                playback_rate: AtomicU32::new(1.0f32.to_bits()),
                is_looping,
                is_queue,
                loop_file_url,
                loop_build: None,
                loop_asset: None,
                next: None,
                first_item: None,
                waiting_for_loop_status: false,
                loop_reps: 0,
                logged_loop_item_end: false,
                clip_secs: 0.0,
                last_presented_repetition: None,
                temp_file_path,
                cpu_texture: None,
                presents_yuv: false,
                yuv_full_range: false,
                yuv_matrix: 0.0,
                post_seek_gate: None,
                frame_secs: None,
                seam,
                position_secs: 0.0,
                duration_secs: 0.0,
                frame_pending: true,
                has_presented_frame: false,
                cleaned_up: false,
                dummy_v: false,
            }
        }
    }

    unsafe fn new_video_output() -> Option<RcObjcId> {
        // Request BGRA with Metal/IOSurface backing. present_pixel_buffer also handles NV12.
        let attrs = Self::video_output_pixel_buffer_attributes();
        let output: ObjcId = msg_send![class!(AVPlayerItemVideoOutput), alloc];
        let output: ObjcId = msg_send![output, initWithPixelBufferAttributes: attrs];
        let _: () = msg_send![attrs, release];
        NonNull::new(output).map(RcObjcId::from_owned)
    }

    unsafe fn video_output_pixel_buffer_attributes() -> ObjcId {
        let dict: ObjcId = msg_send![class!(NSMutableDictionary), new];
        let fmt: ObjcId = msg_send![class!(NSNumber), numberWithUnsignedInt: kCVPixelFormatType_32BGRA];
        let _: () = msg_send![dict, setObject: fmt forKey: kCVPixelBufferPixelFormatTypeKey as ObjcId];
        let yes: ObjcId = msg_send![class!(NSNumber), numberWithBool: true];
        let _: () = msg_send![dict, setObject: yes forKey: kCVPixelBufferMetalCompatibilityKey as ObjcId];
        let io_props: ObjcId = msg_send![class!(NSDictionary), dictionary];
        let _: () = msg_send![dict, setObject: io_props forKey: kCVPixelBufferIOSurfacePropertiesKey as ObjcId];
        dict
    }

    /// How the newest frame is in the textures.
    pub fn frame_info(&self) -> FrameInfo {
        FrameInfo { yuv: self.presents_yuv, full_range: self.yuv_full_range, matrix: self.yuv_matrix }
    }

    fn clear_yuv_present(&mut self, s: &mut Session, sink: &mut dyn Sink) {
        if self.presents_yuv {
            sink.drop_texture(s, self.targets.y);
            sink.drop_texture(s, self.targets.u);
            sink.drop_texture(s, self.targets.v);
            self.dummy_v = false;
        }
        self.presents_yuv = false;
        self.yuv_full_range = false;
        self.yuv_matrix = 0.0;
    }

    /// Whether `pixel_buffer` is a biplanar 8-bit NV12-style buffer we can wrap.
    unsafe fn is_biplanar_nv12(pixel_buffer: CVPixelBufferRef) -> bool {
        if pixel_buffer.is_null() {
            return false;
        }
        if !CVPixelBufferIsPlanar(pixel_buffer) || CVPixelBufferGetPlaneCount(pixel_buffer) < 2 {
            return false;
        }
        let fmt = CVPixelBufferGetPixelFormatType(pixel_buffer);
        fmt == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange || fmt == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange
    }

    /// Wraps the two planes of a biplanar NV12 `CVPixelBuffer` in Metal textures through the
    /// `CVMetalTextureCache` and installs them as the Y and UV textures; V gets a 1x1 dummy
    /// (shaders still bind three planes, biplanar mode ignores V). Takes ownership of
    /// `pixel_buffer` in every case. False when it could not be shown (the previous frame stays).
    unsafe fn present_nv12(&mut self, s: &mut Session, sink: &mut dyn Sink, pixel_buffer: CVPixelBufferRef) -> bool {
        if self.texture_cache.is_null() {
            eprintln!("[media] adopt_metal_nv12: CVMetalTextureCache not ready");
            CFRelease(pixel_buffer as *const c_void);
            return false;
        }
        // Prefer the buffer's plane sizes (handles coded vs display padding).
        let w = CVPixelBufferGetWidthOfPlane(pixel_buffer, 0);
        let h = CVPixelBufferGetHeightOfPlane(pixel_buffer, 0);
        let cw = CVPixelBufferGetWidthOfPlane(pixel_buffer, 1);
        let ch = CVPixelBufferGetHeightOfPlane(pixel_buffer, 1);
        if w == 0 || h == 0 || cw == 0 || ch == 0 {
            eprintln!("[media] adopt_metal_nv12: empty CVPixelBuffer plane");
            CFRelease(pixel_buffer as *const c_void);
            return false;
        }
        let mut cv_y: CVMetalTextureRef = std::ptr::null_mut();
        let ret_y = CVMetalTextureCacheCreateTextureFromImage(std::ptr::null_mut(), self.texture_cache, pixel_buffer, std::ptr::null_mut(), MTLPixelFormat::R8Unorm as u64, w, h, 0, &mut cv_y);
        if ret_y != 0 || cv_y.is_null() {
            eprintln!("[media] adopt_metal_nv12: Y CVMetalTextureCacheCreateTextureFromImage failed: {ret_y}");
            CFRelease(pixel_buffer as *const c_void);
            return false;
        }
        let mut cv_uv: CVMetalTextureRef = std::ptr::null_mut();
        let ret_uv = CVMetalTextureCacheCreateTextureFromImage(std::ptr::null_mut(), self.texture_cache, pixel_buffer, std::ptr::null_mut(), MTLPixelFormat::RG8Unorm as u64, cw, ch, 1, &mut cv_uv);
        if ret_uv != 0 || cv_uv.is_null() {
            eprintln!("[media] adopt_metal_nv12: UV CVMetalTextureCacheCreateTextureFromImage failed: {ret_uv}");
            CFRelease(cv_y as *const c_void);
            CFRelease(pixel_buffer as *const c_void);
            return false;
        }
        let mtl_y: ObjcId = CVMetalTextureGetTexture(cv_y);
        let mtl_uv: ObjcId = CVMetalTextureGetTexture(cv_uv);
        if mtl_y.is_null() || mtl_uv.is_null() {
            eprintln!("[media] adopt_metal_nv12: CVMetalTextureGetTexture returned null");
            CFRelease(cv_y as *const c_void);
            CFRelease(cv_uv as *const c_void);
            CFRelease(pixel_buffer as *const c_void);
            return false;
        }
        let full_range = CVPixelBufferGetPixelFormatType(pixel_buffer) == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange;
        let matrix = buffer_matrix(pixel_buffer);
        // the CoreVideo objects live as long as the plane textures; the Y texture owns them
        let keep: Box<dyn Any + Send> = Box::new(Keep { pixel_buffer, cv: [cv_y, cv_uv] });
        let t = self.targets;
        if !sink.adopt(s, t.y, mtl_y, w as u32, h as u32, format::R8, Some(keep)) {
            return false;
        }
        sink.adopt(s, t.u, mtl_uv, cw as u32, ch as u32, format::RG8, None);
        if !self.dummy_v {
            self.dummy_v = sink.dummy_plane(s, t.v);
        }
        // the BGRA texture is not in use while the planes are
        sink.drop_texture(s, t.bgra);
        self.cpu_texture = None;
        self.presents_yuv = true;
        self.yuv_full_range = full_range;
        self.yuv_matrix = matrix;
        true
    }

    /// Binds `pixel_buffer` into the textures (BGRA zero-copy or CPU, or NV12 planes). Takes
    /// ownership of `pixel_buffer`.
    unsafe fn present_pixel_buffer(&mut self, s: &mut Session, sink: &mut dyn Sink, pixel_buffer: CVPixelBufferRef) -> bool {
        if pixel_buffer.is_null() {
            return false;
        }
        let width = CVPixelBufferGetWidth(pixel_buffer);
        let height = CVPixelBufferGetHeight(pixel_buffer);
        if width == 0 || height == 0 {
            CFRelease(pixel_buffer as *const c_void);
            return false;
        }
        if Self::is_biplanar_nv12(pixel_buffer) {
            return self.present_nv12(s, sink, pixel_buffer);
        }
        self.clear_yuv_present(s, sink);

        let mut cv_texture: CVMetalTextureRef = std::ptr::null_mut();
        let status = CVMetalTextureCacheCreateTextureFromImage(std::ptr::null_mut(), self.texture_cache, pixel_buffer, std::ptr::null_mut(), MTLPixelFormat::BGRA8Unorm as u64, width, height, 0, &mut cv_texture);
        if status == 0 {
            let mtl_texture: ObjcId = CVMetalTextureGetTexture(cv_texture);
            if !mtl_texture.is_null() {
                let keep: Box<dyn Any + Send> = Box::new(Keep { pixel_buffer: std::ptr::null_mut(), cv: [cv_texture, std::ptr::null_mut()] });
                CFRelease(pixel_buffer as *const c_void);
                self.cpu_texture = None;
                return sink.adopt(s, self.targets.bgra, mtl_texture, width as u32, height as u32, format::BGRA8, Some(keep));
            }
            CFRelease(cv_texture as *const c_void);
        } else {
            eprintln!("[media] CVMetalTextureCacheCreateTextureFromImage failed: {status}, trying a CPU BGRA upload");
        }

        let ok = self.upload_bgra_cpu(s, sink, pixel_buffer, width, height);
        CFRelease(pixel_buffer as *const c_void);
        ok
    }

    unsafe fn upload_bgra_cpu(&mut self, s: &mut Session, sink: &mut dyn Sink, pixel_buffer: CVPixelBufferRef, width: usize, height: usize) -> bool {
        const LOCK_READ_ONLY: CVPixelBufferLockFlags = 1;
        let status = CVPixelBufferLockBaseAddress(pixel_buffer, LOCK_READ_ONLY);
        if status != 0 {
            eprintln!("[media] dropping BGRA frame: pixel buffer lock failed ({status})");
            return false;
        }
        let base = CVPixelBufferGetBaseAddress(pixel_buffer);
        let bpr = CVPixelBufferGetBytesPerRow(pixel_buffer);
        let layout = BgraLayout {
            format: CVPixelBufferGetPixelFormatType(pixel_buffer),
            planar: CVPixelBufferIsPlanar(pixel_buffer),
            has_base: !base.is_null(),
            bytes_per_row: bpr,
            data_size: CVPixelBufferGetDataSize(pixel_buffer) as usize,
        };
        if let Err(reason) = layout.validate(width, height) {
            let _ = CVPixelBufferUnlockBaseAddress(pixel_buffer, LOCK_READ_ONLY);
            eprintln!("[media] dropping BGRA frame: {reason}");
            return false;
        }
        let reuse = self.cpu_texture.as_ref().is_some_and(|(_, w, h)| *w == width && *h == height);
        if !reuse {
            let descriptor: ObjcId = msg_send![class!(MTLTextureDescriptor), new];
            let _: () = msg_send![descriptor, setTextureType: MTLTextureType::D2];
            let _: () = msg_send![descriptor, setWidth: width as u64];
            let _: () = msg_send![descriptor, setHeight: height as u64];
            let _: () = msg_send![descriptor, setDepth: 1u64];
            let _: () = msg_send![descriptor, setPixelFormat: MTLPixelFormat::BGRA8Unorm];
            let _: () = msg_send![descriptor, setStorageMode: MTLStorageMode::Shared];
            let _: () = msg_send![descriptor, setUsage: MTLTextureUsage::ShaderRead];
            let mtl_texture: ObjcId = msg_send![self.device, newTextureWithDescriptor: descriptor];
            let _: () = msg_send![descriptor, release];
            let Some(mtl_texture) = NonNull::new(mtl_texture) else {
                let _ = CVPixelBufferUnlockBaseAddress(pixel_buffer, LOCK_READ_ONLY);
                return false;
            };
            self.cpu_texture = Some((RcObjcId::from_owned(mtl_texture), width, height));
        }
        let (texture, _, _) = self.cpu_texture.as_ref().expect("set above");
        let region = MTLRegion { origin: MTLOrigin { x: 0, y: 0, z: 0 }, size: MTLSize { width: width as u64, height: height as u64, depth: 1 } };
        let started = crate::clock_ns();
        let _: () = msg_send![texture.as_id(), replaceRegion: region mipmapLevel: 0u64 withBytes: base as *const c_void bytesPerRow: bpr as u64];
        s.stats.upload_ns += crate::clock_ns().saturating_sub(started);
        s.stats.upload_bytes += width as u64 * height as u64 * 4;
        let _ = CVPixelBufferUnlockBaseAddress(pixel_buffer, LOCK_READ_ONLY);
        let id = texture.as_id();
        sink.adopt(s, self.targets.bgra, id, width as u32, height as u32, format::BGRA8, None)
    }

    unsafe fn url_from_source(source: &Source) -> (ObjcId, Option<std::path::PathBuf>) {
        match source {
            Source::Network(url_string) => {
                let ns_string = Self::to_nsstring(url_string);
                let url: ObjcId = msg_send![class!(NSURL), URLWithString: ns_string];
                let _: () = msg_send![ns_string, release];
                (url, None)
            }
            Source::File(path) => {
                let ns_string = Self::to_nsstring(path);
                let url: ObjcId = msg_send![class!(NSURL), fileURLWithPath: ns_string];
                let _: () = msg_send![ns_string, release];
                (url, None)
            }
            Source::Memory(data) => {
                // Detect container format from magic bytes for correct file extension.
                static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
                let ext = detect_container_extension(data);
                let tmp_path = std::env::temp_dir().join(format!("makepad_video_{}_{}.{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed), ext));
                let tmp_path_str = tmp_path.to_string_lossy().to_string();
                std::fs::write(&tmp_path, data).unwrap_or_else(|e| {
                    eprintln!("[media] failed to write video to temp file: {e}");
                });
                let ns_string = Self::to_nsstring(&tmp_path_str);
                let url: ObjcId = msg_send![class!(NSURL), fileURLWithPath: ns_string];
                let _: () = msg_send![ns_string, release];
                (url, Some(tmp_path))
            }
        }
    }

    unsafe fn to_nsstring(s: &str) -> ObjcId {
        let ns_string: ObjcId = msg_send![class!(NSString), alloc];
        msg_send![ns_string, initWithBytes: s.as_ptr() length: s.len() encoding: 4u64 /* NSUTF8StringEncoding */]
    }

    /// The current item has played to its end and stopped there.
    unsafe fn at_item_end(&self) -> bool {
        // AVPlayerTimeControlStatus: Paused=0, WaitingToPlayAtSpecifiedRate=1, Playing=2.
        // Waiting means buffering / stall recovery, not ended.
        let time_control: i64 = msg_send![self.player.as_id(), timeControlStatus];
        if time_control == 1 {
            return false;
        }
        let current_sec = self.position_secs;
        let duration_sec = self.duration_secs;
        if !(duration_sec.is_finite() && duration_sec > 0.0 && current_sec.is_finite() && current_sec >= duration_sec - 0.05) {
            return false;
        }
        // Natural end leaves the player paused at EOF while we still want play.
        let rate: f32 = msg_send![self.player.as_id(), rate];
        rate == 0.0 || time_control != 2
    }

    /// Handle end-of-item. True if the queue advanced and the next poll must adopt its output.
    unsafe fn check_looping(&mut self) -> bool {
        if !self.is_looping || !self.is_prepared || self.post_seek_gate.is_some() {
            return false;
        }
        if !self.should_play.load(Ordering::Acquire) || !self.at_item_end() {
            return false;
        }
        if self.next.is_some() {
            let _: () = msg_send![self.player.as_id(), advanceToNextItem];
            return true;
        }
        if let Some(seam) = self.seam.as_mut() {
            seam.wrap(false);
        }
        // At the item's end seek to its absolute start, even for a composition.
        if self.loop_reps > 0 && !self.logged_loop_item_end {
            eprintln!("[media] loop item ended after {} repetitions: one seek", self.loop_reps);
            self.logged_loop_item_end = true;
        }
        self.seek_item(0.0);
        false
    }

    unsafe fn discard_next_output(&mut self) {
        if let Some(next) = self.next.take() {
            let _: () = msg_send![next.item.as_id(), removeOutput: next.output.as_id()];
        }
    }

    unsafe fn restore_first_item(&mut self, error: ObjcId) {
        let reason = if error == nil { "queue has no playable composition item".into() } else { playback_error(error) };
        eprintln!("[media] loop composition failed: {reason}");
        let _: () = msg_send![self.player.as_id(), removeAllItems];
        let _: () = msg_send![self.player.as_id(), setActionAtItemEnd: PAUSE_AT_ITEM_END];
        self.discard_next_output();
        self.loop_build = None;
        self.loop_asset = None;
        // Before the first advance the original item still owns this output.
        if let Some((first, duration)) = self.first_item.take() {
            let _: () = msg_send![self.player_item.as_id(), removeOutput: self.video_output.as_id()];
            let _: () = msg_send![first.as_id(), addOutput: self.video_output.as_id()];
            self.player_item = first;
            self.duration_secs = duration;
        }
        let _: () = msg_send![self.player.as_id(), insertItem: self.player_item.as_id() afterItem: nil];
        self.loop_reps = 0;
        self.waiting_for_loop_status = false;
        self.seek_item(0.0);
    }

    /// An item acquires its playback status after it becomes current. Keep
    /// showing the last texture while it loads, or restore the original item on failure.
    unsafe fn check_loop_item_status(&mut self) -> bool {
        let status: i64 = msg_send![self.player_item.as_id(), status];
        match status {
            1 => self.waiting_for_loop_status = false,
            2 => {
                let error: ObjcId = msg_send![self.player_item.as_id(), error];
                self.restore_first_item(error);
            }
            _ => return false,
        }
        true
    }

    /// If the post-seek gate has exceeded the hard timeout, clear it without presenting. True
    /// when the gate was cleared this call.
    fn clear_post_seek_gate_if_timed_out(&mut self) -> bool {
        let timed_out = self.post_seek_gate.as_ref().is_some_and(|g| g.started.elapsed() >= POST_SEEK_HARD_TIMEOUT);
        if timed_out {
            self.post_seek_gate = None;
            true
        } else {
            false
        }
    }

    /// Ready to present after a playing seek: two distinct PTS, or one sample once AVPlayer can
    /// keep up / is already playing.
    unsafe fn post_seek_ready(&self, new_samples: u32) -> bool {
        if new_samples >= POST_SEEK_MIN_SAMPLES {
            return true;
        }
        if new_samples < 1 {
            return false;
        }
        let likely: bool = msg_send![self.player_item.as_id(), isPlaybackLikelyToKeepUp];
        if likely {
            return true;
        }
        // AVPlayerTimeControlStatusPlaying = 2
        let time_control: i64 = msg_send![self.player.as_id(), timeControlStatus];
        time_control == 2
    }

    /// Whether the player item has become ready to play or has failed. `Ok` carries the metadata
    /// once ready, `Err(msg)` a failure, `None` while still loading.
    pub fn check_prepared(&mut self) -> Option<Result<Prepared, String>> {
        if self.prepare_notified {
            return None;
        }
        unsafe {
            let status: i64 = msg_send![self.player_item.as_id(), status];
            // AVPlayerItemStatusReadyToPlay = 1
            if status == 1 && !self.is_prepared {
                self.is_prepared = true;
                self.prepare_notified = true;

                // Get video dimensions from the asset's video track
                let asset: ObjcId = msg_send![self.player_item.as_id(), asset];
                let media_type_vid = Self::to_nsstring("vide");
                let video_tracks_obj: ObjcId = msg_send![asset, tracksWithMediaType: media_type_vid];
                let _: () = msg_send![media_type_vid, release];

                let video_track_count: usize = msg_send![video_tracks_obj, count];
                if video_track_count > 0 {
                    let track: ObjcId = msg_send![video_tracks_obj, objectAtIndex: 0usize];
                    let fps: f32 = msg_send![track, nominalFrameRate];
                    if fps.is_finite() && fps > 0.0 {
                        self.frame_secs = Some(1.0 / f64::from(fps));
                    }
                }
                if let Some(seam) = self.seam.as_mut() {
                    seam.set_frame_secs(self.frame_secs);
                    seam.prepared();
                }
                // The item's presentation size first: it is the size the
                // picture is shown at, and the only one a stream (HLS) has —
                // its asset lists no tracks, so without it a stream reported
                // 0x0 and the widget could not keep its aspect.
                let presented: NSSize = msg_send![self.player_item.as_id(), presentationSize];
                let (width, height) = if presented.width >= 1.0 && presented.height >= 1.0 {
                    (presented.width as u32, presented.height as u32)
                } else if video_track_count > 0 {
                    let track: ObjcId = msg_send![video_tracks_obj, objectAtIndex: 0usize];
                    let size: NSSize = msg_send![track, naturalSize];
                    (size.width as u32, size.height as u32)
                } else {
                    (0, 0) // audio-only
                };

                let media_type_aud = Self::to_nsstring("soun");
                let audio_tracks_obj: ObjcId = msg_send![asset, tracksWithMediaType: media_type_aud];
                let _: () = msg_send![media_type_aud, release];
                let audio_track_count: usize = msg_send![audio_tracks_obj, count];

                let duration: CMTime = msg_send![self.player_item.as_id(), duration];
                let duration_seconds = CMTimeGetSeconds(duration);
                self.duration_secs = cmtime_secs(duration).unwrap_or(0.0);
                let duration_seconds = if self.is_queue && video_track_count > 0 {
                    let video: ObjcId = msg_send![video_tracks_obj, firstObject];
                    let audio: ObjcId = msg_send![audio_tracks_obj, firstObject];
                    self.clip_secs = cmtime_secs(loop_track_range(video, audio).duration).unwrap_or(0.0);
                    if self.clip_secs > 0.0 { self.clip_secs } else { duration_seconds }
                } else {
                    duration_seconds
                };
                let duration_ms = if duration_seconds.is_finite() && duration_seconds > 0.0 { (duration_seconds * 1000.0) as u64 } else { 0 };

                let seekable_ranges: ObjcId = msg_send![self.player_item.as_id(), seekableTimeRanges];
                let seekable_count: usize = msg_send![seekable_ranges, count];
                let is_seekable = seekable_count > 0 && duration_ms > 0;

                if self.should_play.load(Ordering::Acquire) {
                    self.play();
                }
                if let Some(url) = self.loop_file_url.take() {
                    if video_track_count > 0 {
                        self.loop_build = Some(LoopBuild::start(url, None));
                    }
                }

                let video_tracks = if width > 0 && height > 0 { vec!["video".to_string()] } else { vec![] };
                let audio_tracks = if audio_track_count > 0 { vec!["audio".to_string()] } else { vec![] };
                return Some(Ok(Prepared { width, height, duration_ms, seekable: is_seekable, video_tracks, audio_tracks }));
            }

            // AVPlayerItemStatusFailed = 2
            if status == 2 {
                self.prepare_notified = true;
                let error: ObjcId = msg_send![self.player_item.as_id(), error];
                let err_str = playback_error(error);
                eprintln!("[media] AVPlayer failed to prepare: {err_str}");
                return Some(Err(err_str));
            }
        }
        None
    }

    fn time_ranges(&self, key: ObjcId) -> Vec<(f64, f64)> {
        unsafe {
            let ranges: ObjcId = key;
            let count: usize = msg_send![ranges, count];
            let mut result = Vec::with_capacity(count);
            for i in 0..count {
                let range_val: ObjcId = msg_send![ranges, objectAtIndex: i];
                let range: CMTimeRange = msg_send![range_val, CMTimeRangeValue];
                let start = CMTimeGetSeconds(range.start);
                let end = CMTimeGetSeconds(CMTimeRangeGetEnd(range));
                if start.is_finite() && end.is_finite() && end > start {
                    result.push((start, end));
                }
            }
            result
        }
    }

    /// Seekable time ranges as (start_secs, end_secs) pairs.
    pub fn seekable_ranges(&self) -> Vec<(f64, f64)> {
        if !self.is_prepared {
            return vec![];
        }
        let ranges: ObjcId = unsafe { msg_send![self.player_item.as_id(), seekableTimeRanges] };
        self.time_ranges(ranges)
    }

    /// Buffered (loaded) time ranges as (start_secs, end_secs) pairs.
    pub fn buffered_ranges(&self) -> Vec<(f64, f64)> {
        if !self.is_prepared {
            return vec![];
        }
        let ranges: ObjcId = unsafe { msg_send![self.player_item.as_id(), loadedTimeRanges] };
        self.time_ranges(ranges)
    }

    /// The backend draws with another device: the texture cache is made on it and the frame
    /// shows again (the textures it was bound to were made again, empty). A paused player
    /// seeks to where it stands, as a paused seek shows its frame; a playing one presents its
    /// next frame anyway.
    pub fn device_replaced(&mut self, device: ObjcId) {
        if self.cleaned_up {
            return;
        }
        unsafe {
            if !self.texture_cache.is_null() {
                CVMetalTextureCacheFlush(self.texture_cache, 0);
                CFRelease(self.texture_cache as *const c_void);
                self.texture_cache = std::ptr::null_mut();
            }
            let _: () = msg_send![device, retain];
            let _: () = msg_send![self.device, release];
            self.device = device;
            let status = CVMetalTextureCacheCreate(std::ptr::null_mut(), std::ptr::null_mut(), device, std::ptr::null_mut(), &mut self.texture_cache);
            if status != 0 {
                eprintln!("[media] CVMetalTextureCacheCreate failed with status {status}");
            }
        }
        self.cpu_texture = None;
        if self.has_presented_frame && !self.should_play.load(Ordering::Acquire) {
            self.seek_to(self.current_position_ms());
        } else {
            self.frame_pending = true;
        }
    }

    fn receive_loop_build(&mut self) {
        let Some(receiver) = &self.loop_build else { return };
        let result = match receiver.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => Err("composition worker disconnected".into()),
        };
        self.loop_build = None;
        match result {
            Ok((built, asset, elapsed)) => {
                if let Some(asset) = asset {
                    if self.seam.is_some() {
                        eprintln!("[videoloop] composition_ms={:.1} reps={} clip_s={:.6}", elapsed.as_secs_f64() * 1000.0, built.reps, built.clip_secs);
                    }
                    self.loop_asset = Some(asset);
                }
                let started = self.seam.as_ref().map(|_| Instant::now());
                unsafe {
                    let _: () = msg_send![self.player.as_id(), insertItem: built.item.as_id() afterItem: nil];
                    let _: () = msg_send![self.player.as_id(), setActionAtItemEnd: ADVANCE_AT_ITEM_END];
                }
                if let Some(started) = started {
                    eprintln!("[videoloop] queue_ms={:.1} reps={}", started.elapsed().as_secs_f64() * 1000.0, built.reps);
                }
                self.next = Some(built);
            }
            Err(error) => eprintln!("[media] loop composition failed: {error}"),
        }
    }

    unsafe fn adopt_loop_item(&mut self) {
        let next = self.next.take().expect("adopting the queued item");
        let _: () = msg_send![self.player.as_id(), setActionAtItemEnd: PAUSE_AT_ITEM_END];
        let _: () = msg_send![self.player_item.as_id(), removeOutput: self.video_output.as_id()];
        if self.first_item.is_none() {
            self.first_item = Some((self.player_item.clone(), self.duration_secs));
        }
        self.player_item = next.item;
        self.video_output = next.output;
        self.clip_secs = next.clip_secs;
        self.loop_reps = next.reps;
        self.duration_secs = next.reps as f64 * next.clip_secs;
        self.waiting_for_loop_status = true;
        self.position_secs = 0.0;
        self.frame_pending = true;
        self.last_presented_repetition = None;
        self.post_seek_gate = None;
        if let Some(seam) = self.seam.as_mut() {
            seam.wrap(false);
            eprintln!("[videoloop] advance");
        }
        let asset = self.loop_asset.as_ref().expect("queued item has a composition asset");
        self.loop_build = Some(LoopBuild::start(asset.clone(), Some((self.loop_reps, self.clip_secs))));
    }

    /// Polls for a new video frame. True if a new frame was bound to the textures.
    pub fn poll_frame(&mut self, s: &mut Session, sink: &mut dyn Sink) -> bool {
        if !self.is_prepared {
            return false;
        }
        self.receive_loop_build();
        unsafe {
            if let Some(next) = &self.next {
                let current: ObjcId = msg_send![self.player.as_id(), currentItem];
                if current == next.item.as_id() {
                    self.adopt_loop_item();
                } else if current != self.player_item.as_id() {
                    let error: ObjcId = msg_send![next.item.as_id(), error];
                    self.restore_first_item(error);
                }
            }
            let should_play = self.should_play.load(Ordering::Acquire);
            if !self.frame_pending && !should_play {
                return false;
            }
            if self.check_looping() {
                return false;
            }
            if !self.is_looping && self.is_prepared && should_play && self.post_seek_gate.is_none() && self.at_item_end() {
                self.should_play.store(false, Ordering::Release);
                self.completed = true;
            }
            if self.waiting_for_loop_status && !self.check_loop_item_status() {
                return false;
            }

            // Hard timeout must run even when hasNew stays false, otherwise the gate lasts
            // forever. Clear the gate and keep the previous texture this frame; do not present
            // the lone keyframe on the same poll.
            if self.clear_post_seek_gate_if_timed_out() {
                if self.should_play.load(Ordering::Acquire) {
                    let rate: f32 = msg_send![self.player.as_id(), rate];
                    if rate == 0.0 {
                        self.apply_play_rate();
                    }
                }
                return false;
            }

            let gating = self.post_seek_gate.is_some();
            // While post-seek warming, do not fight AVPlayer's temporary rate-0.
            if !gating {
                let rate: f32 = msg_send![self.player.as_id(), rate];
                if rate == 0.0 && self.should_play.load(Ordering::Acquire) {
                    self.apply_play_rate();
                }
            }

            // Never ask AVPlayerItem for currentTime on the app's thread. Before the output's
            // clock is ready, use the last position/seek target.
            let host_time = CACurrentMediaTime();
            let output_time: CMTime = msg_send![self.video_output.as_id(), itemTimeForHostTime: host_time];
            let query_time = if let Some(seconds) = cmtime_secs(output_time) {
                self.position_secs = seconds;
                output_time
            } else {
                CMTimeMakeWithSeconds(self.position_secs, 600)
            };
            if let Some(seam) = self.seam.as_mut() {
                seam.clock(cmtime_secs(output_time));
            }

            // During the gate, only consume fresh samples, unless we already have >=1 sample and
            // are ready to present: then re-copy the current buffer without waiting for another
            // hasNew.
            let has_new: bool = msg_send![self.video_output.as_id(), hasNewPixelBufferForItemTime: query_time];
            if !has_new {
                let samples = self.post_seek_gate.as_ref().map(|g| g.new_samples).unwrap_or(0);
                if !gating || !self.post_seek_ready(samples) {
                    return false;
                }
            }

            let mut display_time = kCMTimeInvalid;
            let pixel_buffer: CVPixelBufferRef = msg_send![
                self.video_output.as_id(),
                copyPixelBufferForItemTime: query_time
                itemTimeForDisplay: &mut display_time
            ];
            if pixel_buffer.is_null() {
                return false;
            }

            // Display PTS only, never fall back to host-mapped query time.
            let display_secs = cmtime_secs(display_time);

            let samples_after = if let Some(gate) = self.post_seek_gate.as_mut() {
                if display_secs.is_some_and(|pts| not_the_seeks_picture(pts, gate.target_secs, gate.from_secs, self.frame_secs)) {
                    CFRelease(pixel_buffer as *const c_void);
                    return false;
                }
                let pts_changed = match (gate.last_display_secs, display_secs) {
                    (None, Some(pts)) => {
                        gate.last_display_secs = Some(pts);
                        true
                    }
                    (Some(prev), Some(pts)) => {
                        let changed = (pts - prev).abs() > POST_SEEK_PTS_EPS;
                        if changed {
                            gate.last_display_secs = Some(pts);
                        }
                        changed
                    }
                    // Invalid display PTS is not progress.
                    _ => false,
                };
                if pts_changed {
                    gate.new_samples = gate.new_samples.saturating_add(1);
                }
                Some(gate.new_samples)
            } else {
                None
            };
            let hold_post_seek = match samples_after {
                Some(samples) => !self.post_seek_ready(samples),
                None => false,
            };
            if hold_post_seek {
                CFRelease(pixel_buffer as *const c_void);
                return false;
            }
            if self.post_seek_gate.take().is_some() && self.should_play.load(Ordering::Acquire) {
                let rate: f32 = msg_send![self.player.as_id(), rate];
                if rate == 0.0 {
                    self.apply_play_rate();
                }
            }

            let presented = self.present_pixel_buffer(s, sink, pixel_buffer);
            if presented {
                if let Some(seam) = self.seam.as_mut() {
                    if self.loop_reps > 0 {
                        let in_clip = display_secs.map(|seconds| {
                            let (repetition, position) = loop_position(seconds, self.clip_secs);
                            if self.last_presented_repetition.replace(repetition).is_some_and(|last| repetition > last) {
                                seam.wrap(false);
                            }
                            position
                        });
                        seam.presented(in_clip, self.clip_secs);
                    } else {
                        seam.presented(display_secs, self.duration_secs);
                    }
                }
                self.frame_pending = false;
                self.has_presented_frame = true;
                if let Some(seconds) = display_secs {
                    self.position_secs = seconds;
                }
            }
            presented
        }
    }

    pub fn take_completed(&mut self) -> bool {
        std::mem::take(&mut self.completed)
    }

    pub fn current_position_ms(&self) -> u64 {
        let seconds = if self.loop_reps > 0 {
            loop_position(self.position_secs, self.clip_secs).1
        } else if let Some(next) = &self.next {
            // The bare file can outlast the shared audio/video range of the queued composition.
            self.position_secs.min(next.clip_secs)
        } else {
            self.position_secs
        };
        (seconds * 1000.0) as u64
    }

    /// Paused players with a displayed frame do no work until play or seek.
    pub fn needs_poll(&self) -> bool {
        !self.prepare_notified || (self.is_prepared && (self.loop_build.is_some() || self.frame_pending || self.should_play.load(Ordering::Acquire)))
    }

    pub fn seek_to(&mut self, position_ms: u64) {
        let target = position_ms as f64 / 1000.0;
        let seconds = if self.loop_reps > 0 {
            let (repetition, _) = loop_position(self.position_secs, self.clip_secs);
            loop_seek_target(repetition, target, self.clip_secs, self.loop_reps)
        } else {
            target
        };
        self.seek_item(seconds);
    }

    fn seek_item(&mut self, seconds: f64) {
        self.completed = false;
        unsafe {
            let from_secs = self.position_secs;
            self.position_secs = seconds;
            self.frame_pending = true;
            let time = CMTimeMakeWithSeconds(seconds, ITEM_SEEK_TIMESCALE);
            // `cancelPendingSeeks` lives on AVPlayerItem, not AVPlayer.
            let _: () = msg_send![self.player_item.as_id(), cancelPendingSeeks];

            // Land exactly on the picture at the target, as the session and the other platform
            // players do; AVPlayer decodes from the sync picture before it. Avoid
            // completionHandler/preroll gating: those paths can leave playback suppressed
            // forever if a callback is dropped.
            let _: () = msg_send![
                self.player.as_id(),
                seekToTime: time
                toleranceBefore: kCMTimeZero
                toleranceAfter: kCMTimeZero
            ];
            let _: () = msg_send![self.video_output.as_id(), requestNotificationOfMediaDataChangeWithAdvanceInterval: 0.0f64];
            self.arm_post_seek_gate(seconds, from_secs);
        }
    }

    fn arm_post_seek_gate(&mut self, target_secs: f64, from_secs: f64) {
        self.last_presented_repetition = None;
        // Only gate while playing: a paused seek should show the target frame.
        if self.should_play.load(Ordering::Acquire) {
            self.post_seek_gate = Some(PostSeekGate { new_samples: 0, last_display_secs: None, started: Instant::now(), target_secs, from_secs });
            self.apply_play_rate();
        } else {
            self.post_seek_gate = None;
        }
    }

    fn apply_play_rate(&self) {
        unsafe {
            let rate = f32::from_bits(self.playback_rate.load(Ordering::Relaxed)).max(0.05);
            let _: () = msg_send![self.player.as_id(), setRate: rate];
        }
    }

    pub fn play(&mut self) {
        self.completed = false;
        self.should_play.store(true, Ordering::Release);
        // Defer setRate while post-seek warming; it is restored when the gate opens.
        if self.post_seek_gate.is_none() {
            self.apply_play_rate();
        }
    }

    pub fn pause(&mut self) {
        self.should_play.store(false, Ordering::Release);
        self.post_seek_gate = None;
        unsafe {
            let _: () = msg_send![self.player.as_id(), pause];
        }
    }

    pub fn resume(&mut self) {
        self.play();
    }

    pub fn mute(&self, on: bool) {
        unsafe {
            let _: () = msg_send![self.player.as_id(), setMuted: if on { YES } else { NO }];
        }
    }

    pub fn set_volume(&self, volume: f64) {
        unsafe {
            let vol = volume.clamp(0.0, 1.0) as f32;
            let _: () = msg_send![self.player.as_id(), setVolume: vol];
        }
    }

    pub fn set_playback_rate(&self, rate: f64) {
        let rate = (rate as f32).max(0.05);
        self.playback_rate.store(rate.to_bits(), Ordering::Relaxed);
        // Store desired rate always; apply immediately only when not warming.
        if self.should_play.load(Ordering::Acquire) && self.post_seek_gate.is_none() {
            unsafe {
                let _: () = msg_send![self.player.as_id(), setRate: rate];
            }
        }
    }

    /// The textures the player filled (to drop when it ends).
    pub fn targets(&self) -> Targets {
        self.targets
    }

    pub fn cleanup(&mut self) {
        // Explicit cleanup is followed by Drop: release the device and the output attachment
        // only once.
        if self.cleaned_up {
            return;
        }
        self.cleaned_up = true;
        self.is_prepared = false;
        self.prepare_notified = true;
        self.loop_file_url = None;
        self.loop_build = None;
        self.loop_asset = None;
        self.first_item = None;
        unsafe {
            self.should_play.store(false, Ordering::Release);
            let _: () = msg_send![self.player_item.as_id(), cancelPendingSeeks];
            let _: () = msg_send![self.player.as_id(), pause];
            let _: () = msg_send![self.player_item.as_id(), removeOutput: self.video_output.as_id()];
            if self.is_queue {
                self.discard_next_output();
                let _: () = msg_send![self.player.as_id(), removeAllItems];
            }
            if !self.texture_cache.is_null() {
                CVMetalTextureCacheFlush(self.texture_cache, 0);
                CFRelease(self.texture_cache as *const c_void);
                self.texture_cache = std::ptr::null_mut();
            }
        }
        // Clean up the temp file of an in-memory source
        if let Some(path) = self.temp_file_path.take() {
            let _ = std::fs::remove_file(path);
        }
        self.cpu_texture = None;
        unsafe {
            let _: () = msg_send![self.device, release];
            self.device = nil;
        }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.cleanup();
    }
}

/// Detect container format from magic bytes and return an appropriate file extension.
fn detect_container_extension(data: &[u8]) -> &'static str {
    if data.len() < 12 {
        return "mp4";
    }
    // WebM/Matroska: starts with EBML header 0x1A45DFA3
    if data.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        return "webm";
    }
    // Ogg: starts with "OggS"
    if data.starts_with(b"OggS") {
        return "ogg";
    }
    // RIFF/AVI/WAV: starts with "RIFF"
    if data.starts_with(b"RIFF") {
        if &data[8..12] == b"AVI " {
            return "avi";
        }
        return "wav";
    }
    // FLAC: starts with "fLaC"
    if data.starts_with(b"fLaC") {
        return "flac";
    }
    // MP3: ID3 tag or sync word
    if data.starts_with(b"ID3") || (data[0] == 0xFF && (data[1] & 0xE0) == 0xE0) {
        return "mp3";
    }
    // QuickTime/MP4: check for ftyp box
    if &data[4..8] == b"ftyp" {
        let brand = &data[8..12];
        if brand == b"qt  " {
            return "mov";
        }
        return "mp4";
    }
    "mp4"
}

#[cfg(test)]
mod tests {
    use super::{before_seek_target, not_the_seeks_picture};

    #[test]
    fn a_picture_before_the_target_does_not_open_the_gate() {
        let frame = Some(0.04);
        for (display, target, frame_secs, before) in [
            (1.64, 2.0, frame, true),
            (1.80, 2.0, frame, true),
            (1.96, 2.0, frame, false),
            (2.0, 2.0, frame, false),
            (1.96, 1.99, frame, false),
            (1.99, 2.0, None, true),
            (2.0, 2.0, None, false),
        ] {
            assert_eq!(
                before_seek_target(display, target, frame_secs),
                before,
                "picture {display}, target {target}, frame {frame_secs:?}"
            );
        }
    }

    #[test]
    fn a_picture_from_where_the_seek_left_is_refused() {
        let frame = Some(0.04);
        for (from, target, display, frame_secs, refused) in [
            (2.32, 2.0, 2.36, frame, true),
            (2.32, 2.0, 2.32, frame, true),
            (2.32, 2.0, 2.0, frame, false),
            (2.32, 2.0, 1.96, frame, false),
            (2.32, 2.0, 2.04, frame, false),
            (2.32, 2.0, 2.08, frame, false),
            (1.25, 2.0, 1.64, frame, true),
            (1.25, 2.0, 1.80, frame, true),
            (1.25, 2.0, 1.96, frame, false),
            (1.25, 2.0, 2.0, frame, false),
            (1.25, 1.99, 1.96, frame, false),
            (1.25, 2.0, 1.99, None, true),
            (1.25, 2.0, 2.0, None, false),
            (2.04, 2.0, 2.04, frame, false),
            (2.04, 2.0, 2.36, frame, false),
            (2.32, 0.0, 0.0, frame, false),
        ] {
            assert_eq!(
                not_the_seeks_picture(display, target, from, frame_secs),
                refused,
                "seek from {from} to {target}, picture {display}, frame {frame_secs:?}"
            );
        }
    }
}
