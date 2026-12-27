use super::*;
use crate::{call_scope::Scope, lock};
use makepad_apple_sys::*;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};

const BGRA: u32 = u32::from_be_bytes(*b"BGRA");

fn owned(obj: ObjcId) -> Result<RcObjcId, String> {
    NonNull::new(obj)
        .map(RcObjcId::from_owned)
        .ok_or_else(|| "ScreenCaptureKit could not create an object".into())
}
fn retained(obj: ObjcId) -> Option<RcObjcId> {
    NonNull::new(obj).map(RcObjcId::from_unowned)
}
unsafe fn string(obj: ObjcId) -> String {
    if obj == nil {
        String::new()
    } else {
        nsstring_to_string(obj)
    }
}
unsafe fn description(error: ObjcId, fallback: &str) -> String {
    if error == nil {
        fallback.into()
    } else {
        string(msg_send![error, localizedDescription])
    }
}
unsafe fn objects(array: ObjcId) -> impl Iterator<Item = ObjcId> {
    let count: usize = msg_send![array, count];
    (0..count).map(move |i| msg_send![array, objectAtIndex: i])
}
fn coordinates(r: NSRect) -> [f64; 4] {
    [r.origin.x, r.origin.y, r.size.width, r.size.height]
}
fn ns_rect([x, y, width, height]: [f64; 4]) -> NSRect {
    NSRect {
        origin: NSPoint { x, y },
        size: NSSize { width, height },
    }
}

/// GCD owns the work until invocation. Each job drains its temporary Cocoa objects.
fn enqueue<F: FnOnce() + Send + 'static>(queue: ObjcId, f: F) {
    unsafe extern "C" fn invoke<F: FnOnce()>(p: *mut c_void) {
        let pool = makepad_objc_sys::runtime::objc_autoreleasePoolPush();
        Box::from_raw(p as *mut F)();
        makepad_objc_sys::runtime::objc_autoreleasePoolPop(pool);
    }
    unsafe { dispatch_async_f(queue, Box::into_raw(Box::new(f)).cast(), invoke::<F>) };
}

fn content(done: impl FnOnce(Result<RcObjcId, String>) + Send + 'static) {
    unsafe {
        // Only the explicit permission API may bring up the macOS permission sheet.
        if !CGPreflightScreenCaptureAccess() {
            return done(Err(error_text(PERMISSION).into()));
        }
        load_screen_capture_kit();
        let Some(class) = Class::get("SCShareableContent") else {
            return done(Err(error_text(UNAVAILABLE).into()));
        };
        let pending = Mutex::new(Some(done));
        let reply = objc_block!(move |content: ObjcId, error: ObjcId| {
            if let Some(done) = lock(&pending).take() {
                let result = if error == nil { retained(content) } else { None };
                done(result.ok_or_else(|| description(error, "no shareable content")));
            }
        });
        let () = msg_send![class, getShareableContentExcludingDesktopWindows: YES onScreenWindowsOnly: YES completionHandler: &reply];
    }
}

#[derive(Clone, Copy)]
struct Geometry {
    bounds: [f64; 4],
    scale: f64,
}

relax_api::option_layouts! {
    [f64; 4],
    Geometry,
}

unsafe fn display_geometry(display: ObjcId) -> Geometry {
    let id: u32 = msg_send![display, displayID];
    let bounds = coordinates(msg_send![display, frame]);
    // SCDisplay.width is in points. The active mode also works for scaled Retina modes.
    let mode = CGDisplayCopyDisplayMode(id);
    let scale = if mode.is_null() {
        1.
    } else {
        let pixels = CGDisplayModeGetPixelWidth(mode);
        let width = CGDisplayModeGetWidth(mode);
        CGDisplayModeRelease(mode);
        if width == 0 || pixels == 0 {
            1.
        } else {
            pixels as f64 / width as f64
        }
    };
    Geometry { bounds, scale }
}

fn overlap([x, y, w, h]: [f64; 4], [a, b, aw, ah]: [f64; 4]) -> f64 {
    ((x + w).min(a + aw) - x.max(a)).max(0.) * ((y + h).min(b + ah) - y.max(b)).max(0.)
}

/// The same rules select picker rows and resolve a window for streaming.
fn window_visible(layer: isize, on_screen: bool, bounds: [f64; 4], pid: u32) -> bool {
    layer == 0 && pid != 0 && on_screen && bounds[2] >= 40. && bounds[3] >= 30.
}
fn self_window(pid: u32) -> bool {
    pid == std::process::id()
}
fn exclude_window(exclude_self: bool, pid: u32) -> bool {
    exclude_self && self_window(pid)
}

