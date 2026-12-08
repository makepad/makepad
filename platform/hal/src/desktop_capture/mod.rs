//! OS capture. Calls into the app use C-layout views borrowed for the duration
//! of the callback. Neither Rust closures nor their vtables cross the host ABI.
#[cfg(target_os = "macos")]
mod macos;
#[cfg(not(any(target_os = "macos", target_os = "windows", all(target_os = "linux", not(makepad_os)))))]
mod stub;
#[cfg(target_os = "macos")]
use macos as backend;
#[cfg(not(any(target_os = "macos", target_os = "windows", all(target_os = "linux", not(makepad_os)))))]
use stub as backend;

#[cfg(all(target_os = "linux", not(makepad_os)))]
mod linux;
#[cfg(all(target_os = "linux", not(makepad_os)))]
use linux as native;
#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "windows")]
use windows as native;
#[cfg(any(all(target_os = "linux", not(makepad_os)), target_os = "windows"))]
use worker as backend;

pub const DISPLAY: u32 = 0;
pub const WINDOW: u32 = 1;
pub const REGION: u32 = 2;
pub const SYSTEM_PICKER: u32 = 3;

pub const FRAME: u32 = 0;
pub const AUDIO: u32 = 1;
pub const ENDED: u32 = 2;
/// Borrowed array of channel pointers. The length is the number of frames.
pub const PLANAR_AUDIO: u32 = 3;

#[cfg_attr(not(target_arch = "wasm32"), relax_api::relax_api(plain))]
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Options {
    pub kind: u32,
    pub source_id: u64,
    pub rect: [f64; 4],
    pub max_fps: u32,
    pub max_width: u32,
    pub max_height: u32,
    pub show_cursor: bool,
    pub capture_audio: bool,
    pub exclude_self: bool,
}

#[cfg_attr(not(target_arch = "wasm32"), relax_api::relax_api(plain))]
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Bytes {
    pub ptr: *const u8,
    pub len: usize,
}

impl From<&[u8]> for Bytes {
    fn from(bytes: &[u8]) -> Self {
        Self {
            ptr: bytes.as_ptr(),
            len: bytes.len(),
        }
    }
}

#[cfg_attr(not(target_arch = "wasm32"), relax_api::relax_api(plain))]
#[repr(C)]
pub struct SourceInfo {
    pub kind: u32,
    pub id: u64,
    pub display_id: u64,
    pub bounds: [f64; 4],
    pub pixel_size: [u32; 2],
    pub scale: f64,
    pub primary: bool,
    pub pid: u32,
    pub on_screen: bool,
    pub is_self: bool,
    pub name: Bytes,
    pub app: Bytes,
    pub thumbnail_size: [u32; 2],
    pub rgba: Bytes,
}

/// All views are valid until the callback returns. An empty list may have a null pointer.
pub type SourcesFn = extern "C" fn(u64, *const SourceInfo, usize, bool, Bytes);
/// FRAME: borrowed CVPixelBuffer on macOS, tightly packed BGRA8 on Linux/Windows. AUDIO: borrowed interleaved
/// f32 samples, sample count, rate and channels. ENDED: borrowed UTF-8 bytes.
pub type UpdateFn = extern "C" fn(usize, u32, *const u8, usize, u32, u32, u64);
pub type DiscardFn = extern "C" fn(usize);

#[cfg(not(target_arch = "wasm32"))]
relax_api::option_layouts! {
    ([f64; 4], [u32; 2]),
    [f64; 4],
    ([f64; 4], f64),
}

pub const OK: u32 = 0;
pub const UNSUPPORTED: u32 = 1;
pub const PICKER_UNAVAILABLE: u32 = 2;
pub const INVALID_SIZE: u32 = 3;
pub const CLOSED: u32 = 4;
pub const WRONG_DISPLAY: u32 = 5;
pub const PERMISSION: u32 = 6;
pub const UNAVAILABLE: u32 = 7;

pub fn error_text(code: u32) -> &'static str {
    match code {
        UNSUPPORTED => "desktop capture not yet implemented on this platform",
        PICKER_UNAVAILABLE => "the system picker is unavailable on this platform",
        INVALID_SIZE => "capture dimensions must admit an even image of at least 16 by 16 pixels",
        CLOSED => "desktop capture has ended",
        WRONG_DISPLAY => "the crop must be on the display being captured",
        PERMISSION => "screen recording permission is required",
        #[cfg(target_os = "macos")]
        UNAVAILABLE => "ScreenCaptureKit is unavailable",
        #[cfg(not(target_os = "macos"))]
        UNAVAILABLE => "desktop capture is unavailable",
        _ => "desktop capture failed",
    }
}

