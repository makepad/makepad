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
use makepad_os_desklink::h264_ipcm::H264IpcmEncoder;
use mali_video_bridge::{DesktopEncoder, FrameSource};
use wm_scanout::{DesktopFrame, DesktopScanout};

const WM: u64 = 0x5000_0000;
const SCOPE: u64 = 0x4000_0000;
const W: u32 = 64;
const H: u32 = 32;
/// Rows padded past the picture, as a GPU target may be.
const STRIDE: u32 = W * 4 + 64;

/// One desktop buffer in "DMA" memory, named by its bus address.
struct Ram {
    pa: u64,
    bytes: Vec<u8>,
}

impl FrameSource for Ram {
    fn read(&self, frame: &DesktopFrame, out: &mut [u8]) {
        assert_eq!(frame.pa, self.pa, "the encoder reads the published buffer");
        let row = frame.width as usize * 4;
        for (y, dst) in out.chunks_exact_mut(row).enumerate() {
            let at = y * frame.stride_bytes as usize;
            dst.copy_from_slice(&self.bytes[at..at + row]);
        }
    }
}

/// A BGRA picture with padded rows, and the same pixels as `0x00RRGGBB` words.
fn picture(seed: u8) -> (Vec<u8>, Vec<u32>) {
    let mut bytes = vec![0xEE; (STRIDE * H) as usize];
    let mut rgbx = Vec::new();
    for y in 0..H {
        for x in 0..W {
            let [b, g, r] = [x as u8 * 4, y as u8 * 8, seed.wrapping_add((x ^ y) as u8)];
            let at = (y * STRIDE + x * 4) as usize;
            // Alpha is not part of the picture.
            bytes[at..at + 4].copy_from_slice(&[b, g, r, 0x7F]);
            rgbx.push(u32::from(r) << 16 | u32::from(g) << 8 | u32::from(b));
        }
    }
    (bytes, rgbx)
}

fn frame(pa: u64, frame: u64) -> DesktopFrame {
    DesktopFrame { pa, va: 0, len: (STRIDE * H) as usize, width: W, height: H, stride_bytes: STRIDE, frame, present_ns: frame * 16_666_667 }
}

fn desktop(handle: u64, format: u32, [width, height]: [u32; 2]) -> HwEncSurface {
    HwEncSurface { handle, stride_bytes: 0, format, width, height, bitrate_kbps: 0 }
}

#[test]
fn the_desktop_encodes_for_the_wm_alone_from_the_published_frame() {
    let scanout: &'static DesktopScanout = Box::leak(Box::new(DesktopScanout::new()));
    let (bytes, rgbx) = picture(3);
    let mut enc = DesktopEncoder::new(scanout, Ram { pa: 0x8000_0000, bytes }, |owner| owner == WM);
    let mut out = Vec::new();

    // No desktop head: no encoder to offer.
    assert_eq!(enc.caps(), None);
    scanout.set_size(Some([W, H]));
    let caps = enc.caps().expect("a desktop head is up");
    assert_eq!((caps.kind, caps.fixed_size, caps.zero_copy_surface, caps.is_hevc), (KIND_RK3399_VEPU, Some([W, H]), true, false));

    let surface = desktop(0, FORMAT_BGRA8888, [W, H]);
    // Nothing drawn yet: the stream skips the picture.
    assert_eq!(enc.encode_surface(WM, surface, false, &mut out), Err(-11));
    scanout.publish(frame(0x8000_0000, 1));
    // The scope, another handle or another format never read the desktop.
    assert_eq!(enc.encode_surface(SCOPE, surface, false, &mut out), Err(-1));
    assert_eq!(enc.encode_surface(WM, desktop(5, FORMAT_BGRA8888, [W, H]), false, &mut out), Err(-1));
    assert_eq!(enc.encode_surface(WM, desktop(0, FORMAT_NV12, [W, H]), false, &mut out), Err(-95));
    // A size the published frame does not have (a resize in flight) waits.
    assert_eq!(enc.encode_surface(WM, desktop(0, FORMAT_BGRA8888, [W, H / 2]), false, &mut out), Err(-11));

    // The WM's first picture is a keyframe of exactly the published pixels, Annex-B.
    assert_eq!(enc.encode_surface(WM, surface, false, &mut out), Ok(true));
    let mut reference = H264IpcmEncoder::new(W, H).unwrap();
    let mut expected = Vec::new();
    assert!(reference.encode_frame(&rgbx, false, &mut expected).0);
    assert!(out.starts_with(&[0, 0, 0, 1]) && out[4] & 0x1F == 7, "SPS first");
    assert_eq!(out, expected);
    // The read let go of the buffer: the worker may draw into it again.
    assert!(!scanout.is_reading(0x8000_0000));
    assert!(scanout.try_read().is_some());

    // The same picture again: a P picture of skipped macroblocks, much smaller.
    assert_eq!(enc.encode_surface(WM, surface, false, &mut out), Ok(false));
    reference.encode_frame(&rgbx, false, &mut expected);
    assert_eq!(out, expected);
    assert!(out.len() < 64);
    // A requested keyframe is one.
    assert_eq!(enc.encode_surface(WM, surface, true, &mut out), Ok(true));

    // While another read holds the frame the picture is skipped, not waited for.
    let held = scanout.try_read().unwrap();
    assert_eq!(enc.encode_surface(WM, surface, false, &mut out), Err(-11));
    drop(held);
    assert_eq!(enc.encode_surface(WM, surface, false, &mut out), Ok(false));

    // The head closed: no encoder, nothing to read.
    scanout.set_size(None);
    scanout.withdraw();
    assert_eq!(enc.caps(), None);
    assert_eq!(enc.encode_surface(WM, surface, false, &mut out), Err(-11));
}

#[test]
fn caller_pictures_keep_their_own_references() {
    let scanout: &'static DesktopScanout = Box::leak(Box::new(DesktopScanout::new()));
    let (bytes, rgbx) = picture(9);
    let mut enc = DesktopEncoder::new(scanout, Ram { pa: 0x9000_0000, bytes }, |owner| owner == WM);
    scanout.set_size(Some([W, H]));
    scanout.publish(frame(0x9000_0000, 1));
    let mut out = Vec::new();
    let surface = desktop(0, FORMAT_BGRA8888, [W, H]);
    assert_eq!(enc.encode_surface(WM, surface, false, &mut out), Ok(true));
    // Another stream's own pixels start their own keyframe, and leave the desktop's alone.
    let other = vec![0x0010_2030; (W * H) as usize];
    assert_eq!(enc.encode_rgbx(&other, W, H, false, &mut out), Ok(true));
    assert_eq!(enc.encode_rgbx(&other[1..], W, H, false, &mut out), Err(-22));
    assert_eq!(enc.encode_surface(WM, surface, false, &mut out), Ok(false));
    let mut reference = H264IpcmEncoder::new(W, H).unwrap();
    let mut expected = Vec::new();
    reference.encode_frame(&rgbx, false, &mut expected);
    reference.encode_frame(&rgbx, false, &mut expected);
    assert_eq!(out, expected);
}