struct Thumbnail {
    size: [u32; 2],
    rgba: Vec<u8>,
}
struct Source {
    kind: u32,
    id: u64,
    display_id: u64,
    geom: Geometry,
    name: String,
    app: String,
    pid: u32,
    primary: bool,
    target: RcObjcId,
    thumbnail: Option<Thumbnail>,
}
impl Source {
    fn view(&self) -> SourceInfo {
        let (thumbnail_size, rgba) = self
            .thumbnail
            .as_ref()
            .map_or(([0; 2], &[][..]), |t| (t.size, t.rgba.as_slice()));
        let g = self.geom;
        SourceInfo {
            kind: self.kind,
            id: self.id,
            display_id: self.display_id,
            bounds: g.bounds,
            pixel_size: [
                (g.bounds[2] * g.scale).round() as u32,
                (g.bounds[3] * g.scale).round() as u32,
            ],
            scale: g.scale,
            primary: self.primary,
            pid: self.pid,
            on_screen: true,
            is_self: self_window(self.pid),
            name: self.name.as_bytes().into(),
            app: self.app.as_bytes().into(),
            thumbnail_size,
            rgba: rgba.into(),
        }
    }
}

unsafe fn sources(content: ObjcId) -> Vec<Source> {
    let displays: ObjcId = msg_send![content, displays];
    let mut rows = Vec::new();
    for (i, display) in objects(displays).enumerate() {
        let id: u32 = msg_send![display, displayID];
        rows.push(Source {
            kind: DISPLAY,
            id: id.into(),
            display_id: id.into(),
            geom: display_geometry(display),
            primary: id == CGMainDisplayID(),
            name: format!("Display {}", i + 1),
            app: String::new(),
            pid: 0,
            target: retained(display).unwrap(),
            thumbnail: None,
        });
    }
    let display_count = rows.len();
    let windows: ObjcId = msg_send![content, windows];
    for window in objects(windows) {
        let layer: isize = msg_send![window, windowLayer];
        let on_screen: BOOL = msg_send![window, isOnScreen];
        let bounds = coordinates(msg_send![window, frame]);
        let app: ObjcId = msg_send![window, owningApplication];
        let pid: i32 = msg_send![app, processID];
        if !window_visible(layer, on_screen != NO, bounds, pid.max(0) as u32) {
            continue;
        }
        let display = rows[..display_count]
            .iter()
            .max_by(|a, b| overlap(bounds, a.geom.bounds).total_cmp(&overlap(bounds, b.geom.bounds)));
        let id: u32 = msg_send![window, windowID];
        rows.push(Source {
            kind: WINDOW,
            id: id.into(),
            display_id: display.map_or(0, |d| d.id),
            geom: Geometry {
                bounds,
                scale: display.map_or(1., |d| d.geom.scale),
            },
            primary: false,
            name: string(msg_send![window, title]),
            app: string(msg_send![app, applicationName]),
            pid: pid as u32,
            target: retained(window).unwrap(),
            thumbnail: None,
        });
    }
    rows
}

unsafe fn filter(source: &Source, content: ObjcId, exclude_self: bool) -> Result<RcObjcId, String> {
    let alloc: ObjcId = msg_send![class!(SCContentFilter), alloc];
    let target = source.target.as_id();
    if source.kind == WINDOW {
        return owned(msg_send![alloc, initWithDesktopIndependentWindow: target]);
    }
    let excluded: ObjcId = msg_send![class!(NSMutableArray), array];
    if exclude_self {
        let windows: ObjcId = msg_send![content, windows];
        for window in objects(windows) {
            let app: ObjcId = msg_send![window, owningApplication];
            let pid: i32 = msg_send![app, processID];
            if exclude_window(exclude_self, pid as u32) {
                let () = msg_send![excluded, addObject: window];
            }
        }
    }
    owned(msg_send![alloc, initWithDisplay: target excludingWindows: excluded])
}

struct Listing {
    rows: Vec<Source>,
    request: u64,
    scope: Scope,
    done: SourcesFn,
}
impl Listing {
    fn finish(self, error: &str) {
        let rows: Vec<_> = self.rows.iter().map(Source::view).collect();
        self.scope.call(|| {
            (self.done)(
                self.request,
                rows.as_ptr(),
                rows.len(),
                false,
                error.as_bytes().into(),
            )
        });
    }

