use super::{
    worker::{pack, Capture, Image, PixelFormat, Source},
    *,
};
use makepad_windows_sys::{
    core::{BOOL, PWSTR},
    desktop_capture as sys,
    Win32::{
        Foundation::{CloseHandle, HWND, LPARAM, RECT},
        Graphics::Gdi::*,
        System::Threading::{
            OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_FORMAT,
            PROCESS_QUERY_LIMITED_INFORMATION,
        },
        UI::{HiDpi::*, WindowsAndMessaging::*},
    },
};
use std::{ffi::c_void, mem, ptr, thread, time::Instant};

pub(super) fn system_picker() -> bool {
    false
}

fn visible(visible: bool, minimized: bool, style: isize, cloaked: u32) -> bool {
    visible && !minimized && style & WS_EX_TOOLWINDOW.0 as isize == 0 && cloaked == 0
}
fn coords(r: RECT, scale: f64) -> [f64; 4] {
    [
        r.left as f64,
        r.top as f64,
        (r.right - r.left) as f64,
        (r.bottom - r.top) as f64,
    ]
    .map(|v| v / scale)
}
fn wide(v: &[u16]) -> String {
    String::from_utf16_lossy(&v[..v.iter().position(|v| *v == 0).unwrap_or(v.len())])
}
unsafe fn scale(m: HMONITOR) -> f64 {
    let (mut x, mut y) = (96, 96);
    if GetDpiForMonitor(m, MDT_EFFECTIVE_DPI, &mut x, &mut y).is_ok() {
        x.max(1) as f64 / 96.
    } else {
        1.
    }
}
unsafe fn monitor(m: HMONITOR) -> Option<Source> {
    let mut info: sys::MONITORINFOEXW = mem::zeroed();
    info.info.cbSize = mem::size_of_val(&info) as u32;
    if !GetMonitorInfoW(m, &mut info.info).as_bool() {
        return None;
    }
    let r = info.info.rcMonitor;
    let s = scale(m);
    Some(Source {
        id: m.0 as u64,
        display_id: m.0 as u64,
        name: wide(&info.device),
        bounds: coords(r, s),
        size: [(r.right - r.left) as u32, (r.bottom - r.top) as u32],
        primary: info.info.dwFlags & 1 != 0,
        scale: s,
        ..Default::default()
    })
}
unsafe fn attribute<T: Default>(hwnd: HWND, key: u32) -> Option<T> {
    let mut v = T::default();
    sys::DwmGetWindowAttribute(
        hwnd,
        key,
        (&mut v as *mut T).cast(),
        mem::size_of::<T>() as u32,
    )
    .is_ok()
    .then_some(v)
}
unsafe fn bounds(hwnd: HWND) -> Option<RECT> {
    attribute(hwnd, 9).or_else(|| {
        let mut r = RECT::default();
        GetWindowRect(hwnd, &mut r).ok()?;
        Some(r)
    })
}
unsafe fn process_name(pid: u32) -> String {
    let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
        return String::new();
    };
    // Maximum Windows Unicode path length in UTF-16 code units.
    let mut path = vec![0; 32768];
    let mut n = path.len() as u32;
    let result =
        QueryFullProcessImageNameW(h, PROCESS_NAME_FORMAT(0), PWSTR(path.as_mut_ptr()), &mut n);
    let _ = CloseHandle(h);
    if result.is_err() {
        return String::new();
    }
    wide(&path[..n as usize])
        .rsplit('\\')
        .next()
        .unwrap_or("")
        .into()
}
unsafe fn window(hwnd: HWND) -> Option<Source> {
    if !visible(
        IsWindowVisible(hwnd).as_bool(),
        IsIconic(hwnd).as_bool(),
        GetWindowLongPtrW(hwnd, GWL_EXSTYLE),
        attribute(hwnd, 14).unwrap_or(0),
    ) {
        return None;
    }
    let r = bounds(hwnd)?;
    if r.right <= r.left || r.bottom <= r.top {
        return None;
    }
    let mut pid = 0;
    GetWindowThreadProcessId(hwnd, Some(&mut pid));
    let n = sys::GetWindowTextLengthW(hwnd);
    let mut name = vec![0; n.max(0) as usize + 1];
    let len = sys::GetWindowTextW(hwnd, name.as_mut_ptr(), name.len() as i32);
    let m = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
    let s = scale(m);
    Some(Source {
        kind: WINDOW,
        id: hwnd.0 as u64,
        display_id: m.0 as u64,
        pid,
        name: wide(&name[..len.max(0) as usize]),
        app: process_name(pid),
        size: [(r.right - r.left) as u32, (r.bottom - r.top) as u32],
        bounds: coords(r, s),
        scale: s,
        ..Default::default()
    })
}
unsafe extern "system" fn add_monitor(m: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> BOOL {
    if let Some(row) = monitor(m) {
        (*(data.0 as *mut Vec<Source>)).push(row);
    }
    BOOL(1)
}
unsafe extern "system" fn add_window(w: HWND, data: LPARAM) -> BOOL {
    if let Some(row) = window(w) {
        (*(data.0 as *mut Vec<Source>)).push(row);
    }
    BOOL(1)
}
pub(super) fn enumerate(thumbnails: bool) -> Result<Vec<Source>, String> {
    unsafe {
        // This is a private worker. Use physical coordinates for all native reads.
        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let mut rows: Vec<Source> = Vec::new();
        let data = LPARAM((&mut rows as *mut Vec<Source>) as isize);
        if !EnumDisplayMonitors(None, None, Some(add_monitor), data).as_bool() {
            return Err("could not enumerate Windows monitors".into());
        }
        EnumWindows(Some(add_window), data).map_err(|e| e.to_string())?;
        if thumbnails {
            let mut reader = GdiReader::new()?;
            for row in &mut rows {
                row.thumbnail = reader
                    .read(
                        row,
                        [0, 0, row.size[0], row.size[1]],
                        [320, 180],
                        true,
                        false,
                    )
                    .unwrap_or_default();
            }
        }
        Ok(rows)
    }
}
struct GdiReader {
    desktop: HDC,
    dc: HDC,
    bitmap: HBITMAP,
    size: [u32; 2],
    pixels: Vec<u8>,
}
impl Drop for GdiReader {
    fn drop(&mut self) {
        unsafe {
            if !self.bitmap.is_invalid() {
                sys::DeleteObject(self.bitmap.0);
            }
            sys::DeleteDC(self.dc);
            sys::ReleaseDC(HWND::default(), self.desktop);
        }
    }
}
impl GdiReader {
    unsafe fn new() -> Result<Self, String> {
        let desktop = GetDC(None);
        if desktop.is_invalid() {
            return Err("could not acquire the screen device context".into());
        }
        let dc = sys::CreateCompatibleDC(desktop);
        if dc.is_invalid() {
            sys::ReleaseDC(HWND::default(), desktop);
            return Err("could not create screen capture DC".into());
        }
        Ok(Self {
            desktop,
            dc,
            bitmap: HBITMAP::default(),
            size: [0, 0],
            pixels: Vec::new(),
        })
    }
    unsafe fn read(
        &mut self,
        s: &Source,
        crop: [u32; 4],
        limits: [u32; 2],
        thumb: bool,
        cursor: bool,
    ) -> Result<Image, String> {
        let [x, y, w, h] = crop;
        let mut sx = (s.bounds[0] * s.scale).round() as i32 + x as i32;
        let mut sy = (s.bounds[1] * s.scale).round() as i32 + y as i32;
        let hwnd = HWND(s.id as _);
        let (width, height, read_crop) = if s.kind == WINDOW {
            let mut outer = RECT::default();
            GetWindowRect(hwnd, &mut outer).map_err(|_| "the selected window has closed")?;
            let dw = (outer.right - outer.left).max(0) as u32;
            let dh = (outer.bottom - outer.top).max(0) as u32;
            let cx = (sx - outer.left).max(0) as u32;
            let cy = (sy - outer.top).max(0) as u32;
            sx = outer.left;
            sy = outer.top;
            (
                dw,
                dh,
                [
                    cx,
                    cy,
                    w.min(dw.saturating_sub(cx)),
                    h.min(dh.saturating_sub(cy)),
                ],
            )
        } else {
            (w, h, [0, 0, w, h])
        };
        let old = self.select(width, height)?;
        let ok = if s.kind == WINDOW {
            // Some windows acknowledge WM_PRINT without painting the entire
            // bitmap. A recycled bitmap must not show pixels of the last window.
            sys::BitBlt(
                self.dc,
                0,
                0,
                width as i32,
                height as i32,
                self.dc,
                0,
                0,
                0x00000042,
            )
            .as_bool()
                && sys::PrintWindow(hwnd, self.dc, 2).as_bool()
        } else {
            sys::BitBlt(
                self.dc,
                0,
                0,
                w as i32,
                h as i32,
                self.desktop,
                sx,
                sy,
                0x40cc0020,
            )
            .as_bool()
        };
        if cursor && ok {
            let mut ci = CURSORINFO::default();
            ci.cbSize = mem::size_of_val(&ci) as u32;
            if GetCursorInfo(&mut ci).is_ok() && ci.flags.0 & 1 != 0 {
                sys::DrawIconEx(
                    self.dc,
                    ci.ptScreenPos.x - sx,
                    ci.ptScreenPos.y - sy,
                    ci.hCursor.0,
                    0,
                    0,
                    0,
                    ptr::null_mut(),
                    3,
                );
            }
        }
        sys::SelectObject(self.dc, old);
        if !ok {
            return Err("Windows could not read the selected desktop source".into());
        }
        self.read_pixels(read_crop, limits, thumb)
    }

    unsafe fn select(&mut self, width: u32, height: u32) -> Result<*mut c_void, String> {
        if self.size != [width, height] {
            let bitmap = sys::CreateCompatibleBitmap(self.desktop, width as i32, height as i32);
            if bitmap.is_invalid() {
                return Err("could not allocate a screen capture bitmap".into());
            }
            if !self.bitmap.is_invalid() {
                sys::DeleteObject(self.bitmap.0);
            }
            self.bitmap = bitmap;
            self.size = [width, height];
        }
        let old = sys::SelectObject(self.dc, self.bitmap.0);
        if old.is_null() || old as isize == -1 {
            return Err("could not select capture bitmap".into());
        }
        Ok(old)
    }

    unsafe fn read_pixels(
        &mut self,
        read_crop: [u32; 4],
        limits: [u32; 2],
        thumb: bool,
    ) -> Result<Image, String> {
        let [width, height] = self.size;
        let mut info = sys::BITMAPINFO::default();
        info.header = sys::BITMAPINFOHEADER {
            size: mem::size_of::<sys::BITMAPINFOHEADER>() as u32,
            width: width as i32,
            height: -(height as i32),
            planes: 1,
            bits: 32,
            ..Default::default()
        };
        self.pixels.resize(width as usize * height as usize * 4, 0);
        if sys::GetDIBits(
            self.dc,
            self.bitmap,
            0,
            height,
            self.pixels.as_mut_ptr().cast(),
            &mut info,
            0,
        ) != height as i32
        {
            return Err("could not read back the Windows capture bitmap".into());
        }
        pack(
            &self.pixels,
            width as usize * 4,
            read_crop,
            limits,
            PixelFormat::BGRX,
            thumb,
        )
    }
}

// Display affinity belongs to the HWND. Overlapping streams (including an old
// worker finishing during a JIT restart) must restore it only after the last user.
struct Affinity {
    hwnd: usize,
    original: u32,
    users: usize,
}
static AFFINITIES: std::sync::Mutex<Vec<Affinity>> = std::sync::Mutex::new(Vec::new());
#[derive(Default)]
struct Exclusions {
    held: std::collections::HashSet<usize>,
}

impl Exclusions {
    unsafe fn protect(&mut self, hwnd: HWND) -> bool {
        const EXCLUDE: u32 = 0x11;
        let key = hwnd.0 as usize;
        let mut current = 0;
        if self.held.contains(&key) {
            return sys::GetWindowDisplayAffinity(hwnd, &mut current).as_bool()
                && current == EXCLUDE;
        }
        // Only capture workers enter this lock. The app thread never waits for DWM.
        let mut windows = crate::lock(&AFFINITIES);
        if !sys::GetWindowDisplayAffinity(hwnd, &mut current).as_bool() {
            return false;
        }
        if let Some(entry) = windows.iter_mut().find(|e| e.hwnd == key) {
            if current != EXCLUDE {
                return false;
            }
            entry.users += 1;
        } else {
            if current != EXCLUDE && !sys::SetWindowDisplayAffinity(hwnd, EXCLUDE).as_bool() {
                return false;
            }
            windows.push(Affinity {
                hwnd: key,
                original: current,
                users: 1,
            });
        }
        self.held.insert(key);
        true
    }
    unsafe fn refresh(&mut self) -> Result<Vec<RECT>, String> {
        struct Visit<'a> {
            exclude: &'a mut Exclusions,
            mask: Vec<RECT>,
        }
        unsafe extern "system" fn visit(hwnd: HWND, l: LPARAM) -> BOOL {
            let v = &mut *(l.0 as *mut Visit);
            let mut pid = 0;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid == std::process::id()
                && !v.exclude.protect(hwnd)
                && IsWindowVisible(hwnd).as_bool()
                && !IsIconic(hwnd).as_bool()
            {
                let mut r = RECT::default();
                if GetWindowRect(hwnd, &mut r).is_ok() {
                    v.mask.push(r);
                }
            }
            BOOL(1)
        }
        let mut v = Visit {
            exclude: self,
            mask: Vec::new(),
        };
        EnumWindows(Some(visit), LPARAM((&mut v as *mut Visit) as isize))
            .map_err(|e| e.to_string())?;
        Ok(v.mask)
    }
}
impl Drop for Exclusions {
    fn drop(&mut self) {
        let mut windows = crate::lock(&AFFINITIES);
        windows.retain_mut(|entry| {
            if !self.held.contains(&entry.hwnd) {
                return true;
            }
            entry.users -= 1;
            if entry.users != 0 {
                return true;
            }
            unsafe {
                let hwnd = HWND(entry.hwnd as _);
                let mut current = 0;
                if sys::GetWindowDisplayAffinity(hwnd, &mut current).as_bool()
                    && current == 0x11
                    && current != entry.original
                {
                    sys::SetWindowDisplayAffinity(hwnd, entry.original);
                }
            }
            false
        });
        if windows.is_empty() {
            *windows = Vec::new();
        }
    }
}
fn mask(frame: &mut Image, src: &Source, [x, y, w, h]: [u32; 4], windows: &[RECT]) {
    let ox = (src.bounds[0] * src.scale).round() + x as f64;
    let oy = (src.bounds[1] * src.scale).round() + y as f64;
    let [ow, oh] = frame.size;
    for r in windows {
        let map = |v: i32, origin: f64, out: u32, span: u32| {
            ((v as f64 - origin) * out as f64 / span as f64).clamp(0., out as f64)
        };
        let left = map(r.left, ox, ow, w).floor() as usize;
        let right = map(r.right, ox, ow, w).ceil() as usize;
        let top = map(r.top, oy, oh, h).floor() as usize;
        let bottom = map(r.bottom, oy, oh, h).ceil() as usize;
        for row in top..bottom {
            for p in frame.bytes[(row * ow as usize + left) * 4..(row * ow as usize + right) * 4]
                .chunks_exact_mut(4)
            {
                p.copy_from_slice(&[0, 0, 0, 255]);
            }
        }
    }
}

