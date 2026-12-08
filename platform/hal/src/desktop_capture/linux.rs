//! Capture connections belong to their worker. X11 and PipeWire entry points
//! are resolved at runtime so an installation can provide either desktop.
use super::{
    worker::{pack, Capture, Image, PixelFormat, Source},
    *,
};
use crate::backend::linux::media::module_loader::ModuleLoader;
use std::{
    ffi::{c_char, c_int, c_long, c_ulong, c_void, CStr},
    ptr, slice, thread,
    time::{Duration, Instant},
};

relax_api::option_layouts! { Attributes }

pub(super) fn system_picker() -> bool {
    use crate::wm_socket::{forced, Backend};
    let forced = forced(
        std::env::args_os().filter_map(|s| s.into_string().ok()),
        std::env::var("MAKEPAD").ok().as_deref(),
    );
    std::env::var_os("WAYLAND_DISPLAY").is_some_and(|s| !s.is_empty())
        && forced.is_none_or(|f| f.backend != Backend::X11)
}

type Ptr = *mut c_void;
macro_rules! library {
    ($name:ident, $soname:literal, { $($symbol:ident: ($($arg:ty),*) -> $ret:ty),* $(,)? }) => {
        #[allow(non_snake_case)]
        struct $name { _module: ModuleLoader, $($symbol: unsafe extern "C" fn($($arg),*) -> $ret,)* }
        impl $name {
            fn load() -> Result<Self,String> {
                let module = ModuleLoader::load($soname).map_err(|_| concat!($soname," unavailable"))?;
                Ok(Self { $($symbol: module.get_symbol(stringify!($symbol)).map_err(|_| concat!(stringify!($symbol)," unavailable"))?,)* _module: module })
            }
        }
    };
}

type Xid = c_ulong;
#[repr(C)]
struct Attributes {
    x: c_int,
    y: c_int,
    width: c_int,
    height: c_int,
    border: c_int,
    depth: c_int,
    visual: Ptr,
    root: Xid,
    class: c_int,
    bit_gravity: c_int,
    win_gravity: c_int,
    backing_store: c_int,
    planes: c_ulong,
    pixel: c_ulong,
    save_under: c_int,
    colormap: Xid,
    map_installed: c_int,
    map_state: c_int,
    all_events: c_long,
    events: c_long,
    no_propagate: c_long,
    override_redirect: c_int,
    screen: Ptr,
}
#[repr(C)]
struct Monitor {
    name: Xid,
    primary: c_int,
    automatic: c_int,
    outputs: c_int,
    x: c_int,
    y: c_int,
    w: c_int,
    h: c_int,
    mm_w: c_int,
    mm_h: c_int,
    output_ids: *const Xid,
}
// Prefix of XImage through its TrueColor masks; Xlib owns and destroys it.
#[repr(C)]
struct XImage {
    w: c_int,
    h: c_int,
    xoffset: c_int,
    format: c_int,
    data: *mut u8,
    order: c_int,
    unit: c_int,
    bit_order: c_int,
    pad: c_int,
    depth: c_int,
    stride: c_int,
    bits: c_int,
    red: c_ulong,
    green: c_ulong,
    blue: c_ulong,
}
type WireError = unsafe extern "C" fn(Ptr, Ptr, Ptr) -> c_int;
library!(Xlib,"libX11.so.6", {
    XInitThreads: () -> c_int, XOpenDisplay: (*const c_char) -> Ptr, XCloseDisplay: (Ptr) -> c_int,
    XDefaultRootWindow: (Ptr) -> Xid, XFree: (Ptr) -> c_int, XInternAtom: (Ptr,*const c_char,c_int) -> Xid,
    XGetAtomName: (Ptr,Xid) -> *mut c_char,
    XSelectInput: (Ptr,Xid,c_long) -> c_int, XPending: (Ptr) -> c_int, XNextEvent: (Ptr,*mut c_long) -> c_int,
    XGetWindowProperty: (Ptr,Xid,Xid,c_long,c_long,c_int,Xid,*mut Xid,*mut c_int,*mut c_ulong,*mut c_ulong,*mut *mut u8) -> c_int,
    XGetWindowAttributes: (Ptr,Xid,*mut Attributes) -> c_int,
    XTranslateCoordinates: (Ptr,Xid,Xid,c_int,c_int,*mut c_int,*mut c_int,*mut Xid) -> c_int,
    XGetImage: (Ptr,Xid,c_int,c_int,u32,u32,c_ulong,c_int) -> *mut XImage, XDestroyImage: (*mut XImage) -> c_int,
    XGetPixel: (*mut XImage,c_int,c_int) -> c_ulong,
    XESetWireToError: (Ptr,c_int,Option<WireError>) -> Option<WireError>
});
library!(Randr,"libXrandr.so.2", {
    XRRQueryVersion: (Ptr,*mut c_int,*mut c_int) -> c_int, XRRSelectInput: (Ptr,Xid,c_int) -> (),
    XRRGetMonitors: (Ptr,Xid,c_int,*mut c_int) -> *mut Monitor, XRRFreeMonitors: (*mut Monitor) -> ()
});