    /// Keep a single screenshot in flight. Its completion continues the list
    /// on a worker even if the OS calls its completion on the main queue.
    unsafe fn thumbnails(self, mut i: usize) {
        let Some(manager) = Class::get("SCScreenshotManager") else {
            return self.finish("");
        };
        while i < self.rows.len() {
            let source = &self.rows[i];
            let Ok(filter) = filter(source, nil, false) else {
                i += 1;
                continue;
            };
            let Ok(config) = owned(msg_send![class!(SCStreamConfiguration), new]) else {
                i += 1;
                continue;
            };
            let bounds = source.geom.bounds;
            let ratio = (320. / bounds[2]).min(180. / bounds[3]).min(source.geom.scale);
            let config = config.as_id();
            let () = msg_send![config, setWidth: ((bounds[2]*ratio).round().clamp(1., 320.) as usize)];
            let () = msg_send![config, setHeight: ((bounds[3]*ratio).round().clamp(1., 180.) as usize)];
            let () = msg_send![config, setPixelFormat: BGRA];
            let () = msg_send![config, setShowsCursor: NO];
            let pending = Mutex::new(Some(self));
            let reply = objc_block!(move |sample: CMSampleBufferRef, error: ObjcId| {
                let Some(mut list) = lock(&pending).take() else {
                    return;
                };
                let pixel = if error == nil && !sample.is_null() {
                    NonNull::new(CMSampleBufferGetImageBuffer(sample))
                        .map(|p| Pixel(CVPixelBufferRetain(p.as_ptr())))
                } else {
                    None
                };
                enqueue(dispatch_get_global_queue(0, 0), move || {
                    list.rows[i].thumbnail = pixel.and_then(|p| thumbnail(p.0));
                    list.thumbnails(i + 1);
                });
            });
            let () = msg_send![manager, captureSampleBufferWithFilter: filter.as_id() configuration: config completionHandler: &reply];
            return;
        }
        self.finish("");
    }
}

struct Pixel(CVPixelBufferRef);
// The +1 buffer crosses queues; CoreVideo serializes its read lock.
unsafe impl Send for Pixel {}
impl Drop for Pixel {
    fn drop(&mut self) {
        unsafe { CVPixelBufferRelease(self.0) };
    }
}

unsafe fn thumbnail(pixel: CVPixelBufferRef) -> Option<Thumbnail> {
    let (w, h) = (CVPixelBufferGetWidth(pixel), CVPixelBufferGetHeight(pixel));
    if w == 0
        || h == 0
        || w > 320
        || h > 180
        || CVPixelBufferGetPixelFormatType(pixel) != BGRA
        || CVPixelBufferLockBaseAddress(pixel, 1) != 0
    {
        return None;
    }
    let base = CVPixelBufferGetBaseAddress(pixel).cast::<u8>();
    let stride = CVPixelBufferGetBytesPerRow(pixel);
    let image = (!base.is_null() && stride >= w * 4).then(|| {
        let mut rgba = Vec::with_capacity(w * h * 4);
        for y in 0..h {
            for p in std::slice::from_raw_parts(base.add(y * stride), w * 4).chunks_exact(4) {
                rgba.extend_from_slice(&[p[2], p[1], p[0], p[3]]);
            }
        }
        Thumbnail {
            size: [w as u32, h as u32],
            rgba,
        }
    });
    CVPixelBufferUnlockBaseAddress(pixel, 1);
    image
}

pub(super) fn list_sources(request: u64, thumbnails: bool, done: SourcesFn) {
    let mut listing = Listing {
        rows: Vec::new(),
        request,
        scope: Scope::here(),
        done,
    };
    unsafe {
        enqueue(dispatch_get_global_queue(0, 0), move || {
            content(move |result| {
                enqueue(dispatch_get_global_queue(0, 0), move || match result {
                    Err(error) => listing.finish(&error),
                    Ok(content) => {
                        listing.rows = sources(content.as_id());
                        if thumbnails {
                            listing.thumbnails(0);
                        } else {
                            listing.finish("");
                        }
                    }
                });
            })
        });
    }
}

fn scaled_size([w, h]: [u32; 2], max_width: u32, max_height: u32) -> Option<[u32; 2]> {
    if w == 0 || h == 0 {
        return None;
    }
    let factor = (max_width as f64 / w as f64)
        .min(max_height as f64 / h as f64)
        .min(1.);
    let size = [
        (w as f64 * factor).round() as u32 & !1,
        (h as f64 * factor).round() as u32 & !1,
    ];
    (size[0] >= 16 && size[1] >= 16).then_some(size)
}