mod wgc {
    use super::*;
    use makepad_windows_sys::{
        core::{self, GUID, HRESULT, PCSTR, PCWSTR},
        Win32::{
            Graphics::{
                Direct3D::D3D_DRIVER_TYPE_HARDWARE,
                Direct3D11::*,
                Dxgi::{Common::*, IDXGIDevice},
            },
            System::{
                Com::IUnknown_Vtbl,
                LibraryLoader::{GetModuleHandleW, GetProcAddress},
                WinRT::*,
            },
        },
    };
    use std::{marker::PhantomData, slice};
    type P = *mut c_void;
    type Out = unsafe extern "system" fn(P, *mut P) -> HRESULT;
    type CreateItem = unsafe extern "system" fn(P, P, *const GUID, *mut P) -> HRESULT;
    #[repr(C)]
    struct Interop {
        base: IUnknown_Vtbl,
        window: CreateItem,
        monitor: CreateItem,
    }
    #[repr(C)]
    struct Access {
        base: IUnknown_Vtbl,
        texture: unsafe extern "system" fn(P, *const GUID, *mut P) -> HRESULT,
    }
    #[repr(C)]
    #[derive(Copy, Clone, Default, PartialEq)]
    struct Size {
        w: i32,
        h: i32,
    }
    #[repr(C)]
    struct Item {
        base: IInspectable_Vtbl,
        name: usize,
        size: unsafe extern "system" fn(P, *mut Size) -> HRESULT,
    }
    #[repr(C)]
    struct Factory {
        base: IInspectable_Vtbl,
        create: unsafe extern "system" fn(P, P, i32, i32, Size, *mut P) -> HRESULT,
    }
    #[repr(C)]
    struct Pool {
        base: IInspectable_Vtbl,
        recreate: unsafe extern "system" fn(P, P, i32, i32, Size) -> HRESULT,
        next: Out,
        arrived: usize,
        remove_arrived: usize,
        session: unsafe extern "system" fn(P, P, *mut P) -> HRESULT,
    }
    #[repr(C)]
    struct Session {
        base: IInspectable_Vtbl,
        start: unsafe extern "system" fn(P) -> HRESULT,
    }
    #[repr(C)]
    struct Cursor {
        base: IInspectable_Vtbl,
        get: usize,
        set: unsafe extern "system" fn(P, bool) -> HRESULT,
    }
    #[repr(C)]
    struct Frame {
        base: IInspectable_Vtbl,
        surface: Out,
        time: usize,
        size: unsafe extern "system" fn(P, *mut Size) -> HRESULT,
    }
    #[repr(C)]
    struct Closable {
        base: IInspectable_Vtbl,
        close: unsafe extern "system" fn(P) -> HRESULT,
    }
    struct Com<T>(P, PhantomData<T>);
    impl<T> Drop for Com<T> {
        fn drop(&mut self) {
            unsafe {
                core::release(self.0);
            }
        }
    }
    impl<T> Com<T> {
        fn owned(p: P) -> Result<Self, HRESULT> {
            if p.is_null() {
                Err(HRESULT(0x80004003u32 as i32))
            } else {
                Ok(Self(p, PhantomData))
            }
        }
        unsafe fn out(f: impl FnOnce(*mut P) -> HRESULT) -> Result<Self, HRESULT> {
            let mut p = ptr::null_mut();
            f(&mut p).ok()?;
            Self::owned(p)
        }
        unsafe fn vt(&self) -> &T {
            &**self.0.cast::<*const T>()
        }
        unsafe fn query<V>(&self, iid: u128) -> Result<Com<V>, HRESULT> {
            Com::owned(core::query(self.0, &GUID::from_u128(iid))?)
        }
        unsafe fn close(&self) {
            if let Ok(c) = self.query::<Closable>(0x30d5a829_7fa4_4026_83bb_d75bae4ea99e) {
                (c.vt().close)(c.0);
            }
        }
    }
    unsafe fn factory<T>(name: &str, iid: u128) -> Result<Com<T>, HRESULT> {
        let w: Vec<_> = name.encode_utf16().collect();
        let s = WindowsCreateString(Some(PCWSTR(w.as_ptr())), w.len() as u32)?;
        let r = RoGetActivationFactory(s, &GUID::from_u128(iid));
        let _ = WindowsDeleteString(Some(s));
        Com::owned(r?)
    }
    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            unsafe {
                RoUninitialize();
            }
        }
    }
    pub(super) struct Reader {
        session: Com<Session>,
        pool: Com<Pool>,
        win_device: Com<IInspectable_Vtbl>,
        device: ID3D11Device,
        ctx: ID3D11DeviceContext,
        staging: Option<([u32; 2], ID3D11Texture2D)>,
        size: Size,
        _apartment: Apartment,
    }
    impl Drop for Reader {
        fn drop(&mut self) {
            unsafe {
                self.session.close();
                self.pool.close();
            }
        }
    }
    impl Reader {
        pub(super) unsafe fn new(s: &Source, cursor: bool) -> Result<Self, HRESULT> {
            RoInitialize(RO_INIT_TYPE(1))?;
            let apartment = Apartment;
            let interop = factory::<Interop>(
                "Windows.Graphics.Capture.GraphicsCaptureItem",
                0x3628e81b_3cac_4c60_b7f4_23ce0e0c3356,
            )?;
            let create = if s.kind == WINDOW {
                interop.vt().window
            } else {
                interop.vt().monitor
            };
            let item = Com::<Item>::out(|out| {
                create(
                    interop.0,
                    s.id as P,
                    &GUID::from_u128(0x79c3f95b_31f7_4ec2_a464_632ef5d30760),
                    out,
                )
            })?;
            let mut size = Size::default();
            (item.vt().size)(item.0, &mut size).ok()?;
            let (mut device, mut ctx) = (None, None);
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                None,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut ctx),
            )?;
            let device = device.ok_or(HRESULT::empty())?;
            let ctx = ctx.ok_or(HRESULT::empty())?;
            let dxgi = IDXGIDevice::query(device.as_raw())?;
            // Older D3D11 installations may lack the WinRT interop export.
            let module: Vec<_> = "d3d11.dll".encode_utf16().chain([0]).collect();
            let dll = GetModuleHandleW(Some(PCWSTR(module.as_ptr())))?;
            let proc = GetProcAddress(
                dll,
                PCSTR(c"CreateDirect3D11DeviceFromDXGIDevice".as_ptr().cast()),
            )
            .ok_or(HRESULT::empty())?;
            let wrap: Out = mem::transmute(proc);
            let inspectable = Com::<IInspectable_Vtbl>::out(|out| wrap(dxgi.as_raw(), out))?;
            let win_device =
                inspectable.query::<IInspectable_Vtbl>(0xa37624ab_8d5f_4650_9d3e_9eae3d9bc670)?;
            let factory = factory::<Factory>(
                "Windows.Graphics.Capture.Direct3D11CaptureFramePool",
                0x589b103f_6bbc_5df5_a991_02e28b3b66d5,
            )?;
            let pool = Com::<Pool>::out(|out| {
                (factory.vt().create)(
                    factory.0,
                    win_device.0,
                    DXGI_FORMAT_B8G8R8A8_UNORM.0,
                    2,
                    size,
                    out,
                )
            })?;
            let session = Com::<Session>::out(|out| (pool.vt().session)(pool.0, item.0, out))?;
            match session.query::<Cursor>(0x2c39ae40_7d2e_5044_804e_8b6799d4cf9e) {
                Ok(c) => (c.vt().set)(c.0, cursor).ok()?,
                Err(e) if !cursor => return Err(e),
                _ => {}
            }
            (session.vt().start)(session.0).ok()?;
            Ok(Self {
                session,
                pool,
                win_device,
                device,
                ctx,
                staging: None,
                size,
                _apartment: apartment,
            })
        }
        pub(super) unsafe fn read(
            &mut self,
            crop: [u32; 4],
            limits: [u32; 2],
        ) -> Result<Option<Image>, HRESULT> {
            let mut p = ptr::null_mut();
            (self.pool.vt().next)(self.pool.0, &mut p).ok()?;
            if p.is_null() {
                return Ok(None);
            }
            let frame = Com::<Frame>::owned(p)?;
            let mut size = Size::default();
            (frame.vt().size)(frame.0, &mut size).ok()?;
            if size != self.size {
                frame.close();
                drop(frame);
                (self.pool.vt().recreate)(
                    self.pool.0,
                    self.win_device.0,
                    DXGI_FORMAT_B8G8R8A8_UNORM.0,
                    2,
                    size,
                )
                .ok()?;
                self.size = size;
                return Ok(None);
            }
            let surface = Com::<IInspectable_Vtbl>::out(|out| (frame.vt().surface)(frame.0, out))?;
            let access = surface.query::<Access>(0xa9b3d012_3df2_4ee3_b8d1_8695f457d3c1)?;
            let mut raw = ptr::null_mut();
            (access.vt().texture)(access.0, &ID3D11Texture2D::IID, &mut raw).ok()?;
            let texture = ID3D11Texture2D::from_raw(raw)?;
            let [x, y, w, h] = crop;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            texture.GetDesc(&mut desc);
            if x + w > desc.Width
                || y + h > desc.Height
                || x + w > size.w as u32
                || y + h > size.h as u32
            {
                return Err(HRESULT::empty());
            }
            if self.staging.as_ref().is_none_or(|(sz, _)| *sz != [w, h]) {
                let mut out = None;
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: w,
                    Height: h,
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    MiscFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    ..desc
                };
                self.device.CreateTexture2D(&desc, None, Some(&mut out))?;
                self.staging = Some(([w, h], out.ok_or(HRESULT::empty())?));
            }
            let staging = self.staging.as_ref().unwrap().1.as_ID3D11Resource();
            let region = D3D11_BOX {
                left: x,
                top: y,
                front: 0,
                right: x + w,
                bottom: y + h,
                back: 1,
            };
            self.ctx.CopySubresourceRegion(
                staging,
                0,
                0,
                0,
                0,
                texture.as_ID3D11Resource(),
                0,
                Some(&region),
            );
            frame.close();
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx
                .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let stride = mapped.RowPitch as usize;
            let bytes = slice::from_raw_parts(
                mapped.pData.cast::<u8>(),
                stride * (h as usize - 1) + w as usize * 4,
            );
            let packed = pack(
                bytes,
                stride,
                [0, 0, w, h],
                limits,
                PixelFormat::BGRA,
                false,
            );
            self.ctx.Unmap(staging, 0);
            packed.map(Some).map_err(|_| HRESULT::empty())
        }
    }
}

