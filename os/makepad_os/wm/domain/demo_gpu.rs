//! demo_gpu: a window whose pixels the GPU draws and the window manager composes from VRAM,
//! with no copy through the CPU. The store holds it as `/apps/demo_gpu/src/main.rs`, and the
//! image puts the kernel it runs (`fb_gradient`, an MKPSASS1 container) beside it as
//! `/apps/demo_gpu/fb_gradient.mkpsass`.
//!
//! It opens a surface, loads the kernel, and about every 120 ms (or at once for an event) runs it
//! into a VRAM buffer of its own the size of its surface: four 64 x 64 corner markers (crimson
//! `0x00E0_3040` at the top left) over a gradient whose red channel moves with a seed. Each frame
//! is handed to the window manager with `Surface::commit_gpu`. A new size (`WM_EV_RESIZE`) gets
//! a new buffer. The pixels are `0x00RRGGBB` (`is_rgbx = 0`), as every surface's are.

use makepados_host_api as host;
use host::surface::{WM_EV_CLOSE, WM_EV_RESIZE};

const KERNEL: &str = "/apps/demo_gpu/fb_gradient.mkpsass";
/// How long a frame waits for an event before the next one is drawn.
const FRAME_MS: u32 = 120;

/// A buffer the size of the surface, with its pitch in bytes.
fn new_buffer(w: u32, h: u32) -> Result<(host::GpuBuf, u32), i32> {
    let pitch = w * 4;
    let buf = host::GpuBuf::alloc(u64::from(pitch) * u64::from(h), 256)?;
    Ok((buf, pitch))
}

pub fn main() {
    let mut surface = match host::Surface::create("demo_gpu", 210, 434) {
        Ok(surface) => surface,
        Err(e) => {
            eprintln!("[demo_gpu] no surface: {e}");
            return;
        }
    };
    let bin = match std::fs::read(KERNEL) {
        Ok(bin) => bin,
        Err(e) => {
            eprintln!("[demo_gpu] {KERNEL}: {e}");
            return;
        }
    };
    let kernel = match host::GpuKernel::load(&bin) {
        Ok(kernel) => kernel,
        Err(e) => {
            eprintln!("[demo_gpu] the kernel was refused: {e}");
            return;
        }
    };
    drop(bin);
    let (mut buf, mut pitch) = match new_buffer(surface.width(), surface.height()) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("[demo_gpu] no VRAM for {}x{}: {e}", surface.width(), surface.height());
            return;
        }
    };
    println!("[demo_gpu] surface {} up, kernel {} loaded, {} bytes of VRAM", surface.id(), kernel.pipe(), host::gpu_domain_bytes());
    let mut seed = 0u32;
    let mut frames = 0u64;
    while !host::should_stop() {
        let (w, h) = (surface.width(), surface.height());
        // fb_gradient's slots: fb, width, height, stride (pixels), seed, is_rgbx.
        let params = [buf.gpu_va(), u64::from(w), u64::from(h), u64::from(pitch / 4), u64::from(seed), 0];
        let drawn = kernel.dispatch([w.div_ceil(16), h.div_ceil(16), 1], &params).and_then(|fence| match host::gpu_wait_fence(fence, 5000) {
            0 => Ok(()),
            e => Err(e),
        });
        match drawn {
            Ok(()) => {
                let r = surface.commit_gpu(&buf, pitch, None);
                if r != 0 {
                    eprintln!("[demo_gpu] commit_gpu refused: {r}");
                    return;
                }
                if frames == 0 {
                    println!("[demo_gpu] first frame {w}x{h} drawn on the GPU and committed");
                }
                frames += 1;
            }
            Err(e) => {
                eprintln!("[demo_gpu] the kernel did not run: {e}");
                return;
            }
        }
        seed = seed.wrapping_add(3) & 0xFF;
        if let Some(ev) = surface.poll_event(FRAME_MS) {
            match ev.kind {
                WM_EV_RESIZE if ev.a > 0 && ev.b > 0 && (ev.a as u32, ev.b as u32) != (surface.width(), surface.height()) => {
                    if let Err(e) = surface.resize(ev.a as u32, ev.b as u32) {
                        eprintln!("[demo_gpu] resize to {}x{} refused: {e}", ev.a, ev.b);
                        continue;
                    }
                    // The surface no longer shows the old buffer (a resize forgets it): free it,
                    // then one of the new size.
                    let _ = buf.free();
                    match new_buffer(surface.width(), surface.height()) {
                        Ok((b, p)) => {
                            buf = b;
                            pitch = p;
                        }
                        Err(e) => {
                            eprintln!("[demo_gpu] no VRAM for {}x{}: {e}", surface.width(), surface.height());
                            return;
                        }
                    }
                }
                WM_EV_CLOSE => break,
                _ => {}
            }
        }
    }
}
