//! The compositor: the window manager's whole state and the frame it draws.
//!
//! - A 24-pixel status bar across the top (`MakepadOS WM`, the focused window's title, the
//!   number of windows, the pointer's position).
//! - Windows tile the desk below it (`(0, 24, w, h - 24)`) side by side in the order they came;
//!   one dragged by its titlebar floats above the tiles and keeps its own frame.
//! - The focus follows a click and `Alt+Tab`; keys go to the focused window, pointer events to
//!   the window under the pointer (or the one a button went down on, until it comes up), in
//!   content-local pixels.
//! - Every change damages a rectangle; `compose` redraws only that rectangle of `frame`, the
//!   cursor-free picture of the screen (`0x00RRGGBB`). The cursor is drawn only on the copy that
//!   goes to the screen (`overlay_cursor`), never into `frame`, so a remote desktop reads a
//!   frame without it.
//!
//! The compositor owns no app pixels: `compose` asks for a window's pixels through `fetch`
//! (the surface host's copy-out read on the device) into one scratch buffer it reuses.
//!
//! Cost of a frame: the damaged rectangle's pixels written once for the background, once per
//! window over them, one copy-out of each damaged window's surface.
//!
//! With the image's GPU compositor, `build_gpu_scene` replaces `compose`: it draws no pixel of
//! the frame, but lists the whole desktop as operations (fills, surface blits, chrome blits) in
//! painter's order, rasterizes only the text chrome (the top bar and the titlebars) into a
//! buffer of its own, and hashes the operations' shape (`topology_hash`), so a frame whose
//! windows only changed their pixels replays the GPU graph the last frame built. Floating
//! windows are blended over what lies under them at `FLOATING_ALPHA`. Cost: O(windows)
//! operations (4 border strips, a titlebar and up to 2 content operations each) and the
//! chrome's pixels (the top bar and each titlebar, a few percent of the screen).

use crate::font8x16;
use crate::input::{self, Drag};
use crate::surface::{
    blit, content_rect, cursor_shape, fill_rect, fnv1a_u64, Hit, WmGpuFrameDesc, WmGpuOp, WmInputEvent, WmRect, WmWindow, BORDER, FLOATING_ALPHA, FNV1A_OFFSET, TITLEBAR_H, TOP_BAR_H, WM_EV_FOCUS, WM_EV_KEY,
    WM_EV_POINTER_BUTTON, WM_EV_POINTER_MOVE, WM_EV_RESIZE, WM_EV_SCROLL, WM_GPU_MAX_OPS, WM_GPU_OP_BLIT_CHROME, WM_GPU_OP_BLIT_SURFACE, WM_GPU_OP_FILL_RECT,
};

pub const DESKTOP_BG: u32 = 0x0020_3040;
pub const TOP_BAR_BG: u32 = 0x0010_1418;
pub const TOP_BAR_FG: u32 = 0x00E0_E0E0;
pub const BORDER_FOCUSED: u32 = 0x0033_99FF;
pub const BORDER_UNFOCUSED: u32 = 0x0050_5860;
pub const TITLE_BG_FOCUSED: u32 = 0x0022_5588;
pub const TITLE_BG_UNFOCUSED: u32 = 0x0030_3438;
pub const TITLE_FG: u32 = 0x00FF_FFFF;
/// Content no surface pixel covers (before the first commit, or a surface smaller than it).
pub const CONTENT_EMPTY: u32 = 0x0018_1818;

pub const CURSOR_W: u32 = 12;
pub const CURSOR_H: u32 = 18;
pub const CURSOR_OUTLINE: u32 = 0x0000_0000;
pub const CURSOR_FILL: u32 = 0x00FF_FFFF;
/// The arrow, its hot spot at the top-left: `X` outline, `o` fill, `.` transparent.
pub const CURSOR_SPRITE: [&str; 18] = [
    "X...........",
    "XX..........",
    "XoX.........",
    "XooX........",
    "XoooX.......",
    "XooooX......",
    "XoooooX.....",
    "XooooooX....",
    "XoooooooX...",
    "XooooooooX..",
    "XoooooooooX.",
    "XooooooXXXXX",
    "XoooXooX....",
    "XooXXooX....",
    "XoX..XooX...",
    "XX...XooX...",
    "X.....XooX..",
    "......XXX...",
];

/// The screen rectangle the cursor at `(cx, cy)` covers.
pub fn cursor_rect(cx: i32, cy: i32) -> WmRect {
    WmRect::new(cx, cy, CURSOR_W, CURSOR_H)
}

/// Draws the cursor with its hot spot at `(cx, cy)` into `dst` (`w` x `h`, rows `w` apart):
/// the screen's copy of a frame, never the compositor's own.
pub fn overlay_cursor(dst: &mut [u32], w: u32, h: u32, cx: i32, cy: i32) {
    for (row, line) in CURSOR_SPRITE.iter().enumerate() {
        let py = cy + row as i32;
        if py < 0 || py >= h as i32 {
            continue;
        }
        for (col, ch) in line.bytes().enumerate() {
            let px = cx + col as i32;
            if px < 0 || px >= w as i32 {
                continue;
            }
            let at = py as usize * w as usize + px as usize;
            match ch {
                b'X' => dst[at] = CURSOR_OUTLINE,
                b'o' => dst[at] = CURSOR_FILL,
                _ => {}
            }
        }
    }
}

/// Where an input event goes: the app of `surface_id`, in its content-local pixels.
pub type Dispatch = (u32, WmInputEvent);