// XFixesCursorImage prefix. Pixels are premultiplied ARGB values in native longs.
#[repr(C)]
struct CursorImage {
    x: i16,
    y: i16,
    w: u16,
    h: u16,
    hot_x: u16,
    hot_y: u16,
    serial: c_ulong,
    pixels: *const c_ulong,
}
library!(Xfixes,"libXfixes.so.3", {
    XFixesQueryExtension:(Ptr,*mut c_int,*mut c_int)->c_int, XFixesGetCursorImage:(Ptr)->*mut CursorImage
});
struct X11 {
    api: Xlib,
    randr: Option<Randr>,
    dpy: Ptr,
    root: Xid,
}
impl Drop for X11 {
    fn drop(&mut self) {
        unsafe {
            (self.api.XCloseDisplay)(self.dpy);
        }
    }
}
impl X11 {
    unsafe fn open() -> Result<Self, String> {
        if std::env::var_os("DISPLAY").is_none_or(|v| v.is_empty()) {
            return Err("no X11 display is available".into());
        }
        let api = Xlib::load()?;
        if (api.XInitThreads)() == 0 {
            return Err("X11 thread support unavailable".into());
        }
        let dpy = (api.XOpenDisplay)(ptr::null());
        if dpy.is_null() {
            return Err("could not connect to the X11 display".into());
        }
        // XSetErrorHandler is process-wide. Trap expected protocol races only
        // on this private connection before Xlib calls the application's handler.
        unsafe extern "C" fn ignore_race(_: Ptr, _: Ptr, _: Ptr) -> c_int {
            0
        }
        for error in [2, 3, 8, 9] {
            (api.XESetWireToError)(dpy, error, Some(ignore_race));
        }
        let root = (api.XDefaultRootWindow)(dpy);
        let randr = Randr::load().ok().filter(|r| {
            let (mut major, mut minor) = (0, 0);
            (r.XRRQueryVersion)(dpy, &mut major, &mut minor) != 0 && (major, minor) >= (1, 5)
        });
        Ok(Self {
            api,
            randr,
            dpy,
            root,
        })
    }
    unsafe fn watch_monitors(&self) {
        (self.api.XSelectInput)(self.dpy, self.root, 1 << 17); // StructureNotifyMask
        if let Some(rr) = &self.randr {
            (rr.XRRSelectInput)(self.dpy, self.root, 1 | 2 | 4 | 64);
        }
    }
    unsafe fn monitors_changed(&self) -> bool {
        let n = (self.api.XPending)(self.dpy);
        for _ in 0..n {
            let mut event = [0 as c_long; 24];
            (self.api.XNextEvent)(self.dpy, event.as_mut_ptr());
        }
        n > 0
    }
    unsafe fn cursor(
        &self,
        fixes: &Xfixes,
        frame: &mut Image,
        src: &Source,
        [x, y, w, h]: [u32; 4],
    ) {
        let p = (fixes.XFixesGetCursorImage)(self.dpy);
        let Some(cursor) = p.as_ref() else { return };
        if !cursor.pixels.is_null() && cursor.w != 0 && cursor.h != 0 {
            let left = cursor.x as i64 - cursor.hot_x as i64 - src.bounds[0] as i64 - x as i64;
            let top = cursor.y as i64 - cursor.hot_y as i64 - src.bounds[1] as i64 - y as i64;
            let [ow, oh] = frame.size;
            let edge = |v: i64, src: u32, out: u32| {
                (v.clamp(0, src as i64) as u64 * out as u64).div_ceil(src as u64) as usize
            };
            for dy in edge(top, h, oh)..edge(top + cursor.h as i64, h, oh) {
                let cy = (dy as u64 * h as u64 / oh as u64) as i64 - top;
                for dx in edge(left, w, ow)..edge(left + cursor.w as i64, w, ow) {
                    let cx = (dx as u64 * w as u64 / ow as u64) as i64 - left;
                    let argb = *cursor
                        .pixels
                        .add(cy as usize * cursor.w as usize + cx as usize)
                        as u32;
                    let at = (dy * ow as usize + dx) * 4;
                    for k in 0..3 {
                        let channel = (argb >> (k * 8)) & 255;
                        frame.bytes[at + k] = (channel
                            + (255 - (argb >> 24)) * frame.bytes[at + k] as u32 / 255)
                            .min(255) as u8;
                    }
                }
            }
        }
        (self.api.XFree)(p.cast());
    }
    unsafe fn attrs(&self, id: Xid) -> Option<Attributes> {
        let mut a = std::mem::MaybeUninit::uninit();
        ((self.api.XGetWindowAttributes)(self.dpy, id, a.as_mut_ptr()) != 0)
            .then(|| a.assume_init())
    }
    unsafe fn displays(&self) -> Vec<Source> {
        let mut rows = vec![];
        if let Some(rr) = &self.randr {
            let mut n = 0;
            let monitors = (rr.XRRGetMonitors)(self.dpy, self.root, 1, &mut n);
            if !monitors.is_null() {
                for m in slice::from_raw_parts(monitors, n.max(0) as usize) {
                    if m.w <= 0 || m.h <= 0 {
                        continue;
                    }
                    let name = (self.api.XGetAtomName)(self.dpy, m.name);
                    let label = if name.is_null() {
                        format!("Display {}", rows.len() + 1)
                    } else {
                        let s = CStr::from_ptr(name).to_string_lossy().into_owned();
                        (self.api.XFree)(name.cast());
                        s
                    };
                    rows.push(Source {
                        id: m.name as u64,
                        display_id: m.name as u64,
                        primary: m.primary != 0,
                        size: [m.w as u32, m.h as u32],
                        bounds: [m.x as f64, m.y as f64, m.w as f64, m.h as f64],
                        name: label,
                        scale: 1.,
                        ..Default::default()
                    });
                }
                (rr.XRRFreeMonitors)(monitors);
            }
        }
        if rows.is_empty() {
            if let Some(a) = self.attrs(self.root) {
                rows.push(Source {
                    id: self.root as u64,
                    display_id: self.root as u64,
                    name: "Screen".into(),
                    primary: true,
                    bounds: [0., 0., a.width as f64, a.height as f64],
                    size: [a.width as u32, a.height as u32],
                    scale: 1.,
                    ..Default::default()
                });
            }
        }
        rows
    }
    unsafe fn property<T: Copy>(&self, id: Xid, name: &CStr, format: c_int) -> Vec<T> {
        let atom = (self.api.XInternAtom)(self.dpy, name.as_ptr(), 1);
        if atom == 0 {
            return vec![];
        }
        let (mut ty, mut bits, mut count, mut after, mut data) = (0, 0, 0, 0, ptr::null_mut());
        let status = (self.api.XGetWindowProperty)(
            self.dpy,
            id,
            atom,
            0,
            i32::MAX as c_long,
            0,
            0,
            &mut ty,
            &mut bits,
            &mut count,
            &mut after,
            &mut data,
        );
        if data.is_null() {
            return vec![];
        }
        let values = if status == 0 && bits == format {
            slice::from_raw_parts(data.cast::<T>(), count as usize).to_vec()
        } else {
            vec![]
        };
        (self.api.XFree)(data.cast());
        values
    }
    unsafe fn window(&self, id: Xid, displays: &[Source]) -> Option<Source> {
        let a = self.attrs(id)?;
        if a.map_state != 2 || a.width < 32 || a.height < 32 {
            return None;
        }
        let (mut x, mut y, mut child) = (0, 0, 0);
        if (self.api.XTranslateCoordinates)(
            self.dpy, id, self.root, 0, 0, &mut x, &mut y, &mut child,
        ) == 0
        {
            return None;
        }
        let (x, y, w, h) = (x as f64, y as f64, a.width as f64, a.height as f64);
        let display = displays.iter().max_by(|a, b| {
            let overlap = |d: &Source| {
                let [l, t, dw, dh] = d.bounds;
                ((x + w).min(l + dw) - x.max(l)).max(0.) * ((y + h).min(t + dh) - y.max(t)).max(0.)
            };
            overlap(a).total_cmp(&overlap(b))
        });
        let mut title = self.property::<u8>(id, c"_NET_WM_NAME", 8);
        if title.is_empty() {
            title = self.property(id, c"WM_NAME", 8);
        }
        let class = self.property::<u8>(id, c"WM_CLASS", 8);
        Some(Source {
            kind: WINDOW,
            id: id as u64,
            display_id: display.map_or(0, |d| d.id),
            pid: self
                .property::<Xid>(id, c"_NET_WM_PID", 32)
                .first()
                .copied()
                .unwrap_or(0) as u32,
            name: String::from_utf8_lossy(&title)
                .trim_end_matches('\0')
                .into(),
            app: String::from_utf8_lossy(
                class
                    .split(|v| *v == 0)
                    .filter(|s| !s.is_empty())
                    .next_back()
                    .unwrap_or_default(),
            )
            .into(),
            bounds: [x, y, w, h],
            size: [a.width as u32, a.height as u32],
            scale: 1.,
            ..Default::default()
        })
    }

