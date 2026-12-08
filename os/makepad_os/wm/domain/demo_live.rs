//! demo_live: a window whose colour a live patch changes. The store holds it as
//! `/apps/demo_live/src/main.rs`.
//!
//! It fills its surface with `fill_color()` under a darker header with a frame counter, and
//! paints again about 20 times a second (it sleeps in its event wait between frames). A source
//! patch of `fill_color` reaches the next frame: the window turns from emerald to orange while
//! everything keeps running. The content-local pixel (78, 76), screen (80, 120) in the left
//! tile, is always plain `fill_color()`: the text stays in the header.

use makepados_host_api as host;
use host::font8x16;
use host::surface::{WmRect, WM_EV_CLOSE, WM_EV_RESIZE};

/// The colour of the window: what the live patch edits.
#[inline(never)]
pub fn fill_color() -> u32 { 0x0022_CC88 }

/// The header's height in pixels: the frame counter is drawn there.
const HEADER_H: u32 = 24;
const TEXT_FG: u32 = 0x00FF_FFFF;

/// Half the brightness of `rgb`.
fn darker(rgb: u32) -> u32 {
    (rgb >> 1) & 0x007F_7F7F
}

fn paint(surface: &mut host::Surface, frame: u64, fill: u32) {
    let (w, h, stride) = (surface.width(), surface.height(), surface.stride());
    let header = darker(fill);
    let text = format!("demo_live  frame {frame}");
    let pixels = surface.pixels_mut();
    for y in 0..h {
        let start = (y * stride) as usize;
        let color = if y < HEADER_H { header } else { fill };
        for p in &mut pixels[start..start + w as usize] {
            *p = color;
        }
    }
    font8x16::draw_text(pixels, stride, h, 6, 4, &text, TEXT_FG, None, WmRect::new(0, 0, w, HEADER_H));
}

pub fn main() {
    let mut surface = match host::Surface::create("demo_live", 316, 434) {
        Ok(surface) => surface,
        Err(e) => {
            eprintln!("[demo_live] no surface: {e}");
            return;
        }
    };
    println!("[demo_live] surface {} up", surface.id());
    let mut frame = 0u64;
    let mut shown = 0u32;
    while !host::should_stop() {
        let fill = fill_color();
        if fill != shown {
            println!("[demo_live] fill_color=0x{fill:06x}");
            shown = fill;
        }
        paint(&mut surface, frame, fill);
        surface.commit(None);
        frame += 1;
        // The next frame in 50 ms, or at once for an event.
        if let Some(ev) = surface.poll_event(50) {
            match ev.kind {
                WM_EV_RESIZE if ev.a > 0 && ev.b > 0 && (ev.a as u32, ev.b as u32) != (surface.width(), surface.height()) => {
                    if let Err(e) = surface.resize(ev.a as u32, ev.b as u32) {
                        eprintln!("[demo_live] resize to {}x{} refused: {e}", ev.a, ev.b);
                    }
                }
                WM_EV_CLOSE => break,
                _ => {}
            }
        }
    }
}
