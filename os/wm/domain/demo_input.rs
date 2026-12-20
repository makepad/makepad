//! demo_input: a canvas that shows what input reaches it. The store holds it as
//! `/apps/demo_input/src/main.rs`.
//!
//! It shows whether it has the focus (a yellow ring inside its edge when it does), where it was
//! last clicked (content-local pixels) and the text typed into it; every change is drawn and
//! logged as `[demo_input] focused=.. click=(x,y) text=".."`.

use makepados_host_api as host;
use host::font8x16;
use host::input::{keycode, keycode_to_ascii};
use host::surface::{button, WmRect, WM_EV_CLOSE, WM_EV_FOCUS, WM_EV_KEY, WM_EV_POINTER_BUTTON, WM_EV_POINTER_MOVE, WM_EV_RESIZE};

const BG: u32 = 0x0020_2830;
/// The ring inside the window's edge while it has the focus, and while it has not.
const RING_FOCUSED: u32 = 0x00FF_CC00;
const RING_UNFOCUSED: u32 = 0x0040_4850;
const RING: u32 = 4;
const TEXT_FG: u32 = 0x00F0_F0F0;
const MARK: u32 = 0x00FF_4040;
/// The most text kept.
const TEXT_MAX: usize = 40;

struct State {
    focused: bool,
    pointer: (i32, i32),
    click: (i32, i32),
    text: String,
}

fn paint(surface: &mut host::Surface, st: &State) {
    let (w, h, stride) = (surface.width(), surface.height(), surface.stride());
    let pixels = surface.pixels_mut();
    let ring = if st.focused { RING_FOCUSED } else { RING_UNFOCUSED };
    for y in 0..h {
        let start = (y * stride) as usize;
        for x in 0..w {
            let edge = x < RING || y < RING || x + RING >= w || y + RING >= h;
            pixels[start + x as usize] = if edge { ring } else { BG };
        }
    }
    let all = WmRect::new(0, 0, w, h);
    let lines = [
        "demo_input".to_string(),
        format!("focused={}", st.focused),
        format!("click=({},{})", st.click.0, st.click.1),
        format!("text=\"{}\"", st.text),
    ];
    for (i, line) in lines.iter().enumerate() {
        font8x16::draw_text(pixels, stride, h, 12, 12 + 20 * i as i32, line, TEXT_FG, None, all);
    }
    // A cross where the last click was.
    let (cx, cy) = st.click;
    if cx >= 0 && cy >= 0 {
        for d in -4..=4 {
            for (x, y) in [(cx + d, cy), (cx, cy + d)] {
                if x >= 0 && y >= 0 && (x as u32) < w && (y as u32) < h {
                    pixels[(y as u32 * stride + x as u32) as usize] = MARK;
                }
            }
        }
    }
}

pub fn main() {
    let mut surface = match host::Surface::create("demo_input", 316, 434) {
        Ok(surface) => surface,
        Err(e) => {
            eprintln!("[demo_input] no surface: {e}");
            return;
        }
    };
    println!("[demo_input] surface {} up", surface.id());
    let mut st = State { focused: false, pointer: (-1, -1), click: (-1, -1), text: String::with_capacity(TEXT_MAX + 4) };
    paint(&mut surface, &st);
    surface.commit(None);
    while !host::should_stop() {
        let Some(ev) = surface.poll_event(100) else { continue };
        let mut changed = false;
        let mut repaint = false;
        match ev.kind {
            WM_EV_FOCUS => {
                st.focused = ev.a != 0;
                changed = true;
            }
            WM_EV_POINTER_MOVE => st.pointer = (ev.a, ev.b),
            WM_EV_POINTER_BUTTON if ev.a == button::LEFT && ev.b != 0 => {
                st.click = st.pointer;
                changed = true;
            }
            WM_EV_KEY if ev.b != 0 => {
                if ev.a as u32 == keycode::BACKSPACE {
                    changed = st.text.pop().is_some();
                } else if let Some(ch) = keycode_to_ascii(ev.a as u32, ev.mods) {
                    if st.text.len() >= TEXT_MAX {
                        st.text.remove(0);
                    }
                    st.text.push(ch);
                    changed = true;
                }
            }
            WM_EV_RESIZE if ev.a > 0 && ev.b > 0 && (ev.a as u32, ev.b as u32) != (surface.width(), surface.height()) => {
                if let Err(e) = surface.resize(ev.a as u32, ev.b as u32) {
                    eprintln!("[demo_input] resize to {}x{} refused: {e}", ev.a, ev.b);
                }
                repaint = true;
            }
            WM_EV_CLOSE => break,
            _ => {}
        }
        if changed {
            println!("[demo_input] focused={} click=({},{}) text=\"{}\"", st.focused, st.click.0, st.click.1, st.text);
        }
        if changed || repaint {
            paint(&mut surface, &st);
            surface.commit(None);
        }
    }
}