    unsafe fn image(
        &self,
        id: Xid,
        x: i32,
        y: i32,
        w: u32,
        h: u32,
        limits: [u32; 2],
        thumb: bool,
    ) -> Result<Image, String> {
        let raw = (self.api.XGetImage)(self.dpy, id, x, y, w, h, !0, 2);
        let image = raw
            .as_ref()
            .ok_or("the selected X11 source disappeared or is no longer viewable")?;
        let crop = [0, 0, w, h];
        let result = if image.bits == 32
            && image.order == 0
            && image.red == 0xff0000
            && image.green == 0xff00
            && image.blue == 0xff
            && image.stride > 0
            && !image.data.is_null()
        {
            let bytes = slice::from_raw_parts(image.data, image.stride as usize * h as usize);
            pack(
                bytes,
                image.stride as usize,
                crop,
                limits,
                PixelFormat::BGRX,
                thumb,
            )
        } else {
            // XGetPixel handles byte order and non-32-bit server visuals.
            let channel = |value: c_ulong, mask: c_ulong| {
                if mask == 0 {
                    0
                } else {
                    (((value & mask) >> mask.trailing_zeros()) as u64 * 255
                        / (mask >> mask.trailing_zeros()) as u64) as u8
                }
            };
            let mut bgra = Vec::with_capacity(w as usize * h as usize * 4);
            for j in 0..h {
                for i in 0..w {
                    let p = (self.api.XGetPixel)(raw, i as i32, j as i32);
                    bgra.extend_from_slice(&[
                        channel(p, image.blue),
                        channel(p, image.green),
                        channel(p, image.red),
                        255,
                    ]);
                }
            }
            pack(
                &bgra,
                w as usize * 4,
                crop,
                limits,
                PixelFormat::BGRX,
                thumb,
            )
        };
        (self.api.XDestroyImage)(raw);
        result
    }
    unsafe fn grab(
        &self,
        s: &Source,
        [x, y, w, h]: [u32; 4],
        limits: [u32; 2],
        thumb: bool,
    ) -> Result<Image, String> {
        let (id, ox, oy) = if s.kind == WINDOW {
            (s.id as Xid, 0, 0)
        } else {
            (self.root, s.bounds[0] as i32, s.bounds[1] as i32)
        };
        self.image(id, ox + x as i32, oy + y as i32, w, h, limits, thumb)
    }
}
pub(super) fn enumerate(thumbnails: bool) -> Result<Vec<Source>, String> {
    unsafe {
        let x = X11::open()?;
        let mut rows = x.displays();
        let windows: Vec<_> = x
            .property::<Xid>(x.root, c"_NET_CLIENT_LIST", 32)
            .into_iter()
            .filter_map(|id| x.window(id, &rows))
            .collect();
        rows.extend(windows);
        if thumbnails {
            for s in &mut rows {
                s.thumbnail = x
                    .grab(s, [0, 0, s.size[0], s.size[1]], [320, 180], true)
                    .unwrap_or_default();
            }
        }
        Ok(rows)
    }
}
pub(super) fn capture(c: &Capture) -> Result<(), String> {
    if system_picker() {
        return portal::capture(c);
    }
    unsafe {
        let x = X11::open()?;
        if c.opts.kind != WINDOW {
            x.watch_monitors();
        }
        let fixes = c
            .opts
            .show_cursor
            .then(Xfixes::load)
            .and_then(Result::ok)
            .filter(|f| {
                let (mut event, mut error) = (0, 0);
                (f.XFixesQueryExtension)(x.dpy, &mut event, &mut error) != 0
            });
        let mut source = if c.opts.kind == WINDOW {
            x.window(c.opts.source_id as Xid, &[])
        } else {
            x.displays().into_iter().find(|s| s.id == c.opts.source_id)
        }
        .ok_or("the selected X11 source is unavailable")?;
        if source.kind == WINDOW && c.opts.exclude_self && source.pid == std::process::id() {
            return Err("the selected window belongs to the excluded process".into());
        }
        while c.active() {
            let next = Instant::now() + c.interval();
            if source.kind == WINDOW {
                let a = x
                    .attrs(source.id as Xid)
                    .filter(|a| a.map_state == 2)
                    .ok_or("the selected X11 window has closed")?;
                source.bounds[2] = a.width as f64;
                source.bounds[3] = a.height as f64;
                if fixes.is_some() {
                    let (mut left, mut top, mut child) = (0, 0, 0);
                    if (x.api.XTranslateCoordinates)(
                        x.dpy,
                        source.id as Xid,
                        x.root,
                        0,
                        0,
                        &mut left,
                        &mut top,
                        &mut child,
                    ) == 0
                    {
                        return Err("the selected X11 window has closed".into());
                    }
                    source.bounds[0] = left as f64;
                    source.bounds[1] = top as f64;
                }
            } else if x.monitors_changed() {
                source = x
                    .displays()
                    .into_iter()
                    .find(|s| s.id == c.opts.source_id)
                    .ok_or("the selected monitor has disconnected")?;
            }
            let crop = c.crop(source.bounds, 1.)?;
            let mut frame = x.grab(&source, crop, c.limits(), false)?;
            if let Some(fixes) = &fixes {
                x.cursor(fixes, &mut frame, &source, crop);
            }
            c.frame(&frame);
            thread::park_timeout(next.saturating_duration_since(Instant::now()));
        }
        Ok(())
    }
}

