//! Store entrypoint for the Desk Link server domain.
#![forbid(unsafe_code)]
pub mod encoder;
pub mod fleet_auth;
pub mod server;
pub mod wire;

use encoder::{EncodeError, EncodeInput, HwH264Encoder, HwH264SubmitBackend, VideoEncoder};
use host::surface::{abs_to_px, WmFrameSnapshot, WmInputEvent, WM_EV_KEY, WM_EV_POINTER_BUTTON, WM_EV_POINTER_MOVE, WM_EV_SCROLL};
use makepados_host_api as host;
use server::{DeskLinkServer, DesktopBackend, FrameReady, NO_ENCODER};
use std::fs;
use std::sync::Arc;

/// The image's hardware H.264 encoder, whichever the machine has.
struct HostHwBackend(host::HwEncCaps);

impl HwH264SubmitBackend for HostHwBackend {
    fn name(&self) -> &str {
        &self.0.name
    }

    fn codec(&self) -> u8 {
        if self.0.is_hevc { wire::pref::HEVC } else { wire::pref::H264 }
    }

    fn kbps(&self) -> u32 {
        self.0.nominal_kbps
    }

    fn supports_zero_copy_surface(&self) -> bool {
        self.0.zero_copy_surface
    }

    fn encode_frame(
        &mut self,
        input: EncodeInput<'_>,
        width: u32,
        height: u32,
        force_key: bool,
        out: &mut Vec<u8>,
    ) -> Result<(bool, usize), EncodeError> {
        let (call, done) = match input {
            EncodeInput::CpuRgbx(rgbx) => ("mkp_hwenc_encode_frame", host::hwenc_encode_frame(rgbx, width, height, force_key, out)),
            EncodeInput::ZeroCopySurface { handle, stride_bytes, format } => {
                ("mkp_hwenc_encode_surface", host::hwenc_encode_surface(handle, stride_bytes, format.code(), width, height, force_key, out))
            }
        };
        done.map_err(|errno| match errno {
            // No new frame, or a resize in flight.
            -11 => EncodeError::Skipped,
            _ => EncodeError::Failed(format!("{call} errno {errno}")),
        })
    }
}

struct Desktop {
    width: u32,
    height: u32,
    server_name: String,
}

impl Desktop {
    fn inject(&self, kind: u32, a: i32, b: i32, mods: u8) {
        let ev = WmInputEvent::new(kind, a, b, u32::from(mods));
        while !host::should_stop() {
            match host::input_inject(&ev) {
                0 => return,
                -11 => std::thread::sleep(std::time::Duration::from_millis(1)),
                errno => {
                    eprintln!("desklink: window manager rejected input: {errno}");
                    return;
                }
            }
        }
    }
}

impl DesktopBackend for Desktop {
    fn screen_size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn wait_frame(&self, last: u64, timeout_ms: u32, pixels: &mut Vec<u32>) -> Option<FrameReady> {
        pixels.resize(self.width as usize * self.height as usize, 0);
        let mut meta = WmFrameSnapshot::default();
        if host::wait_frame(last, timeout_ms, &mut meta, pixels) != 1 {
            return None;
        }
        Some(FrameReady {
            seq: meta.frame_seq,
            built_ns: meta.built_ns,
            cursor: (meta.cursor_x, meta.cursor_y, meta.cursor_shape, meta.cursor_visible != 0),
        })
    }

    fn inject_pointer(&self, x: u16, y: u16, mods: u8) {
        self.inject(WM_EV_POINTER_MOVE, abs_to_px(i32::from(x), self.width), abs_to_px(i32::from(y), self.height), mods);
    }
    fn inject_button(&self, down: bool, button: u8, mods: u8) {
        self.inject(WM_EV_POINTER_BUTTON, i32::from(button), i32::from(down), mods);
    }
    fn inject_key(&self, down: bool, keycode: u32, mods: u8) {
        self.inject(WM_EV_KEY, keycode as i32, i32::from(down), mods);
    }
    fn inject_scroll(&self, dx: i32, dy: i32, mods: u8) {
        self.inject(WM_EV_SCROLL, dx, dy, mods);
    }
    fn clock_ns(&self) -> u64 {
        host::monotonic_ns()
    }
    fn wall_secs(&self) -> u64 {
        host::wall_clock_secs()
    }
    fn random32(&self) -> [u8; 32] {
        let mut out = [0; 32];
        host::fill_random(&mut out);
        out
    }
    fn should_stop(&self) -> bool {
        host::should_stop()
    }
    fn server_name(&self) -> &str {
        &self.server_name
    }
    fn create_encoder(&self, width: u32, height: u32) -> Result<Box<dyn VideoEncoder>, String> {
        let caps = host::hwenc_caps().ok_or(NO_ENCODER)?;
        Ok(Box::new(HwH264Encoder::new(width, height, HostHwBackend(caps))?))
    }
}

fn run() -> Result<(), String> {
    let read = |file: &str| fs::read_to_string(format!("/etc/fleet/{file}")).map_err(|e| format!("reading {file}: {e}"));
    let key_hex = read("id.key")?;
    let cred_text = read("id.cred")?;
    let root_pub = read("root.pub")?;
    let common_name = fleet_auth::credential_name(&cred_text).unwrap_or("makepados");
    let mut auth = fleet_auth::FleetServerAuth::load_from_store_paths(
        &key_hex,
        &cred_text,
        &root_pub,
        common_name,
        Some([10, 0, 2, 2]),
        false,
    )?;
    match fs::read_to_string("/etc/fleet/revoked") {
        Ok(revoked) => auth.set_revoked(&revoked),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("reading revoked: {e}")),
    }
    let server_name = auth.node_name().to_string();
    let (width, height) = host::screen_info();
    DeskLinkServer::new(Arc::new(Desktop { width, height, server_name }), auth).serve().map_err(|e| e.to_string())
}

pub fn main() {
    if let Err(e) = run() {
        eprintln!("desklink: {e}");
    }
}