fn layout(
    geom: Geometry,
    crop: Option<[f64; 4]>,
    opts: Options,
) -> Result<(Option<[f64; 4]>, [u32; 2]), u32> {
    let (source_rect, pixels) = if let Some(rect) = crop {
        let (r, px) = clamp_capture_region(geom.bounds, geom.scale, rect).ok_or(INVALID_SIZE)?;
        (Some(r), px)
    } else {
        (
            None,
            [
                (geom.bounds[2] * geom.scale).round() as u32,
                (geom.bounds[3] * geom.scale).round() as u32,
            ],
        )
    };
    Ok((
        source_rect,
        scaled_size(pixels, opts.max_width, opts.max_height).ok_or(INVALID_SIZE)?,
    ))
}

unsafe fn configuration(geom: Geometry, crop: Option<[f64; 4]>, opts: Options) -> Result<RcObjcId, String> {
    let (source_rect, [w, h]) = layout(geom, crop, opts).map_err(error_text)?;
    let config = owned(msg_send![class!(SCStreamConfiguration), new])?;
    let obj = config.as_id();
    let () = msg_send![obj, setWidth: w as usize];
    let () = msg_send![obj, setHeight: h as usize];
    if let Some(rect) = source_rect {
        let () = msg_send![obj, setSourceRect: ns_rect(rect)];
    }
    let interval = CMTime {
        value: 1,
        timescale: opts.max_fps.clamp(1, 60) as i32,
        flags: kCMTimeFlags_Valid,
        epoch: 0,
    };
    let () = msg_send![obj, setMinimumFrameInterval: interval];
    let () = msg_send![obj, setPixelFormat: BGRA];
    let () = msg_send![obj, setShowsCursor: if opts.show_cursor { YES } else { NO }];
    let has_audio: BOOL = msg_send![obj, respondsToSelector: sel!(setExcludesCurrentProcessAudio:)];
    if has_audio != NO {
        let () = msg_send![obj, setCapturesAudio: if opts.capture_audio { YES } else { NO }];
        let () = msg_send![obj, setExcludesCurrentProcessAudio: YES];
        let () = msg_send![obj, setSampleRate: 48000isize];
        let () = msg_send![obj, setChannelCount: 2isize];
    } else if opts.capture_audio {
        return Err("system audio capture requires macOS 13 or later".into());
    }
    Ok(config)
}

struct Callback {
    scope: Scope,
    ctx: usize,
    update: UpdateFn,
    discard: DiscardFn,
    cancelled: AtomicBool,
}
impl Drop for Callback {
    fn drop(&mut self) {
        self.scope.call(|| (self.discard)(self.ctx));
    }
}
impl Callback {
    fn send(&self, kind: u32, data: *const u8, len: usize, a: u32, b: u32, time: u64) {
        self.scope.call(|| {
            if !self.cancelled.load(Ordering::Acquire) {
                (self.update)(self.ctx, kind, data, len, a, b, time);
            }
        });
    }
}

struct Queue(ObjcId);
// dispatch_async_f accepts submissions from any thread and retains queued jobs.
unsafe impl Send for Queue {}
unsafe impl Sync for Queue {}
impl Drop for Queue {
    fn drop(&mut self) {
        unsafe { dispatch_release(self.0) };
    }
}

struct Objects {
    stream: RcObjcId,
    _delegate: RcObjcId,
}
#[derive(Default)]
struct StreamState {
    objects: Option<Objects>,
    starting: bool,
    updating: bool,
    applied: Option<[f64; 4]>,
}

struct Request {
    sink: Option<Arc<Callback>>,
    geometry: Option<Geometry>,
    crop: Option<[f64; 4]>,
}
struct Capture {
    session: u32,
    id: u64,
    opts: Options,
    queue: Queue,
    // UI and worker share only this short-lived lock. Never call the sink or SCK under it.
    request: Mutex<Request>,
    // Only the serial capture queue drives the stream and its transitions.
    stream: Mutex<StreamState>,
}

static CAPTURES: Mutex<Vec<Arc<Capture>>> = Mutex::new(Vec::new());

impl Capture {
    fn schedule(self: &Arc<Self>, job: impl FnOnce(Arc<Self>) + Send + 'static) {
        let this = self.clone();
        enqueue(self.queue.0, move || job(this));
    }

    fn active(&self) -> bool {
        lock(&self.request).sink.is_some()
    }