/// The window manager's state and the cursor-free frame it draws.
pub struct Compositor {
    width: u32,
    height: u32,
    /// The screen without the cursor, `0x00RRGGBB`, rows `width` apart.
    pub frame: Vec<u32>,
    /// In the order they came: the tiling order and `Alt+Tab`'s.
    windows: Vec<WmWindow>,
    /// Surface ids, bottom to top.
    z: Vec<u32>,
    focus: Option<u32>,
    cursor_x: i32,
    cursor_y: i32,
    drag: Option<Drag>,
    /// The window a button went down on: it gets the pointer until the button comes up.
    capture: Option<u32>,
    damage: WmRect,
}

impl Compositor {
    /// A screen of `width` x `height`, all of it damaged; the cursor in the middle.
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            frame: vec![DESKTOP_BG; width as usize * height as usize],
            windows: Vec::new(),
            z: Vec::new(),
            focus: None,
            cursor_x: width as i32 / 2,
            cursor_y: height as i32 / 2,
            drag: None,
            capture: None,
            damage: WmRect::new(0, 0, width, height),
        }
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn screen(&self) -> WmRect {
        WmRect::new(0, 0, self.width, self.height)
    }

    /// The desk: the screen below the top bar, where windows tile.
    pub fn desk(&self) -> WmRect {
        WmRect::new(0, TOP_BAR_H as i32, self.width, self.height.saturating_sub(TOP_BAR_H))
    }

    pub fn cursor(&self) -> (i32, i32) {
        (self.cursor_x, self.cursor_y)
    }

    pub fn focused(&self) -> Option<u32> {
        self.focus
    }

    pub fn windows(&self) -> &[WmWindow] {
        &self.windows
    }

    pub fn window(&self, surface_id: u32) -> Option<&WmWindow> {
        self.windows.iter().find(|w| w.surface_id == surface_id)
    }

    /// What is damaged and not drawn yet.
    pub fn damage(&self) -> WmRect {
        self.damage
    }

    pub fn add_damage(&mut self, rect: WmRect) {
        self.damage = self.damage.union(rect.intersect(self.screen()));
    }

    fn top_bar(&self) -> WmRect {
        WmRect::new(0, 0, self.width, TOP_BAR_H)
    }

    /// A new window for `surface_id`. It takes the focus only when no window has it; the
    /// tiles are laid out again (`WM_EV_FOCUS` and `WM_EV_RESIZE` events go to `out`).
    pub fn add_window(&mut self, surface_id: u32, title: &str, out: &mut Vec<Dispatch>) {
        if self.window(surface_id).is_some() {
            return;
        }
        self.windows.push(WmWindow::new(surface_id, title));
        self.z.push(surface_id);
        if self.focus.is_none() {
            self.focus = Some(surface_id);
            out.push((surface_id, WmInputEvent::new(WM_EV_FOCUS, 1, 0, 0)));
        }
        self.relayout(out);
        self.add_damage(self.top_bar());
    }

    /// The window of `surface_id` is gone: the focus moves to the topmost window left, the
    /// others tile the desk again.
    pub fn remove_window(&mut self, surface_id: u32, out: &mut Vec<Dispatch>) {
        let Some(at) = self.windows.iter().position(|w| w.surface_id == surface_id) else { return };
        let frame = self.windows[at].frame;
        self.windows.remove(at);
        self.z.retain(|&id| id != surface_id);
        if self.capture == Some(surface_id) {
            self.capture = None;
        }
        if self.drag.is_some_and(|d| d.surface_id == surface_id) {
            self.drag = None;
        }
        self.add_damage(frame);
        if self.focus == Some(surface_id) {
            self.focus = self.z.last().copied();
            if let Some(next) = self.focus {
                out.push((next, WmInputEvent::new(WM_EV_FOCUS, 1, 0, 0)));
            }
        }
        self.relayout(out);
        self.add_damage(self.top_bar());
    }

    /// A new title for a window: its titlebar and the top bar are redrawn.
    pub fn set_title(&mut self, surface_id: u32, title: &str) {
        let Some(win) = self.windows.iter_mut().find(|w| w.surface_id == surface_id) else { return };
        if win.title != title {
            win.title.clear();
            win.title.push_str(title);
            let bar = win.titlebar();
            self.add_damage(bar);
            self.add_damage(self.top_bar());
        }
    }

    /// The surface of a window has committed `generation`: its content is damaged if the
    /// compositor has not drawn that one. True when it had not.
    pub fn note_generation(&mut self, surface_id: u32, generation: u64) -> bool {
        let Some(win) = self.windows.iter_mut().find(|w| w.surface_id == surface_id) else { return false };
        if win.generation == generation {
            return false;
        }
        win.generation = generation;
        let content = win.content();
        self.add_damage(content);
        true
    }

    /// Lays the tiled windows side by side over the desk, in the order they came; sends a
    /// `WM_EV_RESIZE` to each window whose content size is not the one it was last told.
    pub fn relayout(&mut self, out: &mut Vec<Dispatch>) {
        let desk = self.desk();
        let tiled = self.windows.iter().filter(|w| !w.floating).count() as u32;
        let mut i = 0u32;
        let mut changed = WmRect::default();
        for win in self.windows.iter_mut() {
            if !win.floating {
                let x0 = (i as u64 * desk.w as u64 / tiled as u64) as i32;
                let x1 = ((i as u64 + 1) * desk.w as u64 / tiled as u64) as i32;
                let frame = WmRect::new(x0, desk.y, (x1 - x0) as u32, desk.h);
                if frame != win.frame {
                    changed = changed.union(win.frame).union(frame);
                    win.frame = frame;
                }
                i += 1;
            }
            let content = win.content();
            if (content.w, content.h) != (win.sent_w, win.sent_h) {
                win.sent_w = content.w;
                win.sent_h = content.h;
                out.push((win.surface_id, WmInputEvent::new(WM_EV_RESIZE, content.w as i32, content.h as i32, 0)));
            }
        }
        if !changed.is_empty() {
            self.add_damage(desk);
        }
    }

    /// Gives the focus to `surface_id` and raises it.
    pub fn focus_window(&mut self, surface_id: u32, out: &mut Vec<Dispatch>) {
        let Some(win) = self.window(surface_id) else { return };
        let frame = win.frame;
        if self.z.last() != Some(&surface_id) {
            self.z.retain(|&id| id != surface_id);
            self.z.push(surface_id);
            self.add_damage(frame);
        }
        if self.focus == Some(surface_id) {
            return;
        }
        if let Some(old) = self.focus {
            if let Some(old_win) = self.window(old) {
                let old_frame = old_win.frame;
                self.add_damage(old_frame);
            }
            out.push((old, WmInputEvent::new(WM_EV_FOCUS, 0, 0, 0)));
        }
        self.focus = Some(surface_id);
        out.push((surface_id, WmInputEvent::new(WM_EV_FOCUS, 1, 0, 0)));
        self.add_damage(frame);
        self.add_damage(self.top_bar());
    }

    /// One event from the input queue (pointer in screen pixels). What goes to apps is appended
    /// to `out`, in content-local pixels.
    pub fn handle_input(&mut self, ev: WmInputEvent, out: &mut Vec<Dispatch>) {
        match ev.kind {
            WM_EV_POINTER_MOVE => self.pointer_move(ev, out),
            WM_EV_POINTER_BUTTON => self.pointer_button(ev, out),
            WM_EV_KEY => {
                if input::is_alt_tab(&ev) {
                    let order: Vec<u32> = self.windows.iter().map(|w| w.surface_id).collect();
                    let backwards = ev.mods & crate::surface::mods::SHIFT != 0;
                    if let Some(next) = input::next_focus(&order, self.focus, backwards) {
                        self.focus_window(next, out);
                    }
                } else if let Some(focus) = self.focus {
                    out.push((focus, ev));
                }
            }
            WM_EV_SCROLL => {
                if let Some((id, Hit::Content(_, _))) = input::hit_test(&self.windows, &self.z, self.cursor_x, self.cursor_y) {
                    out.push((id, ev));
                }
            }
            _ => {}
        }
    }

    /// The content-local position of the pointer over window `surface_id`.
    fn local(&self, surface_id: u32) -> Option<(i32, i32)> {
        let content = self.window(surface_id)?.content();
        Some((self.cursor_x - content.x, self.cursor_y - content.y))
    }

    fn pointer_move(&mut self, ev: WmInputEvent, out: &mut Vec<Dispatch>) {
        let x = ev.a.clamp(0, self.width as i32 - 1);
        let y = ev.b.clamp(0, self.height as i32 - 1);
        if (x, y) == (self.cursor_x, self.cursor_y) {
            return;
        }
        self.cursor_x = x;
        self.cursor_y = y;
        self.add_damage(self.top_bar()); // the position in the status bar
        if let Some(drag) = self.drag {
            let (w, h) = (self.width, self.height);
            if let Some(win) = self.windows.iter_mut().find(|win| win.surface_id == drag.surface_id) {
                let old = win.frame;
                win.frame = drag.frame_at(old, x, y, w, h);
                let new = win.frame;
                self.add_damage(old.union(new));
            }
            return;
        }
        let target = match self.capture {
            Some(id) => Some(id),
            None => match input::hit_test(&self.windows, &self.z, x, y) {
                Some((id, Hit::Content(_, _))) => Some(id),
                _ => None,
            },
        };
        if let Some(id) = target {
            if let Some((lx, ly)) = self.local(id) {
                out.push((id, WmInputEvent { kind: WM_EV_POINTER_MOVE, a: lx, b: ly, mods: ev.mods, timestamp_ns: ev.timestamp_ns }));
            }
        }
    }

    fn pointer_button(&mut self, ev: WmInputEvent, out: &mut Vec<Dispatch>) {
        let (x, y) = (self.cursor_x, self.cursor_y);
        if ev.b != 0 {
            let Some((id, hit)) = input::hit_test(&self.windows, &self.z, x, y) else { return };
            self.focus_window(id, out);
            match hit {
                Hit::Titlebar if ev.a == crate::surface::button::LEFT => {
                    if let Some(at) = self.windows.iter().position(|w| w.surface_id == id) {
                        self.drag = Some(Drag::start(&self.windows[at], x, y));
                        if !self.windows[at].floating {
                            self.windows[at].floating = true;
                            self.relayout(out);
                        }
                    }
                }
                Hit::Content(lx, ly) => {
                    self.capture = Some(id);
                    // The button lands where the app last saw the pointer.
                    out.push((id, WmInputEvent { kind: WM_EV_POINTER_MOVE, a: lx, b: ly, mods: ev.mods, timestamp_ns: ev.timestamp_ns }));
                    out.push((id, ev));
                }
                _ => {}
            }
        } else {
            if self.drag.take().is_some() {
                return;
            }
            let target = match self.capture.take() {
                Some(id) => Some(id),
                None => match input::hit_test(&self.windows, &self.z, x, y) {
                    Some((id, Hit::Content(_, _))) => Some(id),
                    _ => None,
                },
            };
            if let Some(id) = target {
                if let Some((lx, ly)) = self.local(id) {
                    out.push((id, WmInputEvent { kind: WM_EV_POINTER_MOVE, a: lx, b: ly, mods: ev.mods, timestamp_ns: ev.timestamp_ns }));
                }
                out.push((id, ev));
            }
        }
    }

    /// Redraws the damaged rectangle of `frame`, if there is one, and returns it. `fetch(id,
    /// buf)` fills `buf` with the pixels of window `id`'s surface (rows as wide as the surface)
    /// and returns its size; `None` when it has none to show.
    pub fn compose(&mut self, fetch: &mut dyn FnMut(u32, &mut Vec<u32>) -> Option<(u32, u32)>, scratch: &mut Vec<u32>) -> Option<WmRect> {
        let r = self.damage.intersect(self.screen());
        self.damage = WmRect::default();
        if r.is_empty() {
            return None;
        }
        let (w, h) = (self.width, self.height);
        let desk = self.desk();
        fill_rect(&mut self.frame, w, h, desk, DESKTOP_BG, r);
        for zi in 0..self.z.len() {
            let id = self.z[zi];
            let Some(win) = self.windows.iter().find(|win| win.surface_id == id) else { continue };
            if win.frame.intersect(r).is_empty() {
                continue;
            }
            draw_window(&mut self.frame, w, h, win, self.focus == Some(id), r, fetch, scratch);
        }
        if !self.top_bar().intersect(r).is_empty() {
            self.draw_top_bar(r);
        }
        Some(r)
    }

    fn top_bar_text(&self) -> String {
        let title = self.focus.and_then(|id| self.window(id)).map_or("-", |win| win.title.as_str());
        format!("MakepadOS WM | {} | windows: {} | {},{}", title, self.windows.len(), self.cursor_x, self.cursor_y)
    }

    fn draw_top_bar(&mut self, clip: WmRect) {
        let (w, h) = (self.width, self.height);
        let bar = self.top_bar();
        fill_rect(&mut self.frame, w, h, bar, TOP_BAR_BG, clip);
        let text = self.top_bar_text();
        font8x16::draw_text(&mut self.frame, w, h, 8, 4, &text, TOP_BAR_FG, None, bar.intersect(clip));
    }

    /// The whole desktop as a GPU scene, if anything is damaged: `ops` (cleared first) in
    /// painter's order, the text chrome in `chrome` (cleared first; the top bar at pixel 0),
    /// and the scene's description (the damaged rectangle as `dirty`, the cursor). The damage
    /// is taken. `surface_sizes(id)` is the size of window `id`'s committed surface (`None`:
    /// nothing to show). `None` when nothing is damaged, and also when the scene would need more
    /// than `WM_GPU_MAX_OPS` operations: then the damage stays for `compose`.
    pub fn build_gpu_scene(&mut self, ops: &mut Vec<WmGpuOp>, chrome: &mut Vec<u32>, surface_sizes: &mut dyn FnMut(u32) -> Option<(u32, u32)>) -> Option<WmGpuFrameDesc> {
        let dirty = self.damage.intersect(self.screen());
        if dirty.is_empty() {
            self.damage = WmRect::default();
            return None;
        }
        ops.clear();
        chrome.clear();
        let screen = self.screen();
        // The top bar's pixels first (pixel 0 of the chrome); its blit goes over everything.
        let bar = self.top_bar().intersect(screen);
        if !bar.is_empty() {
            chrome.resize(bar.w as usize * bar.h as usize, TOP_BAR_BG);
            let text = self.top_bar_text();
            font8x16::draw_text(&mut chrome[..], bar.w, bar.h, 8, 4, &text, TOP_BAR_FG, None, WmRect::new(0, 0, bar.w, bar.h));
        }
        push_fill(ops, self.desk().intersect(screen), DESKTOP_BG);
        for &id in &self.z {
            let Some(win) = self.windows.iter().find(|win| win.surface_id == id) else { continue };
            gpu_window(ops, chrome, win, self.focus == Some(id), screen, surface_sizes);
        }
        if !bar.is_empty() {
            ops.push(WmGpuOp { kind: WM_GPU_OP_BLIT_CHROME, surface_id: 0, src_x: bar.w, dst_x: bar.x as u32, dst_y: bar.y as u32, width: bar.w, height: bar.h, alpha: 255, ..WmGpuOp::default() });
        }
        if ops.len() > WM_GPU_MAX_OPS {
            ops.clear();
            chrome.clear();
            return None;
        }
        self.damage = WmRect::default();
        let mut hash = fnv1a_u64(FNV1A_OFFSET, u64::from(self.width) << 32 | u64::from(self.height));
        hash = fnv1a_u64(hash, ops.len() as u64);
        for op in ops.iter() {
            for (hi, lo) in [(op.kind, op.surface_id), (op.src_x, op.src_y), (op.dst_x, op.dst_y), (op.width, op.height), (op.color, op.alpha)] {
                hash = fnv1a_u64(hash, u64::from(hi) << 32 | u64::from(lo));
            }
        }
        Some(WmGpuFrameDesc {
            width: self.width,
            height: self.height,
            topology_hash: hash,
            dirty,
            cursor_x: self.cursor_x.clamp(0, u16::MAX as i32) as u16,
            cursor_y: self.cursor_y.clamp(0, u16::MAX as i32) as u16,
            cursor_shape: cursor_shape::ARROW,
            cursor_visible: 1,
            _pad: [0; 2],
        })
    }
}

