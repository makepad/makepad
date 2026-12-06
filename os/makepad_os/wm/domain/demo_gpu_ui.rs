//! demo_gpu_ui: a second window the GPU draws, on a hardware channel and in a GPU address space
//! of its own (not demo_gpu's, not the window manager's). The store holds it as
//! `/apps/demo_gpu_ui/src/main.rs`, and the image puts the kernel it runs (`wm_sdf_card`, an
//! MKPSASS1 container) beside it as `/apps/demo_gpu_ui/wm_sdf_card.mkpsass`.
//!
//! It opens a surface, loads the kernel, and about every 120 ms (or at once for an event) runs
//! it into a VRAM buffer of its own the size of its surface: a rounded card on a dark canvas
//! (`0x0014_1922`), a 2-pixel border and a progress bar in its accent colour, a pulse band
//! that moves each frame, the body `0x001E_2533`. A left click turns the accent from cyan
//! `0x0038_BDF8` to amber `0x00F5_9E0B`. Each frame is handed to the window manager with
//! `Surface::commit_gpu`, with no copy through the CPU; a new size (`WM_EV_RESIZE`) gets a new
//! buffer. The pixels are `0x00RRGGBB`, as every surface's are.

use makepados_host_api as host;
use host::surface::{button, WM_EV_CLOSE, WM_EV_POINTER_BUTTON, WM_EV_POINTER_MOVE, WM_EV_RESIZE};

const KERNEL: &str = "/apps/demo_gpu_ui/wm_sdf_card.mkpsass";
/// How long a frame waits for an event before the next one is drawn.
const FRAME_MS: u32 = 120;
const ACCENT_IDLE: u32 = 0x0038_BDF8;
const ACCENT_ACTIVE: u32 = 0x00F5_9E0B;
/// How far the progress bar is filled, in pixels from its left end.
const PROGRESS_PX: u32 = 96;

/// A buffer the size of the surface, with its pitch in bytes.
fn new_buffer(w: u32, h: u32) -> Result<(host::GpuBuf, u32), i32> {
    let pitch = w * 4;
    let buf = host::GpuBuf::alloc(u64::from(pitch) * u64::from(h), 4096)?;
    Ok((buf, pitch))
}

pub fn main() {
    let mut surface = match host::Surface::create("demo_gpu_ui", 210, 434) {
        Ok(surface) => surface,
        Err(e) => {
            eprintln!("[demo_gpu_ui] no surface: {e}");
            return;
        }
    };
    let bin = match std::fs::read(KERNEL) {
        Ok(bin) => bin,
        Err(e) => {
            eprintln!("[demo_gpu_ui] {KERNEL}: {e}");
            return;
        }
    };
    let kernel = match host::GpuKernel::load(&bin) {
        Ok(kernel) => kernel,
        Err(e) => {
            eprintln!("[demo_gpu_ui] the kernel was refused: {e}");
            return;
        }
    };
    drop(bin);
    let (mut buf, mut pitch) = match new_buffer(surface.width(), surface.height()) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("[demo_gpu_ui] no VRAM for {}x{}: {e}", surface.width(), surface.height());
            return;
        }
    };
    let chid = match host::gpu_channel_id() {
        Ok(chid) => chid,
        Err(e) => {
            eprintln!("[demo_gpu_ui] no GPU channel of its own: {e}");
            return;
        }
    };
    println!("[demo_gpu_ui] surface {} up on GPU channel {chid}, kernel {} loaded, {} bytes of VRAM", surface.id(), kernel.pipe(), host::gpu_domain_bytes());
    let mut accent = ACCENT_IDLE;
    let mut pointer = (0i32, 0i32);
    let mut pulse = 0u32;
    let mut frames = 0u64;
    while !host::should_stop() {
        let (w, h) = (surface.width(), surface.height());
        // wm_sdf_card's slots: fb, width, height, stride (pixels), accent, progress, pulse.
        let params = [buf.gpu_va(), u64::from(w), u64::from(h), u64::from(pitch / 4), u64::from(accent), u64::from(PROGRESS_PX), u64::from(pulse)];
        let drawn = kernel.dispatch([w.div_ceil(16), h.div_ceil(16), 1], &params).and_then(|fence| match host::gpu_wait_fence(fence, 5000) {
            0 => Ok(()),
            e => Err(e),
        });
        match drawn {
            Ok(()) => {
                let r = surface.commit_gpu(&buf, pitch, None);
                if r != 0 {
                    eprintln!("[demo_gpu_ui] commit_gpu refused: {r}");
                    return;
                }
                if frames == 0 {
                    println!("[demo_gpu_ui] first frame {w}x{h} drawn on GPU channel {chid} and committed");
                }
                frames += 1;
            }
            Err(e) => {
                eprintln!("[demo_gpu_ui] the kernel did not run: {e}");
                return;
            }
        }
        pulse = pulse.wrapping_add(5) & 0x3F;
        if let Some(ev) = surface.poll_event(FRAME_MS) {
            match ev.kind {
                WM_EV_POINTER_MOVE => pointer = (ev.a, ev.b),
                WM_EV_POINTER_BUTTON if ev.a == button::LEFT && ev.b != 0 => {
                    if accent != ACCENT_ACTIVE {
                        accent = ACCENT_ACTIVE;
                        println!("[demo_gpu_ui] clicked at ({},{}): accent {accent:#08x}", pointer.0, pointer.1);
                    }
                }
                WM_EV_RESIZE if ev.a > 0 && ev.b > 0 && (ev.a as u32, ev.b as u32) != (surface.width(), surface.height()) => {
                    if let Err(e) = surface.resize(ev.a as u32, ev.b as u32) {
                        eprintln!("[demo_gpu_ui] resize to {}x{} refused: {e}", ev.a, ev.b);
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
                            eprintln!("[demo_gpu_ui] no VRAM for {}x{}: {e}", surface.width(), surface.height());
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