mod portal {
    use super::*;
    use makepad_dbus_wire::{Body, Connection, Message, MessageType, Value};
    const SERVICE: &str = "org.freedesktop.portal.Desktop";
    const PATH: &str = "/org/freedesktop/portal/desktop";
    const SCREENCAST: &str = "org.freedesktop.portal.ScreenCast";
    const REQUEST: &str = "org.freedesktop.portal.Request";
    const SESSION: &str = "org.freedesktop.portal.Session";
    const TIMEOUT: Duration = Duration::from_secs(25);

    fn dict(entries: Vec<(&str, Value)>) -> Value {
        Value::Array {
            element: "{sv}".into(),
            values: entries
                .into_iter()
                .map(|(key, value)| {
                    Value::DictEntry(Box::new((
                        Value::Str(key.into()),
                        Value::Variant(Box::new(value)),
                    )))
                })
                .collect(),
        }
    }
    fn field<'a>(dict: &'a Value, key: &str) -> Option<&'a Value> {
        let Value::Array { values, .. } = dict else {
            return None;
        };
        values.iter().find_map(|e| {
            let Value::DictEntry(pair) = e else {
                return None;
            };
            match &**pair {
                (Value::Str(k), Value::Variant(v)) if k == key => Some(v.as_ref()),
                _ => None,
            }
        })
    }
    fn error(e: makepad_dbus_wire::Error) -> String {
        format!("xdg-desktop-portal ScreenCast unavailable: {e}")
    }
    fn call(bus: &mut Connection, method: &str, values: &[Value]) -> Result<Message, String> {
        bus.call(
            Message::method_call(
                SERVICE,
                PATH,
                SCREENCAST,
                method,
                Body::from_values(values).map_err(error)?,
            ),
            TIMEOUT,
        )
        .map_err(error)
    }
    fn request(
        bus: &mut Connection,
        c: &Capture,
        method: &str,
        values: &[Value],
    ) -> Result<Value, String> {
        if !c.active() {
            return Err("screen sharing stopped".into());
        }
        let reply = call(bus, method, values)?;
        let path = reply.body.reader().object_path().map_err(error)?;
        // The bus can queue Response before the method reply. Drain messages
        // already retained by call() before waiting for socket activity.
        while c.active() {
            while let Some(m) = bus.pop_message() {
                if m.header.kind != MessageType::Signal
                    || m.header.path.as_deref() != Some(path)
                    || m.header.interface.as_deref() != Some(REQUEST)
                    || m.header.member.as_deref() != Some("Response")
                    || m.header.sender != reply.header.sender
                {
                    continue;
                }
                let values = m.body.values().map_err(error)?;
                return match values.as_slice() {
                    [Value::U32(0), dict] => Ok(dict.clone()),
                    [Value::U32(1), _] => Err("screen sharing cancelled".into()),
                    _ => Err(format!("the screen sharing portal refused {method}")),
                };
            }
            if bus.read_ready().map_err(error)? == 0 {
                thread::park_timeout(Duration::from_millis(40));
            }
        }
        Err("screen sharing stopped".into())
    }

    pub(super) fn capture(c: &Capture) -> Result<(), String> {
        let mut bus = Connection::connect_session_with_unix_fds(TIMEOUT).map_err(error)?;
        // This worker owns the bus. A stop can interrupt a pending portal method and
        // close the picker even while the portal is waiting for a user response.
        let _interrupt = c
            .interrupt_portal_on_stop(unsafe { std::os::fd::BorrowedFd::borrow_raw(bus.fd()) })
            .map_err(|e| e.to_string())?;
        if !bus.supports_unix_fds() {
            return Err("the session bus did not agree to pass a PipeWire descriptor".into());
        }
        for iface in [REQUEST, SESSION] {
            bus.add_match(
                &format!("type='signal',sender='{SERVICE}',interface='{iface}'"),
                TIMEOUT,
            )
            .map_err(error)?;
        }
        let create = request(
            &mut bus,
            c,
            "CreateSession",
            &[dict(vec![(
                "session_handle_token",
                Value::Str(format!("makepad_{}", c.id)),
            )])],
        )?;
        let path = match field(&create, "session_handle") {
            Some(Value::Str(s) | Value::Path(s)) => s.clone(),
            _ => return Err("portal returned no screen sharing session".into()),
        };
        let session = Value::Path(path.clone());
        request(
            &mut bus,
            c,
            "SelectSources",
            &[
                session.clone(),
                dict(vec![
                    ("types", Value::U32(3)),
                    (
                        "cursor_mode",
                        Value::U32(if c.opts.show_cursor { 2 } else { 1 }),
                    ),
                    ("persist_mode", Value::U32(0)),
                ]),
            ],
        )?;
        let start = request(
            &mut bus,
            c,
            "Start",
            &[session.clone(), Value::Str(String::new()), dict(vec![])],
        )?;
        let Some(Value::Array { values, .. }) = field(&start, "streams") else {
            return Err("portal returned no screen sharing streams".into());
        };
        let Some(Value::Struct(stream)) = values.first() else {
            return Err("portal returned no PipeWire node".into());
        };
        let [Value::U32(node), props] = stream.as_slice() else {
            return Err("invalid PipeWire stream description".into());
        };
        let logical_size = field(props, "size").and_then(|v| match v {
            Value::Struct(v) => match v.as_slice() {
                [Value::I32(w), Value::I32(h)] if *w > 0 && *h > 0 => Some([*w as u32, *h as u32]),
                _ => None,
            },
            _ => None,
        });
        let reply = call(&mut bus, "OpenPipeWireRemote", &[session, dict(vec![])])?;
        if reply.body.signature() != "h" {
            return Err("portal returned no PipeWire descriptor".into());
        }
        let index = reply.body.reader().fd_index().map_err(error)?;
        let fd = reply
            .fds()
            .get(index as usize)
            .ok_or("missing PipeWire descriptor")?
            .try_clone()
            .map_err(|e| e.to_string())?;
        let sender = reply.header.sender;
        pipewire::run(c, fd, *node, logical_size, || {
            bus.read_ready().map_err(error)?;
            while let Some(m) = bus.pop_message() {
                if m.header.kind == MessageType::Signal
                    && m.header.sender == sender
                    && m.header.path.as_deref() == Some(&path)
                    && m.header.interface.as_deref() == Some(SESSION)
                    && m.header.member.as_deref() == Some("Closed")
                {
                    return Err("the portal ended screen sharing".into());
                }
            }
            Ok(())
        })
        // Dropping this private bus connection closes pending requests and the portal session.
    }
}