/// Input and output rectangles use display-local logical coordinates.
pub fn clamp_capture_region(bounds: [f64; 4], scale: f64, rect: [f64; 4]) -> Option<([f64; 4], [u32; 2])> {
    let [_, _, w, h] = bounds;
    let [x, y, rw, rh] = rect;
    if ![w, h, scale, x, y, rw, rh].iter().all(|n| n.is_finite())
        || w <= 0.
        || h <= 0.
        || scale <= 0.
        || rw <= 0.
        || rh <= 0.
    {
        return None;
    }
    let left = x.max(0.);
    let top = y.max(0.);
    let width = (x + rw).min(w) - left;
    let height = (y + rh).min(h) - top;
    let pixels = [
        (width * scale).round() as u32 & !1,
        (height * scale).round() as u32 & !1,
    ];
    (pixels[0] >= 16 && pixels[1] >= 16).then_some(([left, top, width, height], pixels))
}

#[cfg_attr(not(target_arch = "wasm32"), relax_api::relax_api)]
pub fn list_sources(request: u64, thumbnails: bool, done: SourcesFn) {
    backend::list_sources(request, thumbnails, done);
}

/// The backend takes the context on every return path and discards it once
/// the last admitted callback has returned.
#[cfg_attr(not(target_arch = "wasm32"), relax_api::relax_api)]
pub fn start_capture(
    session: u32,
    id: u64,
    opts: &Options,
    ctx: usize,
    update: UpdateFn,
    discard: DiscardFn,
) -> u32 {
    backend::start_capture(session, id, *opts, ctx, update, discard)
}

#[cfg_attr(not(target_arch = "wasm32"), relax_api::relax_api)]
pub fn update_region(id: u64, display: u64, rect: &[f64; 4]) -> u32 {
    backend::update_region(id, display, *rect)
}

#[cfg_attr(not(target_arch = "wasm32"), relax_api::relax_api)]
pub fn stop_capture(id: u64) {
    backend::stop_capture(id);
}

#[cfg(any(target_os = "macos", all(target_os = "linux", not(makepad_os)), target_os = "windows"))]
pub(crate) use backend::{end_run, session_closed};

/// Common CPU-frame delivery for the Linux and Windows capture workers.
#[cfg(any(all(target_os = "linux", not(makepad_os)), target_os = "windows"))]
mod worker {
    use super::*;
    use crate::{call_scope::Scope, lock};
    use std::{
        sync::{
            atomic::{AtomicBool, AtomicU8, Ordering},
            mpsc, Arc, Mutex, OnceLock,
        },
        thread,
        time::Duration,
    };

    #[derive(Default)]
    pub(super) struct Source {
        pub kind: u32,
        pub id: u64,
        pub display_id: u64,
        pub bounds: [f64; 4],
        pub size: [u32; 2],
        pub scale: f64,
        pub primary: bool,
        pub pid: u32,
        pub name: String,
        pub app: String,
        pub thumbnail: Image,
    }
    impl Source {
        fn view(&self, thumbnails: bool) -> SourceInfo {
            SourceInfo {
                kind: self.kind,
                id: self.id,
                display_id: self.display_id,
                bounds: self.bounds,
                pixel_size: self.size,
                scale: self.scale,
                primary: self.primary,
                pid: self.pid,
                on_screen: true,
                is_self: self.pid == std::process::id(),
                name: self.name.as_bytes().into(),
                app: self.app.as_bytes().into(),
                thumbnail_size: if thumbnails {
                    self.thumbnail.size
                } else {
                    [0; 2]
                },
                rgba: if thumbnails {
                    self.thumbnail.bytes.as_slice()
                } else {
                    &[]
                }
                .into(),
            }
        }
    }

    #[derive(Default)]
    pub(super) struct Image {
        pub size: [u32; 2],
        pub bytes: Vec<u8>,
    }

    #[derive(Copy, Clone)]
    pub(super) struct PixelFormat {
        pub rgb: bool,
        pub alpha: bool,
    }
    impl PixelFormat {
        pub const BGRX: Self = Self {
            rgb: false,
            alpha: false,
        };
        pub const BGRA: Self = Self {
            rgb: false,
            alpha: true,
        };
    }

