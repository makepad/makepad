//! Desk Link for a firmware display, once the machine has a hardware video encoder to serve it
//! with: until then `start` declines, and nothing is copied for viewers that cannot come.
//! Keep the encoder and all socket operations off the presentation thread.
#![forbid(unsafe_code)]

use makepad_lock_free::{triple_buffer, Reader, Writer};
use makepad_os_core::abi::{KernelPalTable, PixelFormat};
use makepad_os_relax_host::hw_aes;
use makepad_os_desklink::{
    fleet_auth::{credential_name, FleetServerAuth},
    server::{DeskLinkServer, DesktopBackend, FrameReady, GcmBackends, NO_ENCODER},
};
use std::fs;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

#[derive(Clone, Default)]
struct Picture {
    seq: u64,
    built_ns: u64,
    pixels: Vec<u8>,
    source: [usize; 2],
    rect: [usize; 4],
    progress: u16,
    status: String,
    error: bool,
}

struct Display {
    pal: &'static KernelPalTable,
    name: String,
    size: (u32, u32),
    reader: Mutex<(Reader<Picture>, Vec<usize>)>,
    writer: Mutex<Writer<Picture>>,
    signal: AtomicU32,
    sequence: AtomicU64,
    pointer: AtomicU32,
}

static DISPLAY: OnceLock<Arc<Display>> = OnceLock::new();

fn commit(fill: impl FnOnce(&mut Picture)) {
    let Some(display) = DISPLAY.get() else { return };
    // The other producer holds it for one copy of its picture, and a viewer never does. Every
    // picture counts: a still screen sends no other one to make up for it.
    let mut writer = display.writer.lock().unwrap_or_else(|e| e.into_inner());
    writer.update(|frame| {
        fill(frame);
        frame.built_ns = (display.pal.monotonic_ns)();
        frame.seq = display.sequence.fetch_add(1, Ordering::Relaxed) + 1;
    });
    display.signal.fetch_add(1, Ordering::Release);
    (display.pal.futex_wake)(display.signal.as_ptr(), u32::MAX);
}

pub fn splash(progress: u16, status: &str, error: bool) {
    commit(|frame| {
        frame.pixels.clear();
        frame.progress = progress;
        frame.status.clear();
        frame.status.push_str(status);
        frame.error = error;
    });
}

/// One copy of the small source surface in RAM. The display worker
/// never reads back from the write-combined PCI aperture.
pub fn publish(src: &[u8], pitch: usize, sw: usize, sh: usize, rect: [usize; 4]) {
    commit(|frame| {
        frame.rect = rect;
        frame.source = [sw, sh];
        frame.pixels.resize(sw * sh * 4, 0);
        for (row, input) in frame.pixels.chunks_exact_mut(sw * 4).zip(src.chunks_exact(pitch)) {
            row.copy_from_slice(&input[..sw * 4]);
        }
    });
}

impl Picture {
    fn render(&self, display: &Display, pixels: &mut Vec<u32>, columns: &mut Vec<usize>) {
        let [sw, sh] = self.source;
        let [left, top, w, h] = self.rect;
        let fb = &display.pal.fb;
        let (dw, dh) = (display.size.0 as usize, display.size.1 as usize);
        pixels.resize(dw * dh, 0);
        if self.pixels.is_empty() {
            let info = makepad_os_core::abi::FramebufferInfo {
                format: PixelFormat::Bgrx8888 as u32, width: dw as u32, height: dh as u32, stride_pixels: dw as u32,
                size: (pixels.len() * 4) as u64, ..*fb
            };
            makepad_os_core::boot_splash::draw_full(pixels, &info, self.progress, &self.status, self.error);
            return;
        }
        let (fw, fh) = (fb.width as usize, fb.height as usize);
        let swap = PixelFormat::from_u32(fb.format) == PixelFormat::Rgbx8888;
        let rgbx = |&[a, g, b, _]: &[u8; 4]| {
            u32::from_le_bytes(if swap { [b, g, a, 0] } else { [a, g, b, 0] })
        };
        let (source, _) = self.pixels.as_chunks::<4>();
        if (sw, sh) == (dw, dh) && (w, h) == (fw, fh) && (fw, fh) == (dw, dh) {
            for (out, pixel) in pixels.iter_mut().zip(source) { *out = rgbx(pixel) }
            return;
        }
        // Software GOP only. Preserve the integer rounding of firmware present
        // and pointer injection, computing each column once per frame.
        let x0 = (left * dw).div_ceil(fw);
        let x1 = ((left + w) * dw).div_ceil(fw);
        let y0 = (top * dh).div_ceil(fh);
        let y1 = ((top + h) * dh).div_ceil(fh);
        columns.clear();
        columns.extend((x0..x1).map(|x| (x * fw / dw - left) * sw / w));
        pixels[..y0 * dw].fill(0);
        pixels[y1 * dw..].fill(0);
        let mut previous = None;
        for y in y0..y1 {
            let sy = (y * fh / dh - top) * sh / h;
            let at = y * dw;
            if previous == Some(sy) {
                pixels.copy_within(at - dw..at, at);
                continue;
            }
            previous = Some(sy);
            let input = &source[sy * sw..][..sw];
            let row = &mut pixels[at..][..dw];
            row[..x0].fill(0);
            row[x1..].fill(0);
            for (out, &x) in row[x0..x1].iter_mut().zip(columns.iter()) { *out = rgbx(&input[x]) }
        }
    }
}

