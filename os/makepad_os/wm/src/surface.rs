//! What the window manager, the image's surface host and the apps share: the C-ABI types of the
//! `mkp_wm_*` functions, window geometry, and clipped fills and blits of `0x00RRGGBB` pixels.
//!
//! Every pixel buffer here is `0x00RRGGBB`, one `u32` per pixel, rows `stride` pixels apart;
//! the image converts to the screen's own byte order only when it writes the screen.

/// `a` = x, `b` = y. In the queue to the window manager: screen pixels; to an app: pixels of its
/// surface (its window's content area).
pub const WM_EV_POINTER_MOVE: u32 = 1;
/// `a` = button (`button::*`), `b` = down (0/1).
pub const WM_EV_POINTER_BUTTON: u32 = 2;
/// `a` = Makepad `KeyCode` ordinal (`input::keycode`), `b` = down (0/1).
pub const WM_EV_KEY: u32 = 3;
/// `a` = dx, `b` = dy, in 1/120 of a wheel notch.
pub const WM_EV_SCROLL: u32 = 4;
/// `a` = focused (0/1).
pub const WM_EV_FOCUS: u32 = 5;
/// `a` = width, `b` = height: the content area the surface should have now.
pub const WM_EV_RESIZE: u32 = 6;
pub const WM_EV_CLOSE: u32 = 7;
/// `a` = payload_id, `b` = byte_len (UTF-8 payload fetched via `mkp_wm_take_event_bytes`).
pub const WM_EV_TEXT_UTF8: u32 = 8;
/// `a` = payload_id, `b` = `(hl_start_u16 << 16) | hl_end_u16`.
pub const WM_EV_IME_PREEDIT: u32 = 9;
/// `a` = payload_id, `b` = byte_len.
pub const WM_EV_IME_COMMIT: u32 = 10;
/// `a` = 0, `b` = 0: active IME composition cancelled.
pub const WM_EV_IME_CANCEL: u32 = 11;
/// `a` = request_id_lo, `b` = payload_id.
pub const WM_EV_CLIPBOARD_READY: u32 = 12;

/// Pack IME preedit highlight byte range `(start, end)` into `WmInputEvent::b`.
pub const fn pack_ime_highlight(start: u16, end: u16) -> i32 {
    (((start as u32) << 16) | (end as u32)) as i32
}

/// Unpack IME preedit highlight byte range `(start, end)` from `WmInputEvent::b`.
pub const fn unpack_ime_highlight(b: i32) -> (u16, u16) {
    let bits = b as u32;
    ((bits >> 16) as u16, (bits & 0xFFFF) as u16)
}

/// Modifier bits of `WmInputEvent::mods` (Desk Link's `mods` + international/lock/repeat bits).
pub mod mods {
    pub const SHIFT: u32 = 1;
    pub const CONTROL: u32 = 2;
    pub const ALT: u32 = 4;
    pub const LOGO: u32 = 8;
    pub const ALTGR: u32 = 16;
    pub const CAPS_LOCK: u32 = 32;
    pub const NUM_LOCK: u32 = 64;
    pub const REPEAT: u32 = 128;
}

/// Pointer buttons (Desk Link's `button`).
pub mod button {
    pub const LEFT: i32 = 0;
    pub const RIGHT: i32 = 1;
    pub const MIDDLE: i32 = 2;
    pub const BACK: i32 = 3;
    pub const FORWARD: i32 = 4;
}

/// Cursor shapes (indices of Desk Link's `CURSOR_SHAPES`).
pub mod cursor_shape {
    pub const HIDDEN: u8 = 0;
    pub const DEFAULT: u8 = 1;
    pub const ARROW: u8 = 4;
}