pub(super) fn capture(c: &Capture) -> Result<(), String> {
    unsafe {
        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let hwnd = HWND(c.opts.source_id as _);
        let mut s = if c.opts.kind == WINDOW {
            window(hwnd)
        } else {
            monitor(HMONITOR(c.opts.source_id as _))
        }
        .ok_or("the selected Windows source is unavailable")?;
        if c.opts.exclude_self && s.kind == WINDOW && s.pid == std::process::id() {
            return Err("the selected window belongs to the excluded process".into());
        }
        let filter = c.opts.exclude_self && s.kind == DISPLAY;
        let mut exclusions = Exclusions::default();
        let fallback_mask = if filter {
            exclusions.refresh()?
        } else {
            Vec::new()
        };
        let mut wgc = if fallback_mask.is_empty() {
            match wgc::Reader::new(&s, c.opts.show_cursor) {
                Ok(reader) => Some(reader),
                Err(e) if e.0 as u32 == 0x80070005 => {
                    return Err("Windows denied screen capture access".into())
                }
                Err(_) => None,
            }
        } else {
            None
        };
        let mut gdi = None;
        while c.active() {
            let next = Instant::now() + c.interval();
            if s.kind == WINDOW {
                let mut pid = 0;
                if GetWindowThreadProcessId(hwnd, Some(&mut pid)) == 0
                    || pid != s.pid
                    || !IsWindowVisible(hwnd).as_bool()
                    || IsIconic(hwnd).as_bool()
                {
                    return Err("the selected window has closed or is no longer visible".into());
                }
                s.bounds = coords(
                    bounds(hwnd).ok_or("the selected window has closed")?,
                    s.scale,
                );
            } else {
                let current =
                    monitor(HMONITOR(s.id as _)).ok_or("the selected monitor has disconnected")?;
                s.bounds = current.bounds;
                s.scale = current.scale;
            }
            let crop = c.crop(s.bounds, s.scale)?;
            let previously_protected = exclusions.held.len();
            let mut hidden = if filter {
                exclusions.refresh()?
            } else {
                Vec::new()
            };
            // A window that cannot use display affinity needs a synchronous
            // GDI frame, so its mask and the pixels refer to the same capture.
            if !hidden.is_empty() || previously_protected != exclusions.held.len() {
                wgc = None;
            }
            let mut image = None;
            if let Some(reader) = wgc.as_mut() {
                match reader.read(crop, c.limits()) {
                    Ok(frame) => image = frame,
                    Err(e) if e.0 as u32 == 0x80070005 => {
                        return Err("Windows denied screen capture access".into())
                    }
                    Err(e) if e.0 as u32 == 0x80000013 => {
                        return Err("Windows ended screen sharing".into())
                    }
                    Err(_) => wgc = None,
                }
            }
            if wgc.is_none() {
                if gdi.is_none() {
                    gdi = Some(GdiReader::new()?);
                }
                image = Some(gdi.as_mut().unwrap().read(
                    &s,
                    crop,
                    c.limits(),
                    false,
                    c.opts.show_cursor,
                )?);
            }
            if let Some(mut image) = image {
                if filter {
                    let protected = exclusions.held.len();
                    hidden.extend(exclusions.refresh()?);
                    if protected != exclusions.held.len() {
                        // This queued frame may predate the new window's affinity.
                        wgc = None;
                        continue;
                    }
                    mask(&mut image, &s, crop, &hidden);
                }
                c.frame(&image);
            }
            thread::park_timeout(next.saturating_duration_since(Instant::now()));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn windows_desktop_enum_and_crop_box_math() {
        let b = [-800., 100., 800., 600.];
        assert_eq!(
            worker::crop_box_for_region(b, 1.5, [-8., 549., 109., 99.]),
            Some([0, 824, 152, 76])
        );
        assert!(worker::crop_box_for_region(b, 1., [796., 0., 40., 40.]).is_none());
        assert!(visible(true, false, 0, 0));
        for v in [
            (false, false, 0, 0),
            (true, true, 0, 0),
            (true, false, 128, 0),
            (true, false, 0, 1),
        ] {
            assert!(!visible(v.0, v.1, v.2, v.3));
        }
        unsafe {
            let mut reader = GdiReader::new().unwrap();
            let old = reader.select(2, 2).unwrap();
            let black = sys::BitBlt(reader.dc, 0, 0, 2, 1, reader.dc, 0, 0, 0x00000042);
            let white = sys::BitBlt(reader.dc, 0, 1, 2, 1, reader.dc, 0, 0, 0x00ff0062);
            sys::SelectObject(reader.dc, old);
            assert!(black.as_bool() && white.as_bool());
            let image = reader.read_pixels([0, 0, 2, 2], [320, 180], true).unwrap();
            assert_eq!(
                image.bytes[..4],
                [0, 0, 0, 255],
                "top-down DIB starts with the black row"
            );
            assert_eq!(
                image.bytes[8..12],
                [255, 255, 255, 255],
                "white row must be second"
            );
        }
        let bytes = [
            1, 2, 3, 0, 4, 5, 6, 0, 0xee, 0xee, 0xee, 0xee, 7, 8, 9, 0, 10, 11, 12, 0,
        ];
        let image = pack(
            &bytes,
            12,
            [0, 0, 2, 2],
            [320, 180],
            PixelFormat::BGRX,
            true,
        )
        .unwrap();
        assert_eq!(
            image.bytes,
            [3, 2, 1, 255, 6, 5, 4, 255, 9, 8, 7, 255, 12, 11, 10, 255]
        );
    }
}