    // Only entered on the stream queue. An already admitted sink holds its own
    // Arc until return; a reentrant stop cannot wait on itself.
    fn finish(self: &Arc<Self>, error: String) {
        let sink = lock(&self.request).sink.clone();
        if let Some(sink) = sink {
            sink.send(ENDED, error.as_ptr(), error.len(), 0, 0, 0);
        }
        let detached = lock(&self.request).sink.take();
        drop(detached);
        self.close_stream();
        lock(&CAPTURES).retain(|c| !Arc::ptr_eq(c, self));
    }

    fn close_stream(&self) {
        let mut state = lock(&self.stream);
        // SCK cannot stop a stream still starting. Its completion retries the close.
        if state.starting {
            return;
        }
        let objects = state.objects.take();
        drop(state);
        if let Some(objects) = objects {
            unsafe {
                let stream = objects.stream.as_id();
                let reply = objc_block!(move |_error: ObjcId| {
                    // Both the stream and its weak delegate live through asynchronous stop.
                    let _keep = &objects;
                });
                let () = msg_send![stream, stopCaptureWithCompletionHandler: &reply];
            }
        }
    }

    fn cancel(self: Arc<Self>) {
        let sink = lock(&self.request).sink.take();
        if let Some(sink) = &sink {
            sink.cancelled.store(true, Ordering::Release);
        }
        self.schedule(move |c| {
            c.close_stream();
            drop(sink);
        });
    }

    unsafe fn open(self: &Arc<Self>, content: ObjcId) -> Result<(), String> {
        if !self.active() {
            return Ok(());
        }
        let kind = if self.opts.kind == REGION {
            DISPLAY
        } else {
            self.opts.kind
        };
        let rows = sources(content);
        let source = rows
            .iter()
            .find(|row| row.kind == kind && row.id == self.opts.source_id)
            .ok_or("the selected desktop source is no longer available")?;
        if kind == WINDOW && exclude_window(self.opts.exclude_self, source.pid) {
            return Err("the selected window belongs to the excluded process".into());
        }
        let crop = {
            let mut request = lock(&self.request);
            request.geometry = Some(source.geom);
            request.crop
        };
        let config = configuration(source.geom, crop, self.opts)?;
        let filter = filter(source, content, self.opts.exclude_self)?;
        let delegate = owned(msg_send![delegate_class(), new])?;
        let ptr = Box::into_raw(Box::new(Arc::downgrade(self))).cast::<c_void>();
        (*delegate.as_id()).set_ivar("capture", ptr);
        let alloc: ObjcId = msg_send![class!(SCStream), alloc];
        let stream = owned(
            msg_send![alloc, initWithFilter: filter.as_id() configuration: config.as_id() delegate: delegate.as_id()],
        )?;
        let obj = stream.as_id();
        for ty in 0..=isize::from(self.opts.capture_audio) {
            let mut error: ObjcId = nil;
            let ok: BOOL = msg_send![obj, addStreamOutput: delegate.as_id() type: ty sampleHandlerQueue: self.queue.0 error: &mut error];
            if ok == NO {
                return Err(description(error, "could not add stream output"));
            }
        }
        {
            let mut state = lock(&self.stream);
            state.objects = Some(Objects {
                stream,
                _delegate: delegate,
            });
            state.applied = crop;
            if !self.active() {
                state.objects.take();
                return Ok(());
            }
            state.starting = true;
        }
        let capture = self.clone();
        let reply = objc_block!(move |error: ObjcId| {
            let error = (error != nil).then(|| description(error, "could not start capture"));
            capture.schedule(move |c| {
                let mut state = lock(&c.stream);
                state.starting = false;
                if error.is_some() {
                    state.objects.take();
                }
                drop(state);
                if let Some(error) = error {
                    c.finish(error);
                } else if c.active() {
                    c.apply_crop();
                } else {
                    c.close_stream();
                }
            });
        });
        let () = msg_send![obj, startCaptureWithCompletionHandler: &reply];
        Ok(())
    }