    /// Nearest-neighbor sampling works on visible pixels only, including for a
    /// padded XImage, SPA chunk or mapped D3D texture. X channels become opaque.
    pub(super) fn pack(
        bytes: &[u8],
        stride: usize,
        crop: [u32; 4],
        limits: [u32; 2],
        format: PixelFormat,
        thumbnail: bool,
    ) -> Result<Image, String> {
        let [x, y, w, h] = crop;
        let right = (x as usize)
            .checked_add(w as usize)
            .and_then(|v| v.checked_mul(4));
        let bottom = (y as usize)
            .checked_add(h as usize)
            .and_then(|v| v.checked_sub(1));
        if w == 0
            || h == 0
            || right.is_none_or(|v| v > stride)
            || bottom
                .and_then(|v| v.checked_mul(stride))
                .and_then(|off| off.checked_add(right?))
                .is_none_or(|end| end > bytes.len())
        {
            return Err("invalid desktop frame pitch or crop".into());
        }
        let size = output_size([w, h], limits, thumbnail)
            .ok_or_else(|| error_text(INVALID_SIZE).to_string())?;
        let [ow, oh] = size;
        let swap_rb = format.rgb != thumbnail;
        let step = w / ow;
        let remainder = (w % ow) as usize;
        let mut pixels = Vec::with_capacity(ow as usize * oh as usize * 4);
        for j in 0..oh {
            let row =
                (y as usize + (j as u64 * h as u64 / oh as u64) as usize) * stride + x as usize * 4;
            if ow == w && !swap_rb {
                pixels.extend_from_slice(&bytes[row..row + w as usize * 4]);
                if format.alpha {
                    continue;
                }
                let end = pixels.len();
                for a in pixels[end - w as usize * 4 + 3..].iter_mut().step_by(4) {
                    *a = 255;
                }
            } else {
                let mut p = row;
                let mut fraction = 0usize;
                for _ in 0..ow {
                    let (b, r) = if swap_rb {
                        (bytes[p + 2], bytes[p])
                    } else {
                        (bytes[p], bytes[p + 2])
                    };
                    let alpha = if format.alpha { bytes[p + 3] } else { 255 };
                    pixels.extend_from_slice(&[b, bytes[p + 1], r, alpha]);
                    p += step as usize * 4;
                    fraction += remainder;
                    if fraction >= ow as usize {
                        fraction -= ow as usize;
                        p += 4;
                    }
                }
            }
        }
        Ok(Image {
            size,
            bytes: pixels,
        })
    }

    fn output_size([w, h]: [u32; 2], limits: [u32; 2], thumbnail: bool) -> Option<[u32; 2]> {
        if w == 0 || h == 0 {
            return None;
        }
        let factor = (limits[0] as f64 / w as f64)
            .min(limits[1] as f64 / h as f64)
            .min(1.);
        let size = [w, h].map(|v| {
            let v = (v as f64 * factor).round() as u32;
            if thumbnail {
                v.max(1)
            } else {
                v & !1
            }
        });
        if !thumbnail && size.iter().any(|v| *v < 16) {
            return None;
        }
        Some(size)
    }

    pub(super) fn crop_box_for_region(
        bounds: [f64; 4],
        scale: f64,
        rect: [f64; 4],
    ) -> Option<[u32; 4]> {
        let ([x, y, ..], [w, h]) = clamp_capture_region(bounds, scale, rect)?;
        let px = (bounds[2] * scale).round() as u32;
        let py = (bounds[3] * scale).round() as u32;
        Some([
            ((x * scale).round() as u32).min(px.checked_sub(w)?),
            ((y * scale).round() as u32).min(py.checked_sub(h)?),
            w,
            h,
        ])
    }