mod pipewire {
    use super::*;
    use std::{
        cell::UnsafeCell,
        os::fd::{IntoRawFd, OwnedFd},
    };

    #[repr(C)]
    struct Chunk {
        offset: u32,
        size: u32,
        stride: i32,
        flags: i32,
    }
    #[repr(C)]
    struct Data {
        kind: u32,
        flags: u32,
        fd: i64,
        mapoffset: u32,
        maxsize: u32,
        data: *const u8,
        chunk: *const Chunk,
    }
    #[repr(C)]
    struct Buffer {
        n_metas: u32,
        n_datas: u32,
        metas: Ptr,
        datas: *const Data,
    }
    #[repr(C)]
    struct PwBuffer {
        buffer: *const Buffer,
    }
    #[repr(C)]
    struct Hook {
        links: [Ptr; 2],
        callbacks: [Ptr; 2],
        removed: Ptr,
        private: Ptr,
    }
    #[repr(C)]
    struct Events {
        version: u32,
        destroy: usize,
        state: unsafe extern "C" fn(Ptr, i32, i32, *const c_char),
        control: usize,
        io: usize,
        param: unsafe extern "C" fn(Ptr, u32, *const u32),
        add: usize,
        remove: usize,
        process: unsafe extern "C" fn(Ptr),
        drained: usize,
    }
    library!(Pw,"libpipewire-0.3.so.0", {
        pw_init:(Ptr,Ptr)->(), pw_deinit:()->(),
        pw_thread_loop_new:(*const c_char,Ptr)->Ptr, pw_thread_loop_get_loop:(Ptr)->Ptr,
        pw_thread_loop_start:(Ptr)->i32, pw_thread_loop_stop:(Ptr)->(), pw_thread_loop_destroy:(Ptr)->(),
        pw_thread_loop_lock:(Ptr)->(), pw_thread_loop_unlock:(Ptr)->(),
        pw_context_new:(Ptr,Ptr,usize)->Ptr, pw_context_destroy:(Ptr)->(), pw_core_disconnect:(Ptr)->i32,
        pw_context_connect_fd:(Ptr,i32,Ptr,usize)->Ptr, pw_stream_new:(Ptr,*const c_char,Ptr)->Ptr,
        pw_stream_add_listener:(Ptr,*mut Hook,*const Events,Ptr)->(), pw_stream_destroy:(Ptr)->(),
        pw_stream_connect:(Ptr,i32,u32,u32,*const *const u32,u32)->i32,
        pw_stream_update_params:(Ptr,*const *const u32,u32)->i32,
        pw_stream_dequeue_buffer:(Ptr)->*mut PwBuffer, pw_stream_queue_buffer:(Ptr,*mut PwBuffer)->i32
    });
    const FORMAT: u32 = 0x20001;
    const SIZE: u32 = 0x20003;
    const RGBX: u32 = 7;
    const BGRX: u32 = 8;
    const RGBA: u32 = 11;
    const BGRA: u32 = 12;

