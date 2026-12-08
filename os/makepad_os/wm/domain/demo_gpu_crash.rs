//! demo_gpu_crash: a window whose program probes the GPU's domain boundary and then crashes. The
//! store holds it as `/apps/demo_gpu_crash/src/main.rs`, and the image puts the kernel it runs
//! (`fb_gradient`) beside it as `/apps/demo_gpu_crash/fb_gradient.mkpsass`.
//!
//! It opens a surface, waits for the window manager's tile (its first `WM_EV_RESIZE`), loads the
//! kernel (and drops the bytes it read), then asks the image for what it must refuse:
//! a buffer of `u64::MAX` bytes and one past the domain's quota (`-ENOMEM`), every other
//! domain's handle among 1..=64 to free, write, read or unload (`-EPERM` for what is another
//! domain's, never 0), and a dispatch whose buffer parameter is an address it does not own
//! (`-EPERM`). It prints one line with the counts, draws one GPU frame into a buffer of its own,
//! commits it, gives the window manager a moment to show it, and recurses until its thread's
//! stack runs into the guard page. Everything it holds on the heap is gone by then (stack arrays
//! only), so the image's reclaim of its surface, VRAM and kernel is the whole cleanup.

use makepados_host_api as host;
use host::surface::WM_EV_RESIZE;

const KERNEL: &str = "/apps/demo_gpu_crash/fb_gradient.mkpsass";
const EPERM: i32 = -1;
const ENOMEM: i32 = -12;
/// Past the 2 MiB a domain may hold.
const OVER_QUOTA: u64 = 3 << 20;
/// An address in no buffer of this domain.
const FOREIGN_VA: u64 = 0x80_0000_0000;

/// A recursion that never ends, on whatever stack its thread has: it runs into the guard page.
pub fn recurse_native(n: u64) -> u64 {
    if n == 0 { 0 } else { 1u64.wrapping_add(recurse_native(n.wrapping_add(1))) }
}

pub fn main() {
    let mut surface = match host::Surface::create("demo_gpu_crash", 200, 200) {
        Ok(surface) => surface,
        Err(_) => return,
    };
    // Up to 5 s for the window manager's tile.
    let mut tiled = false;
    for _ in 0..100 {
        if host::should_stop() {
            return;
        }
        if let Some(ev) = surface.poll_event(50) {
            if ev.kind == WM_EV_RESIZE && ev.a > 0 && ev.b > 0 {
                tiled = surface.resize(ev.a as u32, ev.b as u32).is_ok();
                break;
            }
        }
    }
    if !tiled {
        return; // the supervisor sees a return, not a crash: a failure there
    }
    let kernel = {
        let bin = match std::fs::read(KERNEL) {
            Ok(bin) => bin,
            Err(e) => {
                eprintln!("[demo_gpu_crash] {KERNEL}: {e}");
                return;
            }
        };
        let kernel = host::GpuKernel::load(&bin);
        drop(bin);
        match kernel {
            Ok(kernel) => kernel,
            Err(e) => {
                eprintln!("[demo_gpu_crash] the kernel was refused: {e}");
                return;
            }
        }
    };

    // What the image must refuse.
    let mut enomem = 0u32;
    for bytes in [u64::MAX, OVER_QUOTA] {
        match host::gpu_alloc_raw(bytes, 256) {
            Err(ENOMEM) => enomem += 1,
            Err(_) => {}
            Ok((handle, _)) => {
                host::gpu_free_raw(handle);
            }
        }
    }
    let (w, h) = (surface.width(), surface.height());
    let pitch = w * 4;
    let buf = match host::GpuBuf::alloc(u64::from(pitch) * u64::from(h), 256) {
        Ok(buf) => buf,
        Err(e) => {
            eprintln!("[demo_gpu_crash] no VRAM for {w}x{h}: {e}");
            return;
        }
    };
    let (mut eperm, mut accepted) = (0u32, 0u32);
    let mut tally = |r: i32| {
        if r == EPERM {
            eperm += 1;
        } else if r == 0 {
            accepted += 1;
        }
    };
    let probe = [0x5Au8; 64];
    let mut back = [0u8; 64];
    for handle in 1..=64u32 {
        if handle == buf.handle() || handle == kernel.pipe() {
            continue;
        }
        tally(host::gpu_upload_raw(handle, 0, &probe));
        tally(host::gpu_download_raw(handle, 0, &mut back));
        tally(host::gpu_unload_kernel_raw(handle));
        tally(host::gpu_free_raw(handle));
    }
    let foreign = [FOREIGN_VA, u64::from(w), u64::from(h), u64::from(w), 0, 0];
    tally(kernel.dispatch([1, 1, 1], &foreign).err().unwrap_or(0));
    println!("[demo_gpu_crash] probes enomem={enomem} eperm={eperm} foreign_accepted={accepted}");

    // One frame of its own, shown, then the crash.
    let params = [buf.gpu_va(), u64::from(w), u64::from(h), u64::from(w), 7, 0];
    match kernel.dispatch([w.div_ceil(16), h.div_ceil(16), 1], &params) {
        Ok(fence) if host::gpu_wait_fence(fence, 5000) == 0 => {
            surface.commit_gpu(&buf, pitch, None);
        }
        _ => {
            eprintln!("[demo_gpu_crash] the kernel did not run");
            return;
        }
    }
    let _ = surface.poll_event(50);
    recurse_native(1);
}
