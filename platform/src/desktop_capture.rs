//! OS displays, windows and display-local crops. Enumeration posts a
//! `DesktopSourcesEvent` as a bare action. The stream sink runs on a worker.
use crate::{dvec2, Cx, LiveId, Rect};
#[cfg(not(target_arch = "wasm32"))]
use makepad_hal::desktop_capture as hal;
#[cfg(target_arch = "wasm32")]
#[path = "../hal/src/desktop_capture/mod.rs"]
mod hal;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DesktopThumbnail {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}
#[derive(Clone, Debug, PartialEq)]
pub struct DesktopDisplay {
    pub id: u64,
    pub name: String,
    pub bounds: Rect,
    pub pixel_size: (u32, u32),
    pub scale: f64,
    pub is_primary: bool,
    pub thumbnail: Option<DesktopThumbnail>,
}
#[derive(Clone, Debug, PartialEq)]
pub struct DesktopWindow {
    pub id: u64,
    pub title: String,
    pub app_name: String,
    pub pid: u32,
    pub display_id: u64,
    pub bounds: Rect,
    pub on_screen: bool,
    pub is_self: bool,
    pub thumbnail: Option<DesktopThumbnail>,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DesktopSource {
    Display(u64),
    Window(u64),
    /// Logical points relative to this display's top-left corner.
    Region {
        display_id: u64,
        rect: Rect,
    },
    SystemPicker,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DesktopCaptureOptions {
    pub source: DesktopSource,
    pub max_fps: u32,
    pub max_width: u32,
    pub max_height: u32,
    pub show_cursor: bool,
    pub capture_audio: bool,
    pub exclude_self: bool,
}
#[derive(Clone, Debug, Default)]
pub struct DesktopSourcesEvent {
    pub request_id: u64,
    pub displays: Vec<DesktopDisplay>,
    pub windows: Vec<DesktopWindow>,
    pub requires_system_picker: bool,
    pub error: Option<String>,
}

pub enum DesktopCaptureUpdate {
    Frame {
        width: u32,
        height: u32,
        time_ns: u64,
        #[cfg(any(target_vendor = "apple", target_os = "windows", target_os = "linux"))]
        surface: Option<crate::screen_capture::ScreenCaptureSurface>,
        bgra: Option<Vec<u8>>,
    },
    AudioPcmF32 {
        sample_rate: u32,
        channels: u16,
        /// Interleaved in frame order.
        samples: Vec<f32>,
    },
    Ended {
        reason: String,
    },
}

fn coords(rect: Rect) -> [f64; 4] {
    [rect.pos.x, rect.pos.y, rect.size.x, rect.size.y]
}
fn rect([x, y, w, h]: [f64; 4]) -> Rect {
    Rect {
        pos: dvec2(x, y),
        size: dvec2(w, h),
    }
}

pub fn clamp_capture_region(display_bounds: Rect, scale: f64, crop: Rect) -> Option<(Rect, (u32, u32))> {
    hal::clamp_capture_region(coords(display_bounds), scale, coords(crop))
        .map(|(r, [w, h])| (rect(r), (w, h)))
}

unsafe fn borrowed<'a, T>(p: *const T, n: usize) -> &'a [T] {
    if n == 0 {
        &[]
    } else {
        std::slice::from_raw_parts(p, n)
    }
}

extern "C" fn sources(
    request_id: u64,
    rows: *const hal::SourceInfo,
    n: usize,
    requires_system_picker: bool,
    error: hal::Bytes,
) {
    // All views belong to the HAL until this call returns.
    let string = |s: hal::Bytes| String::from_utf8_lossy(unsafe { borrowed(s.ptr, s.len) }).into_owned();
    let mut event = DesktopSourcesEvent {
        request_id,
        requires_system_picker,
        error: (error.len != 0).then(|| string(error)),
        ..Default::default()
    };
    for row in unsafe { borrowed(rows, n) } {
        let bounds = rect(row.bounds);
        let thumbnail = (row.rgba.len != 0).then(|| DesktopThumbnail {
            width: row.thumbnail_size[0],
            height: row.thumbnail_size[1],
            rgba: unsafe { borrowed(row.rgba.ptr, row.rgba.len) }.to_vec(),
        });
        if row.kind == hal::DISPLAY {
            event.displays.push(DesktopDisplay {
                id: row.id,
                name: string(row.name),
                bounds,
                pixel_size: (row.pixel_size[0], row.pixel_size[1]),
                scale: row.scale,
                is_primary: row.primary,
                thumbnail,
            });
        } else {
            event.windows.push(DesktopWindow {
                id: row.id,
                title: string(row.name),
                app_name: string(row.app),
                pid: row.pid,
                display_id: row.display_id,
                bounds,
                on_screen: row.on_screen,
                is_self: row.is_self,
                thumbnail,
            });
        }
    }
    Cx::post_action(event);
}

pub(crate) fn list(thumbnails: bool) -> u64 {
    let request = LiveId::unique().0;
    hal::list_sources(request, thumbnails, sources);
    request
}

type Sink = Box<dyn FnMut(DesktopCaptureUpdate) + Send + 'static>;

extern "C" fn deliver(ctx: usize, kind: u32, data: *const u8, len: usize, a: u32, b: u32, time_ns: u64) {
    let update = match kind {
        hal::FRAME => {
            #[cfg(target_os = "macos")]
            let surface = unsafe {
                let buffer = makepad_apple_sys::CVPixelBufferRetain(data.cast_mut().cast());
                crate::screen_capture::ScreenCaptureSurface::from_retained_pixel_buffer(buffer, a, b, time_ns)
            };
            DesktopCaptureUpdate::Frame {
                width: a,
                height: b,
                time_ns,
                #[cfg(target_os = "macos")]
                surface: Some(surface),
                #[cfg(any(
                    all(target_vendor = "apple", not(target_os = "macos")),
                    windows,
                    target_os = "linux"
                ))]
                surface: None,
                #[cfg(target_os = "macos")]
                bgra: None,
                #[cfg(not(target_os = "macos"))]
                bgra: Some(unsafe { borrowed(data, len) }.to_vec()),
            }
        }
        hal::AUDIO => DesktopCaptureUpdate::AudioPcmF32 {
            sample_rate: a,
            channels: b as u16,
            samples: unsafe { borrowed(data.cast::<f32>(), len) }.to_vec(),
        },
        hal::PLANAR_AUDIO => {
            let planes = unsafe { borrowed(data.cast::<*const f32>(), b as usize) };
            let mut samples = Vec::with_capacity(len * planes.len());
            for frame in 0..len {
                samples.extend(planes.iter().map(|p| unsafe { *p.add(frame) }));
            }
            DesktopCaptureUpdate::AudioPcmF32 {
                sample_rate: a,
                channels: b as u16,
                samples,
            }
        }
        hal::ENDED => DesktopCaptureUpdate::Ended {
            reason: String::from_utf8_lossy(unsafe { borrowed(data, len) }).into_owned(),
        },
        _ => return,
    };
    // A stream admits callbacks serially; discard runs after the last admission.
    unsafe { (&mut *(ctx as *mut Sink))(update) };
}