    const MODIFIER: u32 = 0x20002;
    const POD_ID: u32 = 3;
    const POD_INT: u32 = 4;
    const POD_LONG: u32 = 5;
    const POD_RECT: u32 = 10;
    const POD_OBJECT: u32 = 15;
    const POD_CHOICE: u32 = 19;

    // spa_pod_object and its 8-byte-aligned properties. These fixed properties
    // have a four- or eight-byte body. The producer selects its native geometry.
    #[repr(C, align(8))]
    #[derive(Copy, Clone)]
    struct Property {
        key: u32,
        flags: u32,
        size: u32,
        ty: u32,
        value: [u32; 2],
    }
    impl Property {
        fn id(key: u32, value: u32) -> Self {
            Self {
                key,
                flags: 0,
                size: 4,
                ty: POD_ID,
                value: [value, 0],
            }
        }
    }
    #[repr(C, align(8))]
    struct Object<const N: usize> {
        size: u32,
        ty: u32,
        object: u32,
        id: u32,
        props: [Property; N],
    }
    impl<const N: usize> Object<N> {
        fn new(object: u32, id: u32, props: [Property; N]) -> Self {
            Self {
                size: (std::mem::size_of::<Self>() - 8) as u32,
                ty: POD_OBJECT,
                object,
                id,
                props,
            }
        }
        fn pod(&self) -> *const u32 {
            &self.size
        }
    }
    fn props(format: u32) -> [Property; 3] {
        [
            Property::id(1, 2),
            Property::id(2, 1),
            Property::id(FORMAT, format),
        ]
    }

    #[derive(Copy, Clone)]
    pub(super) struct VideoFormat {
        pub(super) channels: PixelFormat,
        size: [u32; 2],
        dma: bool,
    }
    pub(super) fn format(words: &[u32]) -> Option<VideoFormat> {
        if words.get(1..3)? != [POD_OBJECT, 0x40003] {
            return None;
        }
        let (mut color, mut size, mut dma) = (None, None, false);
        let mut i = 4;
        while i < words.len() {
            let header = words.get(i..i + 4)?;
            let n = header[2] as usize;
            if !matches!(header[0], FORMAT | MODIFIER | SIZE) {
                i = i.checked_add(4 + n.div_ceil(8) * 2)?;
                continue;
            }
            let mut ty = header[3];
            let mut values = words.get(i + 4..i + 4 + n.div_ceil(4))?;
            if ty == POD_CHOICE {
                // A negotiated Choice(None) retains its child pod descriptor.
                if values.len() < 4 || values[0] != 0 {
                    return None;
                }
                ty = values[3];
                values = &values[4..];
            }
            match (header[0], ty) {
                (FORMAT, POD_ID) => {
                    color = Some(match *values.first()? {
                        BGRA => PixelFormat::BGRA,
                        BGRX => PixelFormat::BGRX,
                        RGBA => PixelFormat {
                            rgb: true,
                            alpha: true,
                        },
                        RGBX => PixelFormat {
                            rgb: true,
                            alpha: false,
                        },
                        _ => return None,
                    })
                }
                (SIZE, POD_RECT) => size = Some([*values.first()?, *values.get(1)?]),
                (MODIFIER, POD_LONG) if values.get(..2)? == [0, 0] => dma = true, // DRM_FORMAT_MOD_LINEAR
                (MODIFIER, _) => return None,
                _ => {}
            }
            i = i.checked_add(4 + n.div_ceil(8) * 2)?;
        }
        let size = size?;
        if size.contains(&0) {
            return None;
        }
        Some(VideoFormat {
            channels: color?,
            size,
            dma,
        })
    }

    /// The kernel owns the dma-buf. Map and bracket a CPU read for cache
    /// coherency before returning this buffer to the producer.
    struct DmaRead {
        base: Ptr,
        len: usize,
        fd: i32,
    }
    impl DmaRead {
        unsafe fn sync(fd: i32, flags: u64) -> Result<(), String> {
            use crate::backend::linux::media::libc_sys::ioctl;
            loop {
                if ioctl(fd, 0x40086200, &flags) == 0 {
                    return Ok(());
                }
                let e = std::io::Error::last_os_error();
                if !matches!(
                    e.kind(),
                    std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock
                ) {
                    return Err(format!("DMA-BUF CPU access: {e}"));
                }
            }
        }
        unsafe fn new(d: &Data) -> Result<Self, String> {
            use crate::backend::linux::media::libc_sys::{
                mmap, munmap, MAP_FAILED, MAP_SHARED, PROT_READ,
            };
            let fd = i32::try_from(d.fd).map_err(|_| "invalid DMA-BUF descriptor")?;
            let len = (d.mapoffset as usize)
                .checked_add(d.maxsize as usize)
                .filter(|n| *n <= isize::MAX as usize)
                .ok_or("invalid DMA-BUF size")?;
            let base = mmap(ptr::null_mut(), len, PROT_READ, MAP_SHARED, fd, 0);
            if base == MAP_FAILED {
                return Err(format!(
                    "could not map linear DMA-BUF: {}",
                    std::io::Error::last_os_error()
                ));
            }
            if let Err(e) = Self::sync(fd, 1) {
                munmap(base, len);
                return Err(e);
            }
            Ok(Self { base, len, fd })
        }
    }
    impl Drop for DmaRead {
        fn drop(&mut self) {
            unsafe {
                let _ = Self::sync(self.fd, 5);
                crate::backend::linux::media::libc_sys::munmap(self.base, self.len);
            }
        }
    }