    /// Coalesce drags while one SCK update is outstanding. Its completion
    /// applies the newest requested crop, including changes made during start.
    fn apply_crop(self: &Arc<Self>) {
        let request = lock(&self.request);
        if request.sink.is_none() {
            return;
        }
        let (Some(geom), crop) = (request.geometry, request.crop) else {
            return;
        };
        drop(request);
        let mut state = lock(&self.stream);
        if state.starting || state.updating || state.applied == crop {
            return;
        }
        let Some(stream) = state.objects.as_ref().map(|o| o.stream.clone()) else {
            return;
        };
        state.updating = true;
        drop(state);
        unsafe {
            let config = match configuration(geom, crop, self.opts) {
                Ok(c) => c,
                Err(e) => return self.finish(e),
            };
            let capture = self.clone();
            let reply = objc_block!(move |error: ObjcId| {
                let why = (error != nil).then(|| description(error, "could not update crop"));
                capture.schedule(move |c| {
                    let mut state = lock(&c.stream);
                    state.updating = false;
                    state.applied = crop;
                    drop(state);
                    if let Some(why) = why {
                        c.finish(why);
                    } else {
                        c.apply_crop();
                    }
                });
            });
            let () = msg_send![stream.as_id(), updateConfiguration: config.as_id() completionHandler: &reply];
        }
    }
}

pub(super) fn start_capture(
    session: u32,
    id: u64,
    opts: Options,
    ctx: usize,
    update: UpdateFn,
    discard: DiscardFn,
) -> u32 {
    let sink = Arc::new(Callback {
        scope: Scope::here(),
        ctx,
        update,
        discard,
        cancelled: AtomicBool::new(false),
    });
    if !matches!(opts.kind, DISPLAY | WINDOW | REGION) {
        return PICKER_UNAVAILABLE;
    }
    if opts.max_width < 16 || opts.max_height < 16 {
        return INVALID_SIZE;
    }
    let queue = unsafe { dispatch_queue_create(c"makepad.desktop-capture".as_ptr().cast(), nil) };
    if queue == nil {
        return UNAVAILABLE;
    }
    let capture = Arc::new(Capture {
        id,
        session,
        opts,
        queue: Queue(queue),
        request: Mutex::new(Request {
            sink: Some(sink),
            geometry: None,
            crop: (opts.kind == REGION).then_some(opts.rect),
        }),
        stream: Mutex::new(StreamState::default()),
    });
    {
        let mut captures = lock(&CAPTURES);
        if captures.iter().any(|c| c.id == id) {
            return CLOSED;
        }
        captures.push(capture.clone());
    }
    capture.schedule(|c| {
        if !c.active() {
            return;
        }
        content(move |result| {
            c.schedule(move |c| {
                if let Err(why) = result.and_then(|rows| unsafe { c.open(rows.as_id()) }) {
                    c.finish(why);
                }
            })
        });
    });
    OK
}

pub(super) fn update_region(id: u64, display: u64, rect: [f64; 4]) -> u32 {
    let Some(c) = lock(&CAPTURES).iter().find(|c| c.id == id).cloned() else {
        return CLOSED;
    };
    if c.opts.kind == WINDOW || c.opts.source_id != display {
        return WRONG_DISPLAY;
    }
    let mut request = lock(&c.request);
    if request.sink.is_none() {
        return CLOSED;
    }
    if !rect.iter().all(|n| n.is_finite()) || rect[2] <= 0. || rect[3] <= 0. {
        return INVALID_SIZE;
    }
    if let Some(geometry) = request.geometry {
        if layout(geometry, Some(rect), c.opts).is_err() {
            return INVALID_SIZE;
        }
    }
    request.crop = Some(rect);
    drop(request);
    c.schedule(|c| c.apply_crop());
    OK
}

pub(super) fn stop_capture(id: u64) {
    let capture = {
        let mut captures = lock(&CAPTURES);
        captures
            .iter()
            .position(|c| c.id == id)
            .map(|pos| captures.swap_remove(pos))
    };
    if let Some(c) = capture {
        c.cancel();
    }
}

pub(crate) fn session_closed(session: u32) {
    let mut captures = lock(&CAPTURES);
    let mut closed = Vec::new();
    captures.retain(|c| {
        if c.session != session {
            return true;
        }
        closed.push(c.clone());
        false
    });
    drop(captures);
    for c in closed {
        c.cancel();
    }
}

pub(crate) fn end_run() {
    let captures = std::mem::take(&mut *lock(&CAPTURES));
    for c in captures {
        c.cancel();
    }
}

unsafe fn capture(this: &Object) -> Option<Arc<Capture>> {
    let ptr: *mut c_void = *this.get_ivar("capture");
    ptr.cast::<Weak<Capture>>().as_ref()?.upgrade()
}

