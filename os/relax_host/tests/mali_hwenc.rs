//! The Rigol's desktop encoder (`src/mali_video_bridge.rs`) over frames the Mali worker
//! publishes (`src/wm_scanout.rs`), without the resident JIT or its allocator.
#![cfg(feature = "gpu-mali")]

pub mod domain {
    pub fn relax_domain_base() -> u64 { 0 }
}

/// The native allocator has no heap phases.
pub mod zone_alloc {
    pub struct Kept;
    pub fn kept() -> Kept { Kept }
}

pub fn register_host_symbol(name: &str, address: usize) -> bool {
    name.starts_with("mkp_hwenc_") && address != 0
}

#[path = "../src/hwenc_bridge.rs"]
pub mod hwenc_bridge;
#[path = "../src/wm_authority.rs"]
pub mod wm_authority;
#[path = "../src/wm_scanout.rs"]
pub mod wm_scanout;
#[path = "../src/mali_video_bridge.rs"]
pub mod mali_video_bridge;

use hwenc_bridge::{HwEncProvider, HwEncSurface, FORMAT_BGRA8888, FORMAT_NV12, KIND_RK3399_VEPU};
use makepad_os_core::abi::H264EncodeRequest;
use mali_video_bridge::{DesktopEncoder, H264Engine};
use std::sync::{atomic::{AtomicBool, Ordering}, Arc, Mutex};
use wm_scanout::{DesktopFrame, DesktopScanout};

const WM: u64 = 0x5000_0000;
const SCOPE: u64 = 0x4000_0000;
/// A window size whose rows are not a whole number of cache lines, and a height that ends
/// inside a macroblock.
const W: u32 = 1708;
const H: u32 = 56;
const STRIDE: u32 = 6848;
const PA: u64 = 0x8000_0000;

/// The kernel's encoder: remembers what it was asked and answers with a marked stream.
#[derive(Clone)]
struct Engine {
    scanout: &'static DesktopScanout,
    up: Arc<AtomicBool>,
    asked: Arc<Mutex<Vec<H264EncodeRequest>>>,
    answer: Arc<Mutex<Result<bool, i32>>>,
}

impl H264Engine for Engine {
    fn is_up(&self) -> bool { self.up.load(Ordering::Relaxed) }

    fn encode(&mut self, request: &H264EncodeRequest, out: &mut [u8]) -> Result<(usize, bool), i32> {
        assert!(self.scanout.is_reading(request.dma), "the frame is held while the hardware reads it");
        assert!(!self.scanout.begin_draw(request.dma), "the worker may not draw into it");
        self.asked.lock().unwrap().push(*request);
        let key = (*self.answer.lock().unwrap())?;
        let unit = [0, 0, 0, 1, if key { 0x67 } else { 0x41 }];
        out[..unit.len()].copy_from_slice(&unit);
        Ok((unit.len(), key))
    }
}

fn setup() -> (&'static DesktopScanout, Engine, DesktopEncoder<Engine>) {
    let scanout: &'static DesktopScanout = Box::leak(Box::new(DesktopScanout::new()));
    let engine = Engine { scanout, up: Arc::new(AtomicBool::new(true)), asked: Arc::default(), answer: Arc::new(Mutex::new(Ok(true))) };
    (scanout, engine.clone(), DesktopEncoder::new(scanout, engine, |owner| owner == WM))
}

fn frame(frame: u64) -> DesktopFrame {
    DesktopFrame { pa: PA, va: 0, len: (STRIDE * H) as usize, width: W, height: H, stride_bytes: STRIDE, frame, present_ns: frame * 16_666_667 }
}

fn desktop(handle: u64, format: u32, [width, height]: [u32; 2]) -> HwEncSurface {
    HwEncSurface { handle, stride_bytes: 0, format, width, height, bitrate_kbps: 9_000 }
}

#[test]
fn the_encoder_is_offered_while_the_hardware_and_a_desktop_head_are_up() {
    let (scanout, engine, enc) = setup();
    assert_eq!(enc.caps(), None);
    scanout.set_size(Some([W, H]));
    let caps = enc.caps().expect("a desktop head is up");
    assert_eq!((caps.name, caps.kind), ("RK3399 VEPU H.264 (hardware)", KIND_RK3399_VEPU));
    assert_eq!((caps.fixed_size, caps.zero_copy_surface, caps.is_hevc), (Some([W, H]), true, false));
    // Nothing stands in for hardware that is absent or gave up.
    engine.up.store(false, Ordering::Relaxed);
    assert_eq!(enc.caps(), None);
    engine.up.store(true, Ordering::Relaxed);
    scanout.set_size(None);
    assert_eq!(enc.caps(), None);
}

#[test]
fn the_wm_alone_encodes_the_published_frame_in_place() {
    let (scanout, engine, mut enc) = setup();
    let mut out = Vec::new();
    let surface = desktop(0, FORMAT_BGRA8888, [W, H]);
    // Nothing drawn yet: the stream skips the picture.
    assert_eq!(enc.encode_surface(WM, surface, false, &mut out), Err(-11));
    scanout.publish(frame(1));
    // The scope, another handle or another format never read the desktop.
    assert_eq!(enc.encode_surface(SCOPE, surface, false, &mut out), Err(-1));
    assert_eq!(enc.encode_surface(WM, desktop(5, FORMAT_BGRA8888, [W, H]), false, &mut out), Err(-1));
    assert_eq!(enc.encode_surface(WM, desktop(0, FORMAT_NV12, [W, H]), false, &mut out), Err(-95));
    // A size the published frame does not have (a resize in flight) waits.
    assert_eq!(enc.encode_surface(WM, desktop(0, FORMAT_BGRA8888, [W, H / 2]), false, &mut out), Err(-11));
    // A caller's own pixels are not in DMA memory.
    assert_eq!(enc.encode_rgbx(&vec![0; (W * H) as usize], W, H, true, &mut out), Err(-95));
    // While another read holds the frame the picture is skipped, not waited for.
    let held = scanout.try_read().unwrap();
    assert_eq!(enc.encode_surface(WM, surface, false, &mut out), Err(-11));
    drop(held);
    assert!(engine.asked.lock().unwrap().is_empty() && out.is_empty());

    assert_eq!(enc.encode_surface(WM, surface, true, &mut out), Ok(true));
    assert_eq!(out, [0, 0, 0, 1, 0x67]);
    let asked = H264EncodeRequest { dma: PA, stride_bytes: STRIDE, width: W, height: H, kbps: 9_000, force_key: 1, reserved: 0 };
    assert_eq!(engine.asked.lock().unwrap().pop(), Some(asked));
    // The worker may draw into the buffer again.
    assert!(!scanout.is_reading(PA));
}

#[test]
fn a_hardware_error_reaches_the_caller_and_lets_go_of_the_frame() {
    let (scanout, engine, mut enc) = setup();
    let mut out = Vec::new();
    let surface = desktop(0, FORMAT_BGRA8888, [W, H]);
    for errno in [-5, -11, -19, -28] {
        scanout.publish(frame(1));
        *engine.answer.lock().unwrap() = Err(errno);
        assert_eq!(enc.encode_surface(WM, surface, false, &mut out), Err(errno));
        assert!(out.is_empty() && !scanout.is_reading(PA));
    }
    *engine.answer.lock().unwrap() = Ok(false);
    scanout.publish(frame(2));
    assert_eq!(enc.encode_surface(WM, surface, false, &mut out), Ok(false));
    assert_eq!(out, [0, 0, 0, 1, 0x41]);
    assert_eq!(engine.asked.lock().unwrap().pop().map(|r| r.force_key), Some(0));
}