/// The status bar across the top of the screen.
pub const TOP_BAR_H: u32 = 24;
/// From a window's top edge to its content: the top border and the titlebar.
pub const TITLEBAR_H: u32 = 20;
/// A window's border on its left, right and bottom edges (and the top of its titlebar).
pub const BORDER: u32 = 2;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WmRect {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WmSurfaceDesc {
    pub surface_id: u32,
    pub width: u32,
    pub height: u32,
    /// Pixels from one row to the next.
    pub stride: u32,
    /// The writable back buffer (`0x00RRGGBB`, `stride * height` pixels) of a trusted domain's
    /// own surface; 0 in what the window manager reads.
    pub back_ptr: u64,
    /// Counts commits: what the window manager compares to see new pixels.
    pub generation: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WmInputEvent {
    pub kind: u32,
    pub a: i32,
    pub b: i32,
    pub mods: u32,
    pub timestamp_ns: u64,
}

/// What the compositor's last frame was (48 bytes, no hidden padding).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WmFrameSnapshot {
    pub width: u32,
    pub height: u32,
    pub frame_seq: u64,
    pub built_ns: u64,
    pub dirty: WmRect,
    /// 0..=65535 over the screen's width (`px_to_norm`).
    pub cursor_x: u16,
    /// 0..=65535 over the screen's height.
    pub cursor_y: u16,
    pub cursor_shape: u8,
    pub cursor_visible: u8,
    pub _pad: [u8; 2],
}

// --- the GPU compositor's scene (`mkp_wm_gpu_present_scene`) ------------------------------------

/// Fills `dst_x, dst_y, width, height` with `color`.
pub const WM_GPU_OP_FILL_RECT: u32 = 1;
/// Puts the rectangle `src_x, src_y` (size `width, height`) of surface `surface_id` at
/// `dst_x, dst_y`, over what is there at `alpha`.
pub const WM_GPU_OP_BLIT_SURFACE: u32 = 2;
/// Puts `width x height` pixels of the scene's chrome (from pixel `surface_id` of it, rows
/// `src_x` pixels apart) at `dst_x, dst_y`.
pub const WM_GPU_OP_BLIT_CHROME: u32 = 3;
/// The most operations one scene holds.
pub const WM_GPU_MAX_OPS: usize = 128;
/// How opaque a floating window's content is over what lies under it.
pub const FLOATING_ALPHA: u8 = 216;

/// One drawing operation of a GPU scene (40 bytes, no padding). Every rectangle is on the
/// screen already (clipped by the window manager).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WmGpuOp {
    pub kind: u32,
    /// `BLIT_SURFACE`: the surface; `BLIT_CHROME`: the first pixel in the chrome; `FILL_RECT`: 0.
    pub surface_id: u32,
    /// `BLIT_SURFACE`: the column of the surface; `BLIT_CHROME`: the chrome's row stride in
    /// pixels; `FILL_RECT`: 0.
    pub src_x: u32,
    /// `BLIT_SURFACE`: the row of the surface; otherwise 0.
    pub src_y: u32,
    pub dst_x: u32,
    pub dst_y: u32,
    pub width: u32,
    pub height: u32,
    /// `FILL_RECT`: `0x00RRGGBB`; otherwise 0.
    pub color: u32,
    /// 0..=255; 255 is opaque.
    pub alpha: u32,
}

/// What a GPU scene is (40 bytes, no padding).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WmGpuFrameDesc {
    pub width: u32,
    pub height: u32,
    /// Changes exactly when the operations do (rectangles, surfaces, colours, alpha, chrome
    /// offsets), not when only pixels do: the image replays the same GPU graph while it holds.
    pub topology_hash: u64,
    /// The rectangle of the screen that changed since the last scene.
    pub dirty: WmRect,
    /// Screen pixels (as `mkp_wm_present_frame` takes them).
    pub cursor_x: u16,
    pub cursor_y: u16,
    pub cursor_shape: u8,
    pub cursor_visible: u8,
    pub _pad: [u8; 2],
}

/// The GPU compositor's counts (64 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WmGpuStats {
    pub frames_composed: u64,
    pub graph_replays: u64,
    pub graph_rebuilds: u64,
    /// Doorbells the composition rang (an app's own GPU work is not counted).
    pub doorbells: u64,
    pub gpu_surface_blits: u64,
    pub blend_dispatches: u64,
    pub fill_dispatches: u64,
    pub vram_live_allocs: u64,
}