fn delegate_class() -> &'static Class {
    // Serialization is only needed when the runtime registers the class. The
    // runtime owns it across JIT restarts; it can be looked up by name again.
    let _registration = lock(&CAPTURES);
    const NAME: &str = "MakepadDesktopCaptureOutput";
    if let Some(class) = Class::get(NAME) {
        return class;
    }
    extern "C" fn output(this: &Object, _: Sel, _: ObjcId, sample: CMSampleBufferRef, kind: isize) {
        unsafe {
            let Some(c) = capture(this) else { return };
            let sink = lock(&c.request).sink.clone();
            let Some(sink) = sink else { return };
            if sample.is_null() || CMSampleBufferDataIsReady(sample) == NO {
                return;
            }
            match kind {
                0 => video(&sink, sample),
                1 => audio(&sink, sample),
                _ => {}
            }
        }
    }
    extern "C" fn ended(this: &Object, _: Sel, _: ObjcId, error: ObjcId) {
        unsafe {
            if let Some(c) = capture(this) {
                let why = description(error, "desktop capture ended");
                c.schedule(move |c| {
                    let mut state = lock(&c.stream);
                    state.objects.take();
                    drop(state);
                    c.finish(why);
                });
            }
        }
    }
    extern "C" fn dealloc(this: &mut Object, _: Sel) {
        unsafe {
            let p: *mut c_void = *this.get_ivar("capture");
            if !p.is_null() {
                drop(Box::from_raw(p.cast::<Weak<Capture>>()));
            }
            let () = msg_send![super(this, class!(NSObject)), dealloc];
        }
    }
    let mut decl = ClassDecl::new(NAME, class!(NSObject)).unwrap();
    decl.add_ivar::<*mut c_void>("capture");
    for name in ["SCStreamOutput", "SCStreamDelegate"] {
        if let Some(protocol) = Protocol::get(name) {
            decl.add_protocol(protocol);
        }
    }
    unsafe {
        decl.add_method(
            sel!(stream:didOutputSampleBuffer:ofType:),
            output as extern "C" fn(&Object, Sel, ObjcId, CMSampleBufferRef, isize),
        );
        decl.add_method(
            sel!(stream:didStopWithError:),
            ended as extern "C" fn(&Object, Sel, ObjcId, ObjcId),
        );
        decl.add_method(sel!(dealloc), dealloc as extern "C" fn(&mut Object, Sel));
    }
    decl.register()
}

unsafe fn video(sink: &Callback, sample: CMSampleBufferRef) {
    let attachments = CMSampleBufferGetSampleAttachmentsArray(sample, 0);
    if attachments.is_null() || CFArrayGetCount(attachments) == 0 {
        return;
    }
    let info = CFArrayGetValueAtIndex(attachments, 0) as CFDictionaryRef;
    if info.is_null() {
        return;
    }
    let status = CFDictionaryGetValue(info, sc_stream_frame_info_status().cast()) as ObjcId;
    if status == nil {
        return;
    }
    let status: isize = msg_send![status, integerValue];
    if status != 0 {
        return;
    } // idle/blank/suspended frames do not carry a complete image
    let image = CMSampleBufferGetImageBuffer(sample);
    if image.is_null() || CVPixelBufferGetPixelFormatType(image) != BGRA {
        return;
    }
    let width = CVPixelBufferGetWidth(image) as u32;
    let height = CVPixelBufferGetHeight(image) as u32;
    let pts = CMSampleBufferGetPresentationTimeStamp(sample);
    let time_ns = if pts.timescale > 0 && pts.value >= 0 {
        (pts.value as u128 * 1_000_000_000 / pts.timescale as u128) as u64
    } else {
        return;
    };
    // The sample owns the buffer through this call. The receiving surface takes its own retain.
    sink.send(FRAME, image.cast(), 0, width, height, time_ns);
}