impl DesktopBackend for Display {
    fn screen_size(&self) -> (u32, u32) { self.size }
    fn server_name(&self) -> &str { &self.name }
    fn should_stop(&self) -> bool { false }
    fn clock_ns(&self) -> u64 { (self.pal.monotonic_ns)() }
    fn wall_secs(&self) -> u64 { (self.pal.wall_clock_secs)() }
    fn random32(&self) -> [u8; 32] {
        let mut bytes = [0; 32];
        assert_eq!((self.pal.getrandom)(bytes.as_mut_ptr(), bytes.len()), bytes.len());
        bytes
    }

    fn gcm_backends(&self) -> GcmBackends { (hw_aes::gcm_backend(), hw_aes::gcm_backend()) }

    fn wait_frame(&self, last: u64, timeout_ms: u32, pixels: &mut Vec<u32>) -> Option<FrameReady> {
        let signal = self.signal.load(Ordering::Acquire);
        if signal == last as u32 && timeout_ms != 0 {
            (self.pal.futex_wait)(self.signal.as_ptr(), signal, i64::from(timeout_ms) * 1_000_000);
        }
        let mut reader = self.reader.lock().unwrap_or_else(|e| e.into_inner());
        let (reader, columns) = &mut *reader;
        let frame = reader.latest();
        if frame.seq == 0 || last == frame.seq { return None; }
        frame.render(self, pixels, columns);
        Some(FrameReady { seq: frame.seq, built_ns: frame.built_ns, cursor: (0, 0, 0, false) })
    }

    fn inject_pointer(&self, x: u16, y: u16, mods: u8) {
        self.pointer.store(u32::from(x) | (u32::from(y) << 16), Ordering::Release);
        crate::hal_nv::inject_pointer(self.pal.fb.width, self.pal.fb.height, x, y, mods);
    }
    fn live_cursor(&self) -> Option<(u16, u16, u8, bool)> {
        let xy = self.pointer.load(Ordering::Acquire);
        Some((xy as u16, (xy >> 16) as u16, 1, true))
    }
    fn inject_button(&self, down: bool, button: u8, mods: u8) { crate::hal_nv::inject_button(down, button, mods); }
    fn inject_key(&self, down: bool, keycode: u32, mods: u8) { crate::hal_nv::inject_key(down, keycode, mods); }
    fn inject_scroll(&self, dx: i32, dy: i32, mods: u8) { crate::hal_nv::inject_scroll(dx, dy, mods); }
}

pub fn start(pal: &'static KernelPalTable) -> Result<(), String> {
    if makepad_os_relax_host::hwenc_bridge::caps().is_none() {
        return Err(NO_ENCODER.into());
    }
    let read = |file: &str| fs::read_to_string(format!("/etc/fleet/{file}"));
    let cred = match read("id.cred") {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.to_string()),
    };
    let common = credential_name(&cred).ok_or("invalid node identity")?;
    let key = read("id.key").map_err(|e| e.to_string())?;
    let root = read("root.pub").map_err(|e| e.to_string())?;
    // The x86 kernel preserves the real client's IP. Require the exact
    // address from the viewer credential even in a translated guest.
    let mut auth = FleetServerAuth::load_from_store_paths(&key, &cred, &root, common, None, false)?;
    match read("revoked") {
        Ok(text) => auth.set_revoked(&text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.to_string()),
    }
    // The firmware's aspect ratio, at a size H.264 level 5.2 holds: whole chroma pairs and a
    // width aligned to four pixels.
    let (mut width, mut height) = (pal.fb.width & !3, pal.fb.height & !1);
    while width.div_ceil(16) * height.div_ceil(16) > 36_864 {
        width = (width / 2) & !3;
        height = (height / 2) & !1;
    }
    if width == 0 || height == 0 {
        return Err("the firmware display has no size".into());
    }
    let (writer, reader) = triple_buffer(Picture::default());
    let display = Arc::new(Display { pal, name: auth.node_name().into(), size: (width, height),
        reader: Mutex::new((reader, Vec::new())), writer: Mutex::new(writer), signal: AtomicU32::new(0),
        sequence: AtomicU64::new(0), pointer: AtomicU32::new(0x8000_8000) });
    DISPLAY.set(display.clone()).map_err(|_| "duplicate firmware display")?;
    std::thread::Builder::new().name("desklink".into()).spawn(move || {
        println!("[desklink] firmware display {width}x{height}");
        if let Err(e) = DeskLinkServer::new(display, auth).serve() {
            eprintln!("[desklink] stopped: {e}");
        }
    }).map_err(|e| e.to_string())?;
    Ok(())
}