    struct Stream<'a> {
        pw: &'a Pw,
        c: &'a Capture,
        stream: Ptr,
        format: Option<VideoFormat>,
        logical: Option<[u32; 2]>,
        last: Option<Instant>,
        frame: Option<Image>,
        error: Option<String>,
        worker: thread::Thread,
    }
    unsafe extern "C" fn state(data: Ptr, old: i32, new: i32, error: *const c_char) {
        let s = &mut *data.cast::<Stream>();
        if new < 0 || (new == 0 && old > 0) {
            s.error = Some(if error.is_null() {
                "PipeWire screen stream disconnected".into()
            } else {
                CStr::from_ptr(error).to_string_lossy().into()
            });
            s.worker.unpark();
        }
    }
    unsafe extern "C" fn param(data: Ptr, id: u32, pod: *const u32) {
        if id != 4 {
            return;
        } // SPA_PARAM_Format
        let s = &mut *data.cast::<Stream>();
        s.format = pod
            .as_ref()
            .and_then(|n| format(slice::from_raw_parts(pod, 2 + *n as usize / 4)));
        if let Some(video) = s.format {
            // SPA_PARAM_Buffers.dataType is a bit mask of spa_data_type.
            let param = Object::new(
                0x40004,
                5,
                [Property {
                    key: 6,
                    flags: 0,
                    size: 4,
                    ty: POD_INT,
                    value: [
                        if video.dma {
                            1 << 3
                        } else {
                            (1 << 1) | (1 << 2)
                        },
                        0,
                    ],
                }],
            );
            if (s.pw.pw_stream_update_params)(s.stream, &param.pod(), 1) < 0 {
                s.error = Some("PipeWire could not negotiate screen buffer memory".into());
                s.worker.unpark();
            }
        } else if !pod.is_null() {
            s.error = Some("unsupported PipeWire video format".into());
            s.worker.unpark();
        }
    }
    impl Stream<'_> {
        unsafe fn read(&self, buffer: *const Buffer) -> Result<Option<Image>, String> {
            let Some(VideoFormat {
                channels,
                size: [w, h],
                dma,
            }) = self.format
            else {
                return Ok(None);
            };
            let Some(d) = buffer
                .as_ref()
                .filter(|b| b.n_datas > 0)
                .and_then(|b| b.datas.as_ref())
            else {
                return Ok(None);
            };
            let Some(chunk) = d.chunk.as_ref().filter(|v| v.size != 0 && v.flags & 3 == 0) else {
                return Ok(None);
            };
            let mapped;
            let base = if d.kind == 3 && dma {
                mapped = DmaRead::new(d)?;
                mapped
                    .base
                    .cast::<u8>()
                    .add(d.mapoffset as usize)
                    .cast_const()
            } else if matches!(d.kind, 1 | 2) {
                d.data
            } else {
                return Err("unsupported PipeWire buffer memory".into());
            };
            if base.is_null() || d.maxsize == 0 {
                return Err("PipeWire could not map the screen buffer".into());
            }
            let start = (chunk.offset % d.maxsize) as usize;
            let len = chunk.size.min(d.maxsize - start as u32) as usize;
            let bytes = slice::from_raw_parts(base.add(start), len);
            let stride = if chunk.stride == 0 {
                w as usize * 4
            } else {
                usize::try_from(chunk.stride).map_err(|_| "negative PipeWire pitch")?
            };
            let [lw, _] = self.logical.unwrap_or([w, h]);
            let scale = w as f64 / lw as f64;
            let crop = self.c.crop([0., 0., lw as f64, h as f64 / scale], scale)?;
            pack(bytes, stride, crop, self.c.limits(), channels, false).map(Some)
        }
    }
    unsafe extern "C" fn process(data: Ptr) {
        let s = &mut *data.cast::<Stream>();
        let b = (s.pw.pw_stream_dequeue_buffer)(s.stream);
        if b.is_null() {
            return;
        }
        if s.c.active() && s.error.is_none() && s.last.is_none_or(|t| t.elapsed() >= s.c.interval())
        {
            match s.read((*b).buffer) {
                Ok(Some(frame)) => {
                    s.frame = Some(frame);
                    s.last = Some(Instant::now());
                    s.worker.unpark();
                }
                Err(e) => {
                    s.error = Some(e);
                    s.worker.unpark();
                }
                _ => {}
            }
        }
        (s.pw.pw_stream_queue_buffer)(s.stream, b);
    }

    struct Handles<'a> {
        pw: &'a Pw,
        event_loop: Ptr,
        context: Ptr,
        core: Ptr,
        stream: Ptr,
        started: bool,
    }
    impl Drop for Handles<'_> {
        fn drop(&mut self) {
            unsafe {
                if self.started {
                    (self.pw.pw_thread_loop_stop)(self.event_loop);
                }
                if !self.stream.is_null() {
                    (self.pw.pw_stream_destroy)(self.stream);
                }
                if !self.core.is_null() {
                    (self.pw.pw_core_disconnect)(self.core);
                }
                if !self.context.is_null() {
                    (self.pw.pw_context_destroy)(self.context);
                }
                if !self.event_loop.is_null() {
                    (self.pw.pw_thread_loop_destroy)(self.event_loop);
                }
                (self.pw.pw_deinit)();
            }
        }
    }
    pub(super) fn run(
        c: &Capture,
        fd: OwnedFd,
        node: u32,
        logical: Option<[u32; 2]>,
        mut check: impl FnMut() -> Result<(), String>,
    ) -> Result<(), String> {
        let pw = Pw::load()?;
        // The listener, events and userdata outlive stream destruction on every exit.
        let mut hook: Hook = unsafe { std::mem::zeroed() };
        let events = Events {
            version: 0,
            destroy: 0,
            state,
            control: 0,
            io: 0,
            param,
            add: 0,
            remove: 0,
            process,
            drained: 0,
        };
        let data = UnsafeCell::new(Stream {
            pw: &pw,
            c,
            stream: ptr::null_mut(),
            format: None,
            logical,
            last: None,
            frame: None,
            error: None,
            worker: thread::current(),
        });
        unsafe {
            (pw.pw_init)(ptr::null_mut(), ptr::null_mut());
            let mut h = Handles {
                pw: &pw,
                event_loop: (pw.pw_thread_loop_new)(c"desktop capture".as_ptr(), ptr::null_mut()),
                context: ptr::null_mut(),
                core: ptr::null_mut(),
                stream: ptr::null_mut(),
                started: false,
            };
            if h.event_loop.is_null() {
                return Err("could not create PipeWire thread loop".into());
            }
            h.context = (pw.pw_context_new)(
                (pw.pw_thread_loop_get_loop)(h.event_loop),
                ptr::null_mut(),
                0,
            );
            if h.context.is_null() {
                return Err("could not create PipeWire context".into());
            }
            h.core = (pw.pw_context_connect_fd)(h.context, fd.into_raw_fd(), ptr::null_mut(), 0);
            if h.core.is_null() {
                return Err("could not connect to portal PipeWire remote".into());
            }
            h.stream = (pw.pw_stream_new)(h.core, c"Screen sharing".as_ptr(), ptr::null_mut());
            if h.stream.is_null() {
                return Err("could not create PipeWire screen stream".into());
            }
            (*data.get()).stream = h.stream;
            (pw.pw_stream_add_listener)(h.stream, &mut hook, &events, data.get().cast());
            let colors = [BGRX, BGRA, RGBX, RGBA];
            let mapped = colors.map(|color| Object::new(0x40003, 3, props(color)));
            let linear = colors.map(|color| {
                let [media, raw, pixel] = props(color);
                Object::new(
                    0x40003,
                    3,
                    [
                        media,
                        raw,
                        pixel,
                        Property {
                            key: MODIFIER,
                            flags: 1 << 3,
                            size: 8,
                            ty: POD_LONG,
                            value: [0, 0],
                        },
                    ],
                )
            });
            let params: Vec<_> = mapped
                .iter()
                .map(Object::pod)
                .chain(linear.iter().map(Object::pod))
                .collect();
            // INPUT, AUTOCONNECT | MAP_BUFFERS | DONT_RECONNECT. Closing the
            // chosen node ends this capture even if a different node reuses its ID.
            if (pw.pw_stream_connect)(
                h.stream,
                0,
                node,
                1 | 4 | 128,
                params.as_ptr(),
                params.len() as u32,
            ) < 0
                || (pw.pw_thread_loop_start)(h.event_loop) < 0
            {
                return Err("could not start PipeWire screen stream".into());
            }
            h.started = true;
            while c.active() {
                check()?;
                (pw.pw_thread_loop_lock)(h.event_loop);
                let error = (*data.get()).error.take();
                let frame = (*data.get()).frame.take();
                (pw.pw_thread_loop_unlock)(h.event_loop);
                if let Some(e) = error {
                    return Err(e);
                }
                if let Some(frame) = frame {
                    c.frame(&frame);
                }
                thread::park_timeout(Duration::from_millis(150));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn linux_desktop_capture_crop_and_bgra_packing() {
        let crop =
            worker::crop_box_for_region([-1920., 0., 41., 20.], 1., [-2., 2., 42., 40.]).unwrap();
        assert_eq!(crop, [0, 2, 40, 18]);
        let mut pixels = vec![0xee; 172 * 20];
        for y in 0..20 {
            for x in 0..41 {
                let i = y * 172 + x * 4;
                pixels[i..i + 4].copy_from_slice(&[x as u8, y as u8, 75, 0]);
            }
        }
        let x11 = pack(&pixels, 172, crop, [39, 40], PixelFormat::BGRX, false).unwrap();
        assert_eq!(x11.size, [38, 18]);
        assert_eq!(&x11.bytes[..4], &[0, 2, 75, 255]);
        assert_eq!(&x11.bytes[x11.bytes.len() - 4..], &[38, 19, 75, 255]);
        for (wire, expected) in [
            (7, [75, 2, 0, 255]),
            (8, [0, 2, 75, 255]),
            (11, [75, 2, 0, 0]),
            (12, [0, 2, 75, 0]),
        ] {
            // SPA Format for this padded frame, as delivered by param_changed.
            let words = [
                56, 15, 0x40003, 4, 0x20001, 0, 4, 3, wire, 0, 0x20003, 0, 8, 10, 41, 20,
            ];
            let channels = pipewire::format(&words).unwrap().channels;
            let pw = pack(&pixels, 172, crop, [39, 40], channels, false).unwrap();
            assert_eq!(&pw.bytes[..4], &expected);
            assert_eq!(pw.bytes.len(), 38 * 18 * 4);
        }
        assert!(pack(
            &pixels[..512],
            172,
            crop,
            [39, 40],
            PixelFormat::BGRX,
            false
        )
        .is_err());
    }
}