unsafe fn audio(sink: &Callback, sample: CMSampleBufferRef) {
    let format = CMSampleBufferGetFormatDescription(sample);
    if format.is_null() {
        return;
    }
    let Some(asbd) = CMAudioFormatDescriptionGetStreamBasicDescription(format).as_ref() else {
        return;
    };
    let channels = asbd.mChannelsPerFrame as usize;
    if !(1..=MAX_AUDIO_BUFFERS).contains(&channels)
        || asbd.mBitsPerChannel != 32
        || asbd.mFormatFlags & 1 == 0
    {
        return;
    }
    let frames = CMSampleBufferGetNumSamples(sample);
    if frames <= 0 {
        return;
    }
    // Configured for stereo. CoreMedia describes the actual layout and retains
    // all data pointers in block until the scoped callback returns.
    let mut list: AudioBufferList = std::mem::zeroed();
    let mut block = std::ptr::null_mut();
    let status = CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
        sample,
        std::ptr::null_mut(),
        &mut list,
        std::mem::size_of::<AudioBufferList>(),
        std::ptr::null(),
        std::ptr::null(),
        1,
        &mut block,
    );
    if status == 0 {
        let n = list.mNumberBuffers as usize;
        let rate = asbd.mSampleRate.round() as u32;
        let frames = frames as usize;
        if asbd.mFormatFlags & 32 != 0 && n == channels {
            let mut planes = [std::ptr::null::<f32>(); MAX_AUDIO_BUFFERS];
            let mut valid = true;
            for (p, buf) in planes[..n].iter_mut().zip(&list.mBuffers) {
                valid &= !buf.mData.is_null()
                    && buf.mNumberChannels == 1
                    && buf.mDataByteSize as usize / 4 >= frames;
                *p = buf.mData.cast();
            }
            if valid {
                sink.send(
                    PLANAR_AUDIO,
                    planes.as_ptr().cast(),
                    frames,
                    rate,
                    channels as u32,
                    0,
                );
            }
        } else if n == 1 {
            let buf = list.mBuffers[0];
            if let Some(samples) = frames.checked_mul(channels) {
                if !buf.mData.is_null()
                    && buf.mNumberChannels as usize == channels
                    && buf.mDataByteSize as usize / 4 >= samples
                {
                    sink.send(AUDIO, buf.mData.cast(), samples, rate, channels as u32, 0);
                }
            }
        }
    }
    if !block.is_null() {
        CFRelease(block.cast());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn apple_desktop_capture_window_filter_and_config_sizing() {
        let bounds = [-1400., 80., 1400., 900.];
        assert!(window_visible(0, true, [0., 0., 40., 30.], 7));
        assert!(!window_visible(1, true, bounds, 7));
        assert!(!window_visible(0, false, bounds, 7));
        assert!(!window_visible(0, true, [0., 0., 39., 60.], 7));
        assert!(!window_visible(0, true, [0., 0., 60., 29.], 7));
        assert!(!window_visible(0, true, bounds, 0));
        assert!(self_window(std::process::id()));
        assert!(!self_window(0));
        assert!(exclude_window(true, std::process::id()));
        assert!(!exclude_window(false, std::process::id()));
        assert!(!exclude_window(true, 0));
        let geom = Geometry { bounds, scale: 2. };
        let opts = Options {
            kind: REGION,
            source_id: 7,
            rect: [0.; 4],
            max_fps: 30,
            max_width: 801,
            max_height: 541,
            show_cursor: true,
            capture_audio: false,
            exclude_self: true,
        };
        let (crop, pixels) = layout(geom, Some([-20., 100., 1020., 500.]), opts).unwrap();
        assert_eq!(coordinates(ns_rect(crop.unwrap())), [0., 100., 1000., 500.]);
        assert_eq!(pixels, [800, 400], "width-limited Retina crop");
        assert_eq!(
            layout(
                geom,
                None,
                Options {
                    max_width: 3000,
                    ..opts
                }
            )
            .unwrap(),
            (None, [842, 540])
        );
        assert!(layout(geom, Some([1398., 0., 40., 80.]), opts).is_err());
        // The real configuration can be inspected without enumerating or recording a screen.
        load_screen_capture_kit();
        unsafe {
            let config = configuration(geom, crop, opts).unwrap();
            let obj = config.as_id();
            let actual: NSRect = msg_send![obj, sourceRect];
            let width: usize = msg_send![obj, width];
            let height: usize = msg_send![obj, height];
            let format: u32 = msg_send![obj, pixelFormat];
            let interval: CMTime = msg_send![obj, minimumFrameInterval];
            assert_eq!(coordinates(actual), crop.unwrap());
            assert_eq!([width, height], [800, 400]);
            assert_eq!(format, BGRA);
            assert_eq!((interval.value, interval.timescale), (1, 30));
            let has_audio: BOOL = msg_send![obj, respondsToSelector: sel!(excludesCurrentProcessAudio)];
            if has_audio != NO {
                let audio = configuration(
                    geom,
                    None,
                    Options {
                        capture_audio: true,
                        ..opts
                    },
                )
                .unwrap();
                let enabled: BOOL = msg_send![audio.as_id(), capturesAudio];
                let excludes_self: BOOL = msg_send![audio.as_id(), excludesCurrentProcessAudio];
                assert_ne!(enabled, NO);
                assert_ne!(excludes_self, NO, "capturing the call output would echo");
            }
        }
    }
}