/// One channel of `wm_blend_pixel`: the exact rounded `(s * a + d * (255 - a)) / 255`.
const fn wm_blend_ch(src: u32, dst: u32, a: u32, inv: u32, shift: u32) -> u32 {
    let s = (src >> shift) & 0xFF;
    let d = (dst >> shift) & 0xFF;
    let t = s * a + d * inv + 128;
    ((t + (t >> 8)) >> 8) << shift
}

/// One `0x00RRGGBB` pixel of `src` over `dst` at `alpha`: `alpha` 255 gives `src`, 0 gives
/// `dst` (both without their top byte). The GPU's `wm_blend_rect` computes the same integers.
pub const fn wm_blend_pixel(src: u32, dst: u32, alpha: u8) -> u32 {
    let a = alpha as u32;
    let inv = 255 - a;
    wm_blend_ch(src, dst, a, inv, 0) | wm_blend_ch(src, dst, a, inv, 8) | wm_blend_ch(src, dst, a, inv, 16)
}

/// FNV-1a's offset basis: the hash of nothing.
pub const FNV1A_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;

/// `hash` with the 8 little-endian bytes of `v` folded in (FNV-1a).
pub fn fnv1a_u64(hash: u64, v: u64) -> u64 {
    let mut h = hash;
    for b in v.to_le_bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01B3);
    }
    h
}

impl WmInputEvent {
    pub const fn new(kind: u32, a: i32, b: i32, mods: u32) -> Self {
        Self { kind, a, b, mods, timestamp_ns: 0 }
    }
}

impl WmRect {
    pub const fn new(x: i32, y: i32, w: u32, h: u32) -> Self {
        Self { x, y, w, h }
    }

    pub fn is_empty(&self) -> bool {
        self.w == 0 || self.h == 0
    }

    pub fn right(&self) -> i32 {
        self.x + self.w as i32
    }

    pub fn bottom(&self) -> i32 {
        self.y + self.h as i32
    }

    pub fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x && py >= self.y && px < self.right() && py < self.bottom()
    }

    /// The overlap of both; empty (0 x 0) when there is none.
    pub fn intersect(&self, other: WmRect) -> WmRect {
        let (x0, y0) = (self.x.max(other.x), self.y.max(other.y));
        let (x1, y1) = (self.right().min(other.right()), self.bottom().min(other.bottom()));
        if self.is_empty() || other.is_empty() || x1 <= x0 || y1 <= y0 {
            return WmRect::default();
        }
        WmRect::new(x0, y0, (x1 - x0) as u32, (y1 - y0) as u32)
    }

    /// The smallest rectangle holding both; an empty one counts as nothing.
    pub fn union(&self, other: WmRect) -> WmRect {
        if self.is_empty() {
            return other;
        }
        if other.is_empty() {
            return *self;
        }
        let (x0, y0) = (self.x.min(other.x), self.y.min(other.y));
        let (x1, y1) = (self.right().max(other.right()), self.bottom().max(other.bottom()));
        WmRect::new(x0, y0, (x1 - x0) as u32, (y1 - y0) as u32)
    }
}

/// `v` (0..=65535 over the screen, as an absolute pointer reports it) in pixels of a dimension
/// of `dim`: 49152 of 640 is 480, 32768 of 480 is 240, 65535 is `dim - 1`.
pub fn abs_to_px(v: i32, dim: u32) -> i32 {
    (((v.clamp(0, 65535) as u32) * dim) >> 16) as i32
}

/// A pixel of a dimension of `dim` as 0..=65535 over the screen (rounded to the nearest).
pub fn px_to_norm(px: i32, dim: u32) -> u16 {
    if dim == 0 {
        return 0;
    }
    ((((px.clamp(0, dim as i32 - 1) as u32) * 65536 + dim / 2) / dim).min(65535)) as u16
}