/// A fill of `rect` (on the screen already), unless it is empty.
fn push_fill(ops: &mut Vec<WmGpuOp>, rect: WmRect, color: u32) {
    if !rect.is_empty() {
        ops.push(WmGpuOp { kind: WM_GPU_OP_FILL_RECT, dst_x: rect.x as u32, dst_y: rect.y as u32, width: rect.w, height: rect.h, color, alpha: 255, ..WmGpuOp::default() });
    }
}

/// One window as GPU operations, clipped to `screen`: its border as 4 strips, its titlebar from
/// the chrome (rasterized there), then its content (a surface blit, at `FLOATING_ALPHA` for a
/// floating window, with `CONTENT_EMPTY` where the surface does not reach). The same pixels
/// `draw_window` draws, but for the blend.
fn gpu_window(ops: &mut Vec<WmGpuOp>, chrome: &mut Vec<u32>, win: &WmWindow, focused: bool, screen: WmRect, surface_sizes: &mut dyn FnMut(u32) -> Option<(u32, u32)>) {
    let (border, title_bg) = if focused { (BORDER_FOCUSED, TITLE_BG_FOCUSED) } else { (BORDER_UNFOCUSED, TITLE_BG_UNFOCUSED) };
    let f = win.frame;
    let (bw, bh) = (BORDER.min(f.w), BORDER.min(f.h));
    let side_h = f.h.saturating_sub(2 * BORDER);
    for strip in [
        WmRect::new(f.x, f.y, f.w, bh),
        WmRect::new(f.x, f.bottom() - bh as i32, f.w, bh),
        WmRect::new(f.x, f.y + bh as i32, bw, side_h),
        WmRect::new(f.right() - bw as i32, f.y + bh as i32, bw, side_h),
    ] {
        push_fill(ops, strip.intersect(screen), border);
    }
    let bar = WmRect::new(f.x + BORDER as i32, f.y + BORDER as i32, f.w.saturating_sub(2 * BORDER), TITLEBAR_H - BORDER);
    let area = bar.intersect(screen);
    if !area.is_empty() {
        let off = chrome.len();
        chrome.resize(off + area.w as usize * area.h as usize, title_bg);
        let own = WmRect::new(0, 0, area.w, area.h);
        font8x16::draw_text(&mut chrome[off..], area.w, area.h, bar.x + 4 - area.x, bar.y + 1 - area.y, &win.title, TITLE_FG, None, own);
        ops.push(WmGpuOp { kind: WM_GPU_OP_BLIT_CHROME, surface_id: off as u32, src_x: area.w, dst_x: area.x as u32, dst_y: area.y as u32, width: area.w, height: area.h, alpha: 255, ..WmGpuOp::default() });
    }
    let content = content_rect(f);
    let area = content.intersect(screen);
    if area.is_empty() {
        return;
    }
    let alpha = if win.floating { u32::from(FLOATING_ALPHA) } else { 255 };
    let shown = if win.generation > 0 { surface_sizes(win.surface_id) } else { None };
    match shown {
        Some((sw, sh)) => {
            if sw < content.w || sh < content.h {
                push_fill(ops, area, CONTENT_EMPTY);
            }
            let blit = WmRect::new(content.x, content.y, sw, sh).intersect(area);
            if !blit.is_empty() {
                ops.push(WmGpuOp {
                    kind: WM_GPU_OP_BLIT_SURFACE,
                    surface_id: win.surface_id,
                    src_x: (blit.x - content.x) as u32,
                    src_y: (blit.y - content.y) as u32,
                    dst_x: blit.x as u32,
                    dst_y: blit.y as u32,
                    width: blit.w,
                    height: blit.h,
                    color: 0,
                    alpha,
                });
            }
        }
        None => push_fill(ops, area, CONTENT_EMPTY),
    }
}

