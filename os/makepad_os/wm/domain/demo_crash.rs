//! demo_crash: a window whose program crashes. The store holds it as
//! `/apps/demo_crash/src/main.rs`.
//!
//! It opens a surface, waits until the window manager has tiled it (its first `WM_EV_RESIZE`),
//! paints it crimson through the image's checked copy (`Surface::blit`, one row at a time from a
//! buffer on its stack: this program allocates nothing, so its crash leaves nothing behind on
//! the heap), commits one frame, gives the window manager a moment to show it, and then
//! recurses until its thread's stack runs into the guard page. The image tears the domain
//! down and destroys its surface; the window manager tiles the others again.

use makepados_host_api as host;
use host::surface::WM_EV_RESIZE;

const CRIMSON: u32 = 0x00CC_2244;
/// The widest row painted from the stack buffer.
const ROW_MAX: usize = 640;

/// A recursion that never ends, on whatever stack its thread has: it runs into the guard page.
pub fn recurse_native(n: u64) -> u64 {
    if n == 0 { 0 } else { 1u64.wrapping_add(recurse_native(n.wrapping_add(1))) }
}

pub fn main() {
    let mut surface = match host::Surface::create("demo_crash", 200, 200) {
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
    let row = [CRIMSON; ROW_MAX];
    let w = surface.width().min(ROW_MAX as u32);
    for y in 0..surface.height() {
        surface.blit(0, y, w, 1, &row[..w as usize]);
    }
    surface.commit(None);
    let _ = surface.poll_event(50);
    recurse_native(1);
}