/// A window's content area: inside its border, below its titlebar.
pub fn content_rect(frame: WmRect) -> WmRect {
    let w = frame.w.saturating_sub(2 * BORDER);
    let h = frame.h.saturating_sub(TITLEBAR_H + BORDER);
    WmRect::new(frame.x + BORDER as i32, frame.y + TITLEBAR_H as i32, w, h)
}

/// A window's titlebar, its top border included: where a drag starts.
pub fn titlebar_rect(frame: WmRect) -> WmRect {
    WmRect::new(frame.x, frame.y, frame.w, TITLEBAR_H.min(frame.h))
}

/// Fills `rect` of `dst` (`dst_w` x `dst_h`, rows `dst_w` apart) with `color`, only where it is
/// inside `clip`.
pub fn fill_rect(dst: &mut [u32], dst_w: u32, dst_h: u32, rect: WmRect, color: u32, clip: WmRect) {
    let area = rect.intersect(clip).intersect(WmRect::new(0, 0, dst_w, dst_h));
    if area.is_empty() {
        return;
    }
    for row in area.y..area.bottom() {
        let start = row as usize * dst_w as usize + area.x as usize;
        for pixel in &mut dst[start..start + area.w as usize] {
            *pixel = color;
        }
    }
}

/// Copies `src` (`src_w` x `src_h`, rows `src_stride` apart) to `dst` (`dst_w` x `dst_h`, rows
/// `dst_w` apart) with its top-left corner at `(dx, dy)`, only where it lands inside `clip`
/// and the buffer. Returns the rectangle of `dst` written. A `src` shorter than its size says
/// is copied as far as it goes.
#[allow(clippy::too_many_arguments)]
pub fn blit(dst: &mut [u32], dst_w: u32, dst_h: u32, dx: i32, dy: i32, src: &[u32], src_w: u32, src_h: u32, src_stride: u32, clip: WmRect) -> WmRect {
    let area = WmRect::new(dx, dy, src_w, src_h).intersect(clip).intersect(WmRect::new(0, 0, dst_w, dst_h));
    if area.is_empty() || src_stride < src_w {
        return WmRect::default();
    }
    let (sx, sy) = ((area.x - dx) as usize, (area.y - dy) as usize);
    let w = area.w as usize;
    for row in 0..area.h as usize {
        let s = (sy + row) * src_stride as usize + sx;
        if s + w > src.len() {
            break;
        }
        let d = (area.y as usize + row) * dst_w as usize + area.x as usize;
        dst[d..d + w].copy_from_slice(&src[s..s + w]);
    }
    area
}

/// Where a point falls on a window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hit {
    Outside,
    Titlebar,
    /// Content-local pixels.
    Content(i32, i32),
    Border,
}

/// One window of the window manager: the surface it shows and where.
#[derive(Clone, Debug)]
pub struct WmWindow {
    pub surface_id: u32,
    pub title: String,
    /// The whole window, border and titlebar included.
    pub frame: WmRect,
    /// Taken out of the tiling by a titlebar drag: keeps its own frame.
    pub floating: bool,
    /// The surface's last commit the compositor drew.
    pub generation: u64,
    /// The content size last sent to the app as `WM_EV_RESIZE` (0 x 0: none yet).
    pub sent_w: u32,
    pub sent_h: u32,
}

impl WmWindow {
    pub fn new(surface_id: u32, title: &str) -> Self {
        Self { surface_id, title: title.to_string(), frame: WmRect::default(), floating: false, generation: 0, sent_w: 0, sent_h: 0 }
    }

    pub fn content(&self) -> WmRect {
        content_rect(self.frame)
    }

    pub fn titlebar(&self) -> WmRect {
        titlebar_rect(self.frame)
    }