    struct Listing {
        request: u64,
        thumbnails: bool,
        done: SourcesFn,
        scope: Scope,
    }
    impl Listing {
        fn finish(&self, rows: &[Source], picker: bool, error: &str) {
            let views: Vec<_> = rows.iter().map(|s| s.view(self.thumbnails)).collect();
            self.scope.call(|| {
                (self.done)(
                    self.request,
                    views.as_ptr(),
                    views.len(),
                    picker,
                    error.as_bytes().into(),
                )
            });
        }
    }
    struct ListWorker {
        wake: mpsc::SyncSender<()>,
        pending: Arc<Mutex<Vec<Listing>>>,
        active: Arc<AtomicBool>,
    }
    static LIST_WORKER: Mutex<Option<ListWorker>> = Mutex::new(None);
    pub(super) fn list_sources(request: u64, thumbnails: bool, done: SourcesFn) {
        let job = Listing {
            request,
            thumbnails,
            done,
            scope: Scope::here(),
        };
        if native::system_picker() {
            return job.finish(&[], true, "");
        }
        let mut current = lock(&LIST_WORKER);
        if current.is_none() {
            let (wake, rx) = mpsc::sync_channel::<()>(1);
            let pending = Arc::new(Mutex::new(Vec::<Listing>::new()));
            let pending_jobs = pending.clone();
            let active = Arc::new(AtomicBool::new(true));
            let running = active.clone();
            let spawn = thread::Builder::new()
                .name("desktop sources".into())
                .spawn(move || {
                    for () in rx {
                        if !running.load(Ordering::Acquire) {
                            break;
                        }
                        let jobs = std::mem::take(&mut *lock(&pending_jobs));
                        if jobs.is_empty() {
                            continue;
                        }
                        let rows = native::enumerate(jobs.iter().any(|job| job.thumbnails));
                        for job in jobs {
                            if !running.load(Ordering::Acquire) {
                                break;
                            }
                            match &rows {
                                Ok(rows) => job.finish(rows, false, ""),
                                Err(e) => job.finish(&[], false, e),
                            }
                        }
                    }
                });
            if let Err(e) = spawn {
                drop(current);
                return job.finish(&[], false, &e.to_string());
            }
            *current = Some(ListWorker {
                wake,
                pending,
                active,
            });
        }
        let worker = current.as_ref().unwrap();
        lock(&worker.pending).push(job);
        // A full wake slot already covers this request. All callers waiting
        // for the next snapshot keep their own callback and request number.
        if let Err(mpsc::TrySendError::Disconnected(())) = worker.wake.try_send(()) {
            let jobs = std::mem::take(&mut *lock(&worker.pending));
            *current = None;
            drop(current);
            for job in jobs {
                job.finish(&[], false, "desktop source worker ended");
            }
        }
    }