/// One window into `frame`, only where it meets `clip`: border, titlebar and title, then its
/// surface's pixels over the content area.
#[allow(clippy::too_many_arguments)]
fn draw_window(frame: &mut [u32], w: u32, h: u32, win: &WmWindow, focused: bool, clip: WmRect, fetch: &mut dyn FnMut(u32, &mut Vec<u32>) -> Option<(u32, u32)>, scratch: &mut Vec<u32>) {
    let (border, title_bg) = if focused { (BORDER_FOCUSED, TITLE_BG_FOCUSED) } else { (BORDER_UNFOCUSED, TITLE_BG_UNFOCUSED) };
    let f = win.frame;
    let content = content_rect(f);
    // The border: the whole frame, then the titlebar and the content over it.
    fill_rect(frame, w, h, f, border, clip);
    let bar = WmRect::new(f.x + BORDER as i32, f.y + BORDER as i32, f.w.saturating_sub(2 * BORDER), TITLEBAR_H - BORDER);
    fill_rect(frame, w, h, bar, title_bg, clip);
    font8x16::draw_text(frame, w, h, bar.x + 4, bar.y + 1, &win.title, TITLE_FG, None, bar.intersect(clip));
    let area = content.intersect(clip);
    if area.is_empty() {
        return;
    }
    let shown = if win.generation > 0 { fetch(win.surface_id, scratch) } else { None };
    match shown {
        Some((sw, sh)) => {
            if sw < content.w || sh < content.h {
                fill_rect(frame, w, h, content, CONTENT_EMPTY, clip);
            }
            blit(frame, w, h, content.x, content.y, scratch, sw, sh, sw, area);
        }
        None => fill_rect(frame, w, h, content, CONTENT_EMPTY, clip),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::surface::button;

    /// Surface pixels for the tests: window `id` is all `0x00_0000_id0` of its size.
    fn fetch_solid(sizes: &[(u32, u32, u32)]) -> impl FnMut(u32, &mut Vec<u32>) -> Option<(u32, u32)> + '_ {
        move |id, buf| {
            let &(_, sw, sh) = sizes.iter().find(|s| s.0 == id)?;
            buf.clear();
            buf.resize((sw * sh) as usize, color_of(id));
            Some((sw, sh))
        }
    }

    fn color_of(id: u32) -> u32 {
        0x0001_0000 * id + 0x40
    }

    fn px(c: &Compositor, x: i32, y: i32) -> u32 {
        c.frame[y as usize * c.width() as usize + x as usize]
    }

    fn mv(x: i32, y: i32) -> WmInputEvent {
        WmInputEvent::new(WM_EV_POINTER_MOVE, x, y, 0)
    }

    #[test]
    fn tiling_focus_click_alt_tab_and_damage_clip() {
        let mut c = Compositor::new(640, 480);
        let mut out = Vec::new();
        c.add_window(1, "demo_live", &mut out);
        assert_eq!(out, vec![(1, WmInputEvent::new(WM_EV_FOCUS, 1, 0, 0)), (1, WmInputEvent::new(WM_EV_RESIZE, 636, 434, 0))]);
        out.clear();
        c.add_window(2, "demo_input", &mut out);
        // The second window does not take the focus; both get their half of the desk.
        assert_eq!(out, vec![(1, WmInputEvent::new(WM_EV_RESIZE, 316, 434, 0)), (2, WmInputEvent::new(WM_EV_RESIZE, 316, 434, 0))]);
        assert_eq!(c.window(1).unwrap().frame, WmRect::new(0, 24, 320, 456));
        assert_eq!(c.window(2).unwrap().frame, WmRect::new(320, 24, 320, 456));
        assert_eq!(c.focused(), Some(1));
        c.note_generation(1, 1);
        c.note_generation(2, 1);
        let sizes = [(1, 316, 434), (2, 316, 434)];
        let mut scratch = Vec::new();
        let drawn = c.compose(&mut fetch_solid(&sizes), &mut scratch);
        assert_eq!(drawn, Some(WmRect::new(0, 0, 640, 480)));
        assert_eq!(px(&c, 0, 300), BORDER_FOCUSED);
        assert_eq!(px(&c, 320, 300), BORDER_UNFOCUSED);
        assert_eq!(px(&c, 80, 120), color_of(1));
        assert_eq!(px(&c, 482, 260), color_of(2));
        assert_eq!(px(&c, 600, 2), TOP_BAR_BG);

        // A click in window 2's content: the focus moves, the app hears where.
        out.clear();
        c.handle_input(mv(482, 260), &mut out);
        assert_eq!(out, vec![(2, WmInputEvent::new(WM_EV_POINTER_MOVE, 160, 216, 0))]);
        out.clear();
        c.handle_input(WmInputEvent::new(WM_EV_POINTER_BUTTON, button::LEFT, 1, 0), &mut out);
        assert_eq!(
            out,
            vec![
                (1, WmInputEvent::new(WM_EV_FOCUS, 0, 0, 0)),
                (2, WmInputEvent::new(WM_EV_FOCUS, 1, 0, 0)),
                (2, WmInputEvent::new(WM_EV_POINTER_MOVE, 160, 216, 0)),
                (2, WmInputEvent::new(WM_EV_POINTER_BUTTON, button::LEFT, 1, 0)),
            ]
        );
        out.clear();
        c.handle_input(WmInputEvent::new(WM_EV_POINTER_BUTTON, button::LEFT, 0, 0), &mut out);
        assert_eq!(out[1], (2, WmInputEvent::new(WM_EV_POINTER_BUTTON, button::LEFT, 0, 0)));
        assert_eq!(c.focused(), Some(2));
        c.compose(&mut fetch_solid(&sizes), &mut scratch);
        assert_eq!(px(&c, 0, 300), BORDER_UNFOCUSED);
        assert_eq!(px(&c, 320, 300), BORDER_FOCUSED);

        // Keys go to the focused window; Alt+Tab is the window manager's.
        out.clear();
        let key_h = WmInputEvent::new(WM_EV_KEY, input::keycode::KEY_H as i32, 1, 0);
        c.handle_input(key_h, &mut out);
        assert_eq!(out, vec![(2, key_h)]);
        out.clear();
        c.handle_input(WmInputEvent::new(WM_EV_KEY, input::keycode::TAB as i32, 1, crate::surface::mods::ALT), &mut out);
        assert_eq!(out, vec![(2, WmInputEvent::new(WM_EV_FOCUS, 0, 0, 0)), (1, WmInputEvent::new(WM_EV_FOCUS, 1, 0, 0))]);
        assert_eq!(c.focused(), Some(1));

        // Damage is clipped: a commit of window 2 redraws its content area and nothing else.
        c.compose(&mut fetch_solid(&sizes), &mut scratch);
        let sentinel = 0x00AB_CDEF;
        c.frame[300 * 640 + 100] = sentinel; // inside window 1
        c.frame[2 * 640 + 600] = sentinel; // in the top bar
        assert!(c.note_generation(2, 2));
        assert!(!c.note_generation(2, 2));
        let drawn = c.compose(&mut fetch_solid(&sizes), &mut scratch);
        assert_eq!(drawn, Some(WmRect::new(322, 44, 316, 434)));
        assert_eq!(px(&c, 100, 300), sentinel);
        assert_eq!(px(&c, 600, 2), sentinel);
        assert_eq!(c.compose(&mut fetch_solid(&sizes), &mut scratch), None);

        // Window 2 goes: window 1 takes the whole desk and hears its new size.
        out.clear();
        c.remove_window(2, &mut out);
        assert_eq!(out, vec![(1, WmInputEvent::new(WM_EV_RESIZE, 636, 434, 0))]);
        assert_eq!(c.window(1).unwrap().frame, WmRect::new(0, 24, 640, 456));
        assert_eq!(c.focused(), Some(1));
        c.compose(&mut fetch_solid(&[(1, 636, 434)]), &mut scratch);
        assert_eq!(px(&c, 482, 260), color_of(1));
        assert_eq!(px(&c, 639, 300), BORDER_FOCUSED);
    }

    #[test]
    fn cursor_excluded_from_composited_fb() {
        let mut c = Compositor::new(640, 480);
        let mut out = Vec::new();
        c.add_window(1, "one", &mut out);
        c.note_generation(1, 1);
        let sizes = [(1, 636, 434)];
        let mut scratch = Vec::new();
        c.compose(&mut fetch_solid(&sizes), &mut scratch);
        let (cx, cy) = (200, 200);
        c.handle_input(mv(cx, cy), &mut out);
        c.compose(&mut fetch_solid(&sizes), &mut scratch);
        assert_eq!(c.cursor(), (cx, cy));
        // The frame under the cursor holds the window's pixels, not one of the cursor's.
        let rect = cursor_rect(cx, cy);
        for y in rect.y..rect.bottom() {
            for x in rect.x..rect.right() {
                assert_eq!(px(&c, x, y), color_of(1), "the compositor's frame has a cursor pixel at ({x}, {y})");
            }
        }
        // The screen's copy has the arrow at (cx, cy).
        let mut gop = c.frame.clone();
        overlay_cursor(&mut gop, 640, 480, cx, cy);
        assert_eq!(gop[cy as usize * 640 + cx as usize], CURSOR_OUTLINE);
        assert_eq!(gop[(cy as usize + 3) * 640 + cx as usize + 1], CURSOR_FILL);
        assert_eq!(gop[cy as usize * 640 + cx as usize + 5], color_of(1));
        let differ = gop.iter().zip(&c.frame).filter(|(a, b)| a != b).count();
        assert!(differ > 50 && differ <= (CURSOR_W * CURSOR_H) as usize, "{differ} pixels differ");
        // Moving the cursor changes nothing of the frame outside the top bar.
        let before = c.frame.clone();
        c.handle_input(mv(400, 300), &mut out);
        c.compose(&mut fetch_solid(&sizes), &mut scratch);
        let top = (TOP_BAR_H * 640) as usize;
        assert_eq!(&before[top..], &c.frame[top..]);
    }

    /// The operations of a GPU scene run on the CPU, as the image's GPU runs them; window
    /// surfaces are `color_of(id)`.
    fn run_scene(w: u32, h: u32, ops: &[WmGpuOp], chrome: &[u32]) -> Vec<u32> {
        let mut out = vec![0u32; (w * h) as usize];
        for op in ops {
            for y in op.dst_y..op.dst_y + op.height {
                for x in op.dst_x..op.dst_x + op.width {
                    let (dx, dy) = (x - op.dst_x, y - op.dst_y);
                    let at = (y * w + x) as usize;
                    out[at] = match op.kind {
                        WM_GPU_OP_FILL_RECT => op.color,
                        WM_GPU_OP_BLIT_SURFACE => crate::surface::wm_blend_pixel(color_of(op.surface_id), out[at], op.alpha as u8),
                        WM_GPU_OP_BLIT_CHROME => chrome[(op.surface_id + dy * op.src_x + dx) as usize],
                        k => panic!("op kind {k}"),
                    };
                }
            }
        }
        out
    }

    #[test]
    fn gpu_scene_tiling_floating_alpha_clip_and_stable_topology_hash() {
        let mut c = Compositor::new(640, 480);
        let mut out = Vec::new();
        for (id, name) in [(1, "demo_live"), (2, "demo_input"), (3, "demo_gpu")] {
            c.add_window(id, name, &mut out);
            c.note_generation(id, 1);
        }
        let frames: Vec<WmRect> = c.windows().iter().map(|w| w.frame).collect();
        assert_eq!(frames, vec![WmRect::new(0, 24, 213, 456), WmRect::new(213, 24, 213, 456), WmRect::new(426, 24, 214, 456)]);
        let sizes = [(1, 209, 434), (2, 209, 434), (3, 210, 434)];
        let mut size_of = |id: u32| sizes.iter().find(|s| s.0 == id).map(|s| (s.1, s.2));
        let (mut ops, mut chrome) = (Vec::new(), Vec::new());

        // The CPU's frame and the scene's agree pixel for pixel while nothing floats.
        let mut cpu = Compositor::new(640, 480);
        for (id, name) in [(1, "demo_live"), (2, "demo_input"), (3, "demo_gpu")] {
            cpu.add_window(id, name, &mut out);
            cpu.note_generation(id, 1);
        }
        let mut scratch = Vec::new();
        cpu.compose(&mut fetch_solid(&sizes), &mut scratch);
        let desc = c.build_gpu_scene(&mut ops, &mut chrome, &mut size_of).expect("a first scene");
        assert_eq!((desc.width, desc.height, desc.dirty), (640, 480, WmRect::new(0, 0, 640, 480)));
        assert_eq!(ops.len(), 1 + 3 * (4 + 1 + 1) + 1, "desk, then 4 strips, a titlebar and a blit per window, then the top bar");
        assert_eq!((ops[0].kind, ops[0].dst_y, ops[0].width, ops[0].color), (WM_GPU_OP_FILL_RECT, 24, 640, DESKTOP_BG), "the desk is one full-width fill");
        let last = ops[ops.len() - 1];
        assert_eq!((last.kind, last.surface_id, last.src_x, last.width, last.height), (WM_GPU_OP_BLIT_CHROME, 0, 640, 640, 24), "the top bar last, from chrome pixel 0");
        let blits: Vec<(u32, u32, u32, u32, u32)> = ops.iter().filter(|o| o.kind == WM_GPU_OP_BLIT_SURFACE).map(|o| (o.surface_id, o.dst_x, o.width, o.height, o.alpha)).collect();
        assert_eq!(blits, vec![(1, 2, 209, 434, 255), (2, 215, 209, 434, 255), (3, 428, 210, 434, 255)]);
        let gpu = run_scene(640, 480, &ops, &chrome);
        let differ = gpu.iter().zip(&cpu.frame).position(|(a, b)| a != b);
        assert_eq!(differ, None, "the scene and compose differ at pixel {differ:?}");
        let hash0 = desc.topology_hash;

        // A commit (an animation frame) changes pixels only: the same hash, its content dirty.
        c.note_generation(1, 2);
        let desc = c.build_gpu_scene(&mut ops, &mut chrome, &mut size_of).unwrap();
        assert_eq!((desc.topology_hash, desc.dirty), (hash0, WmRect::new(2, 44, 209, 434)));
        // A pointer move changes the top bar's text, not the shape.
        c.handle_input(mv(100, 300), &mut out);
        let desc = c.build_gpu_scene(&mut ops, &mut chrome, &mut size_of).unwrap();
        assert_eq!((desc.topology_hash, desc.cursor_x, desc.cursor_y), (hash0, 100, 300));
        assert!(c.build_gpu_scene(&mut ops, &mut chrome, &mut size_of).is_none(), "nothing damaged, no scene");

        // Window 3 dragged by its titlebar from (530, 34) to (470, 134): it floats at
        // (366, 124), translucent, clipped at the screen's bottom; the two others tile in halves.
        out.clear();
        c.handle_input(mv(530, 34), &mut out);
        c.handle_input(WmInputEvent::new(WM_EV_POINTER_BUTTON, button::LEFT, 1, 0), &mut out);
        c.handle_input(mv(470, 134), &mut out);
        c.handle_input(WmInputEvent::new(WM_EV_POINTER_BUTTON, button::LEFT, 0, 0), &mut out);
        assert_eq!(c.window(3).unwrap().frame, WmRect::new(366, 124, 214, 456));
        assert!(c.window(3).unwrap().floating);
        let sizes = [(1, 316, 434), (2, 316, 434), (3, 210, 434)];
        let mut size_of = |id: u32| sizes.iter().find(|s| s.0 == id).map(|s| (s.1, s.2));
        let desc = c.build_gpu_scene(&mut ops, &mut chrome, &mut size_of).unwrap();
        assert_ne!(desc.topology_hash, hash0);
        let floating = ops.iter().find(|o| o.kind == WM_GPU_OP_BLIT_SURFACE && o.surface_id == 3).unwrap();
        assert_eq!((floating.dst_x, floating.dst_y, floating.width, floating.height, floating.alpha), (368, 144, 210, 336, u32::from(FLOATING_ALPHA)), "clipped to the screen's 480 rows");
        assert!(ops.iter().all(|o| o.dst_y + o.height <= 480 && o.dst_x + o.width <= 640), "every operation on the screen");
        assert_eq!(ops.iter().rposition(|o| o.surface_id == 3 && o.kind == WM_GPU_OP_BLIT_SURFACE), Some(ops.len() - 2), "the floating window is drawn last, under the top bar");
        let gpu = run_scene(640, 480, &ops, &chrome);
        assert_eq!(gpu[(160 * 640 + 384) as usize], crate::surface::wm_blend_pixel(color_of(3), color_of(2), FLOATING_ALPHA), "window 3 blended over window 2");
        assert_eq!(gpu[(200 * 640 + 366) as usize], BORDER_FOCUSED, "the dragged window has the focus and an opaque border");
        assert_eq!(gpu[(300 * 640 + 100) as usize], color_of(1));

        // Past WM_GPU_MAX_OPS the scene is refused and the damage stays for compose.
        let mut many = Compositor::new(640, 480);
        for id in 1..=25 {
            many.add_window(id, "w", &mut out);
        }
        assert!(many.build_gpu_scene(&mut ops, &mut chrome, &mut |_| None).is_none());
        assert_eq!(many.damage(), many.screen(), "the damage is kept for the CPU path");
        assert!(ops.is_empty() && chrome.is_empty());
    }
}