extern "C" fn discard(ctx: usize) {
    drop(unsafe { Box::from_raw(ctx as *mut Sink) });
}

pub struct DesktopCaptureHandle(u64);

impl Drop for DesktopCaptureHandle {
    fn drop(&mut self) {
        hal::stop_capture(self.0);
    }
}

fn result(status: u32) -> Result<(), String> {
    if status == hal::OK {
        Ok(())
    } else {
        Err(hal::error_text(status).into())
    }
}

pub(crate) fn start(
    session: u32,
    opts: DesktopCaptureOptions,
    sink: Sink,
) -> Result<DesktopCaptureHandle, String> {
    let (kind, source_id, rect) = match opts.source {
        DesktopSource::Display(id) => (hal::DISPLAY, id, [0.; 4]),
        DesktopSource::Window(id) => (hal::WINDOW, id, [0.; 4]),
        DesktopSource::Region { display_id, rect } => (hal::REGION, display_id, coords(rect)),
        DesktopSource::SystemPicker => (hal::SYSTEM_PICKER, 0, [0.; 4]),
    };
    let id = LiveId::unique().0;
    let config = hal::Options {
        kind,
        source_id,
        rect,
        max_fps: opts.max_fps,
        max_width: opts.max_width,
        max_height: opts.max_height,
        show_cursor: opts.show_cursor,
        capture_audio: opts.capture_audio,
        exclude_self: opts.exclude_self,
    };
    result(hal::start_capture(
        session,
        id,
        &config,
        Box::into_raw(Box::new(sink)) as usize,
        deliver,
        discard,
    ))?;
    Ok(DesktopCaptureHandle(id))
}

pub(crate) fn update(handle: &DesktopCaptureHandle, id: u64, rect: Rect) -> Result<(), String> {
    result(hal::update_region(handle.0, id, &coords(rect)))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn clamp_capture_region_enforces_even_dims_and_display_bounds() {
        let bounds = rect([-800., 160., 800., 600.]);
        assert_eq!(
            clamp_capture_region(bounds, 1.5, rect([-8., 549., 109., 99.])),
            Some((rect([0., 549., 101., 51.]), (152, 76)))
        );
        assert_eq!(
            clamp_capture_region(bounds, 2., rect([792., 592., 20., 20.])),
            Some((rect([792., 592., 8., 8.]), (16, 16)))
        );
        for r in [
            [793., 5., 20., 20.],
            [-60., 0., 40., 20.],
            [0., f64::NAN, 80., 60.],
        ] {
            assert_eq!(clamp_capture_region(bounds, 2., rect(r)), None);
        }
    }
}