    pub fn hit(&self, px: i32, py: i32) -> Hit {
        if !self.frame.contains(px, py) {
            return Hit::Outside;
        }
        let content = self.content();
        if content.contains(px, py) {
            return Hit::Content(px - content.x, py - content.y);
        }
        if self.titlebar().contains(px, py) {
            return Hit::Titlebar;
        }
        Hit::Border
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abi_sizes_are_fixed() {
        assert_eq!(std::mem::size_of::<WmRect>(), 16);
        assert_eq!(std::mem::size_of::<WmSurfaceDesc>(), 32);
        assert_eq!(std::mem::size_of::<WmInputEvent>(), 24);
        assert_eq!(std::mem::size_of::<WmFrameSnapshot>(), 48);
        assert_eq!(std::mem::align_of::<WmFrameSnapshot>(), 8);
    }

    #[test]
    fn gpu_scene_abi_sizes_and_blend_pixel_exact() {
        assert_eq!(std::mem::size_of::<WmGpuOp>(), 40);
        assert_eq!(std::mem::size_of::<WmGpuFrameDesc>(), 40);
        assert_eq!(std::mem::align_of::<WmGpuFrameDesc>(), 8);
        assert_eq!(std::mem::size_of::<WmGpuStats>(), 64);
        for (s, d) in [(0x00E0_3040u32, 0x0020_2830u32), (0xFFFF_FFFF, 0x0000_0000), (0x0001_80FF, 0xAAFE_7F00)] {
            assert_eq!(wm_blend_pixel(s, d, 255), s & 0x00FF_FFFF, "alpha 255 is the source");
            assert_eq!(wm_blend_pixel(s, d, 0), d & 0x00FF_FFFF, "alpha 0 is the destination");
        }
        assert_eq!(wm_blend_pixel(0x00E0_3040, 0x0020_2830, FLOATING_ALPHA), 0x00C3_2F3E, "crimson over demo_input's background");
        assert_eq!(wm_blend_pixel(0x00FF_FFFF, 0, 128), 0x0080_8080);
        // FNV-1a: order matters, and the basis is the standard one.
        assert_ne!(fnv1a_u64(fnv1a_u64(FNV1A_OFFSET, 1), 2), fnv1a_u64(fnv1a_u64(FNV1A_OFFSET, 2), 1));
        assert_eq!(fnv1a_u64(FNV1A_OFFSET, 0), 0xa8c7_f832_281a_39c5, "eight zero bytes");
    }

    #[test]
    fn rects_intersect_and_union() {
        let a = WmRect::new(0, 0, 10, 10);
        let b = WmRect::new(5, 5, 10, 10);
        assert_eq!(a.intersect(b), WmRect::new(5, 5, 5, 5));
        assert_eq!(a.union(b), WmRect::new(0, 0, 15, 15));
        assert!(a.intersect(WmRect::new(10, 0, 5, 5)).is_empty());
        assert_eq!(WmRect::default().union(b), b);
    }

    #[test]
    fn blit_is_clipped_to_clip_and_buffer() {
        let mut dst = vec![0u32; 8 * 8];
        let src = vec![7u32; 4 * 4];
        let wrote = blit(&mut dst, 8, 8, 6, -2, &src, 4, 4, 4, WmRect::new(0, 0, 8, 8));
        assert_eq!(wrote, WmRect::new(6, 0, 2, 2));
        assert_eq!(dst.iter().filter(|&&p| p == 7).count(), 4);
        assert_eq!(dst[7], 7);
        assert_eq!(dst[8 + 6], 7);
        assert_eq!(dst[2 * 8 + 6], 0);
    }

    #[test]
    fn content_and_hits() {
        let mut win = WmWindow::new(1, "w");
        win.frame = WmRect::new(320, 24, 320, 456);
        assert_eq!(win.content(), WmRect::new(322, 44, 316, 434));
        assert_eq!(win.hit(482, 260), Hit::Content(160, 216));
        assert_eq!(win.hit(400, 30), Hit::Titlebar);
        assert_eq!(win.hit(320, 300), Hit::Border);
        assert_eq!(win.hit(10, 300), Hit::Outside);
    }
}