    struct Sink {
        scope: Scope,
        ctx: usize,
        update: UpdateFn,
        discard: DiscardFn,
    }
    impl Drop for Sink {
        fn drop(&mut self) {
            self.scope.call(|| (self.discard)(self.ctx));
        }
    }
    struct Region {
        rect: Option<[f64; 4]>,
        geometry: Option<([f64; 4], f64)>,
    }
    const RUNNING: u8 = 0;
    const STOPPING: u8 = 1;
    const REVOKED: u8 = 2;
    pub(super) struct Capture {
        pub opts: Options,
        pub id: u64,
        session: u32,
        region: Mutex<Region>,
        sink: Mutex<Option<Arc<Sink>>>,
        state: AtomicU8,
        #[cfg(all(target_os = "linux", not(makepad_os)))]
        portal_socket: Mutex<std::sync::Weak<std::os::unix::net::UnixStream>>,
        thread: OnceLock<thread::Thread>,
    }
    impl Capture {
        pub fn active(&self) -> bool {
            self.state.load(Ordering::Acquire) == RUNNING
        }
        pub fn interval(&self) -> Duration {
            Duration::from_secs_f64(1. / self.opts.max_fps.clamp(1, 60) as f64)
        }
        pub fn limits(&self) -> [u32; 2] {
            [self.opts.max_width, self.opts.max_height]
        }
        pub fn crop(&self, bounds: [f64; 4], scale: f64) -> Result<[u32; 4], String> {
            let mut r = lock(&self.region);
            r.geometry = Some((bounds, scale));
            let rect = r.rect.unwrap_or([0., 0., bounds[2], bounds[3]]);
            crop_box_for_region(bounds, scale, rect).ok_or_else(|| error_text(INVALID_SIZE).into())
        }
        fn send(&self, kind: u32, bytes: &[u8], size: [u32; 2]) {
            let sink = lock(&self.sink).clone();
            if let Some(s) = sink {
                s.scope.call(|| {
                    let state = self.state.load(Ordering::Acquire);
                    if state == RUNNING || kind == ENDED && state == STOPPING {
                        (s.update)(
                            s.ctx,
                            kind,
                            bytes.as_ptr(),
                            bytes.len(),
                            size[0],
                            size[1],
                            crate::clock::raw_ns(),
                        );
                    }
                });
            }
        }
        pub fn frame(&self, frame: &Image) {
            self.send(FRAME, &frame.bytes, frame.size);
        }
        #[cfg(all(target_os = "linux", not(makepad_os)))]
        pub fn interrupt_portal_on_stop(
            &self,
            fd: std::os::fd::BorrowedFd<'_>,
        ) -> std::io::Result<Arc<std::os::unix::net::UnixStream>> {
            let socket = Arc::new(std::os::unix::net::UnixStream::from(
                fd.try_clone_to_owned()?,
            ));
            let mut slot = lock(&self.portal_socket);
            if !self.active() {
                return Err(std::io::Error::other("screen sharing stopped"));
            }
            *slot = Arc::downgrade(&socket);
            Ok(socket)
        }
        fn wake(&self) {
            if let Some(thread) = self.thread.get() {
                thread.unpark();
            }
            #[cfg(all(target_os = "linux", not(makepad_os)))]
            if let Some(socket) = lock(&self.portal_socket).upgrade() {
                let _ = socket.shutdown(std::net::Shutdown::Both);
            }
        }
        fn cancel(&self) {
            self.state.store(REVOKED, Ordering::Release);
            self.wake();
            let sink = lock(&self.sink).take();
            drop(sink);
        }
    }
    static CAPTURES: Mutex<Vec<Arc<Capture>>> = Mutex::new(Vec::new());
    pub(super) fn start_capture(
        session: u32,
        id: u64,
        opts: Options,
        ctx: usize,
        update: UpdateFn,
        discard: DiscardFn,
    ) -> u32 {
        let sink = Arc::new(Sink {
            scope: Scope::here(),
            ctx,
            update,
            discard,
        });
        if opts.max_width < 16 || opts.max_height < 16 {
            return INVALID_SIZE;
        }
        if !matches!(opts.kind, DISPLAY | WINDOW | REGION)
            && !(opts.kind == SYSTEM_PICKER && native::system_picker())
        {
            return PICKER_UNAVAILABLE;
        }
        let c = Arc::new(Capture {
            id,
            session,
            opts,
            sink: Mutex::new(Some(sink)),
            region: Mutex::new(Region {
                rect: (opts.kind == REGION).then_some(opts.rect),
                geometry: None,
            }),
            state: AtomicU8::new(RUNNING),
            #[cfg(all(target_os = "linux", not(makepad_os)))]
            portal_socket: Mutex::new(std::sync::Weak::new()),
            thread: OnceLock::new(),
        });
        {
            let mut running = lock(&CAPTURES);
            if running.iter().any(|s| s.id == id) {
                return CLOSED;
            }
            running.push(c.clone());
        }
        let worker = c.clone();
        let spawned = thread::Builder::new()
            .name("desktop capture".into())
            .spawn(move || {
                let _ = worker.thread.set(thread::current());
                let result = if worker.active() {
                    native::capture(&worker)
                } else {
                    Ok(())
                };
                let reason = result
                    .as_ref()
                    .err()
                    .map_or("screen sharing stopped", String::as_str);
                let reason = if worker.active() {
                    reason
                } else {
                    "screen sharing stopped"
                };
                worker.send(ENDED, reason.as_bytes(), [0; 2]);
                worker.cancel();
                lock(&CAPTURES).retain(|v| !Arc::ptr_eq(v, &worker));
            });
        if spawned.is_err() {
            c.cancel();
            lock(&CAPTURES).retain(|v| !Arc::ptr_eq(v, &c));
            return UNAVAILABLE;
        }
        OK
    }
    pub(super) fn update_region(id: u64, display: u64, rect: [f64; 4]) -> u32 {
        let Some(c) = lock(&CAPTURES).iter().find(|c| c.id == id).cloned() else {
            return CLOSED;
        };
        if c.opts.kind == WINDOW || c.opts.source_id != display {
            return WRONG_DISPLAY;
        }
        let mut r = lock(&c.region);
        if !c.active() {
            return CLOSED;
        }
        if !rect.iter().all(|n| n.is_finite())
            || rect[2] <= 0.
            || rect[3] <= 0.
            || r.geometry.is_some_and(|(b, s)| {
                crop_box_for_region(b, s, rect)
                    .and_then(|[_, _, w, h]| output_size([w, h], c.limits(), false))
                    .is_none()
            })
        {
            return INVALID_SIZE;
        }
        r.rect = Some(rect);
        OK
    }
    pub(super) fn stop_capture(id: u64) {
        let c = lock(&CAPTURES).iter().find(|c| c.id == id).cloned();
        if let Some(c) = c {
            // Keep the entry until ENDED returns. A concurrent JIT teardown can
            // still revoke the sink while the worker is closing the native stream.
            let _ =
                c.state
                    .compare_exchange(RUNNING, STOPPING, Ordering::AcqRel, Ordering::Acquire);
            c.wake();
        }
    }
    pub(crate) fn session_closed(session: u32) {
        let removed = lock(&CAPTURES)
            .extract_if(.., |c| c.session == session)
            .collect::<Vec<_>>();
        for c in removed {
            c.cancel();
        }
    }
    pub(crate) fn end_run() {
        if let Some(w) = lock(&LIST_WORKER).take() {
            w.active.store(false, Ordering::Release);
        }
        let captures = std::mem::take(&mut *lock(&CAPTURES));
        for c in captures {
            c.cancel();
        }
    }
}
