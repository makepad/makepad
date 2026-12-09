//! Multi-head geometry and hot-plug state, shared by every display engine: which heads are
//! connected, the mode and HiDPI scale of each, where each sits on the virtual desktop, and
//! where the cursor may go.
//!
//! Extended: active heads side by side from x = 0, top-aligned, the primary first and the
//! others in head order. Mirrored: every
//! head at (0, 0). Rectangles are in each head's own pixels (a 4K head is 3840 wide whatever
//! its scale); the scale travels with the head for the compositor to apply. The layout is
//! recomputed whole on every change, so a hot-plug never leaves a stale position behind.
//! Fixed size, no allocation; every operation is O(MAX_HEADS).
#![forbid(unsafe_code)]

use crate::edid::{DisplayMode, ParsedEdid, VrrRange};

pub const MAX_HEADS: usize = 4;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DisplayRect {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

impl DisplayRect {
    pub const fn contains(&self, x: i32, y: i32) -> bool {
        let (dx, dy) = (x as i64 - self.x as i64, y as i64 - self.y as i64);
        dx >= 0 && dy >= 0 && dx < self.w as i64 && dy < self.h as i64
    }
    /// The point of the rectangle closest to `(x, y)` and its squared distance.
    fn nearest(&self, x: i32, y: i32) -> (i32, i32, i128) {
        let cx = (x as i64).clamp(self.x as i64, self.x as i64 + self.w as i64 - 1);
        let cy = (y as i64).clamp(self.y as i64, self.y as i64 + self.h as i64 - 1);
        let (dx, dy) = ((cx - x as i64) as i128, (cy - y as i64) as i128);
        (cx as i32, cy as i32, dx * dx + dy * dy)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectorKind {
    DisplayPort,
    Hdmi,
    MipiDsi,
    Edp,
    Virtual,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArrangeMode {
    Extended,
    Mirrored,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisplayHead {
    pub head_id: u8,
    /// GPU-specific output bit/id (NVIDIA displayId, RK3399 VOP id).
    pub display_id: u32,
    pub connector: ConnectorKind,
    pub connected: bool,
    pub active: bool,
    pub mode: DisplayMode,
    /// Position in virtual desktop pixels.
    pub rect: DisplayRect,
    pub scale_pct: u16,
    pub vrr: Option<VrrRange>,
    pub brightness_pct: Option<u8>,
    pub name: [u8; 13],
    pub name_len: u8,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DisplayLayout {
    pub arrange: ArrangeMode,
    pub primary_head: u8,
    pub heads: [Option<DisplayHead>; MAX_HEADS],
}

impl DisplayLayout {
    pub const fn empty() -> Self {
        Self { arrange: ArrangeMode::Extended, primary_head: 0, heads: [None; MAX_HEADS] }
    }

    pub fn head(&self, head_id: u8) -> Option<&DisplayHead> {
        self.heads.get(usize::from(head_id))?.as_ref()
    }

    pub fn head_mut(&mut self, head_id: u8) -> Option<&mut DisplayHead> {
        self.heads.get_mut(usize::from(head_id))?.as_mut()
    }

    /// Active heads, primary first, then by head id.
    fn active(&self) -> impl Iterator<Item = &DisplayHead> {
        let p = self.primary_head;
        let primary = self.head(p).filter(|h| h.active);
        primary.into_iter().chain(self.heads.iter().flatten().filter(move |h| h.active && h.head_id != p))
    }

    /// Updates head presence + EDID, re-lays out monitors cleanly, returns `true` if layout changed.
    /// `edid` None: the head was unplugged. A head whose sink is the same as before keeps
    /// its chosen mode, scale and brightness.
    pub fn apply_hotplug(&mut self, head_id: u8, display_id: u32, connector: ConnectorKind, edid: Option<&ParsedEdid>) -> bool {
        let i = usize::from(head_id);
        if i >= MAX_HEADS {
            return false;
        }
        let before = self.clone();
        match edid {
            None => self.heads[i] = None,
            Some(e) => {
                let old = self.heads[i].filter(|h| h.display_id == display_id && h.connector == connector && h.name[..] == e.name[..] && e.modes().iter().any(|m| m.same_timing(&h.mode)));
                self.heads[i] = Some(match old {
                    Some(h) => DisplayHead { connected: true, active: true, vrr: e.vrr, ..h },
                    None => DisplayHead {
                        head_id,
                        display_id,
                        connector,
                        connected: true,
                        active: true,
                        mode: e.preferred_mode,
                        rect: DisplayRect::default(),
                        scale_pct: e.recommended_scale_pct(),
                        vrr: e.vrr,
                        brightness_pct: None,
                        name: e.name,
                        name_len: e.name_len,
                    },
                });
            }
        }
        if self.head(self.primary_head).is_none() {
            // Promote the lowest surviving head (or keep the id until one appears).
            self.primary_head = self.heads.iter().flatten().map(|h| h.head_id).next().unwrap_or(self.primary_head);
        }
        self.relayout();
        *self != before
    }

    pub fn set_arrange(&mut self, mode: ArrangeMode) {
        self.arrange = mode;
        self.relayout();
    }

    /// A new mode (and optionally scale) for a present head; false for an absent head or an
    /// empty mode.
    pub fn set_head_mode(&mut self, head_id: u8, mode: DisplayMode, scale_pct: Option<u16>) -> bool {
        if mode.hactive == 0 || mode.vactive == 0 {
            return false;
        }
        let Some(h) = self.head_mut(head_id) else { return false };
        h.mode = mode;
        if let Some(s) = scale_pct {
            h.scale_pct = s.clamp(100, 400);
        }
        self.relayout();
        true
    }

    fn relayout(&mut self) {
        let order: [Option<u8>; MAX_HEADS] = {
            let mut o = [None; MAX_HEADS];
            for (slot, h) in o.iter_mut().zip(self.active()) {
                *slot = Some(h.head_id);
            }
            o
        };
        let mut x: i64 = 0;
        for id in order.into_iter().flatten() {
            let arrange = self.arrange;
            let Some(h) = self.head_mut(id) else { continue };
            let (w, hh) = (h.mode.hactive, h.mode.vactive);
            let at = if arrange == ArrangeMode::Extended { x } else { 0 };
            h.rect = DisplayRect { x: at.min(i32::MAX as i64) as i32, y: 0, w, h: hh };
            x += i64::from(w);
        }
        for h in self.heads.iter_mut().flatten().filter(|h| !h.active) {
            h.rect = DisplayRect { x: 0, y: 0, w: 0, h: 0 };
        }
    }

    /// The bounding box of the active heads; empty when there are none.
    pub fn virtual_bounds(&self) -> DisplayRect {
        let mut it = self.active().map(|h| h.rect);
        let Some(first) = it.next() else { return DisplayRect::default() };
        let (mut x0, mut y0) = (first.x as i64, first.y as i64);
        let (mut x1, mut y1) = (x0 + first.w as i64, y0 + first.h as i64);
        for r in it {
            x0 = x0.min(r.x as i64);
            y0 = y0.min(r.y as i64);
            x1 = x1.max(r.x as i64 + r.w as i64);
            y1 = y1.max(r.y as i64 + r.h as i64);
        }
        DisplayRect { x: x0 as i32, y: y0 as i32, w: (x1 - x0) as u32, h: (y1 - y0) as u32 }
    }

    /// The head under `(x, y)` (the primary first when mirrored) and the point in its pixels.
    pub fn hit_test(&self, x: i32, y: i32) -> Option<(u8, u32, u32)> {
        let h = self.active().find(|h| h.rect.contains(x, y))?;
        Some((h.head_id, (x as i64 - h.rect.x as i64) as u32, (y as i64 - h.rect.y as i64) as u32))
    }

    /// `(x, y)` moved onto the nearest visible pixel: unchanged on a head, else the closest
    /// point of the closest head (so the cursor cannot get lost in the dead area beside a
    /// shorter monitor). `(0, 0)` with no heads.
    pub fn clamp_cursor(&self, x: i32, y: i32) -> (i32, i32) {
        let mut best: Option<(i32, i32, i128)> = None;
        for h in self.active().filter(|h| h.rect.w > 0 && h.rect.h > 0) {
            let n = h.rect.nearest(x, y);
            if best.map_or(true, |b| n.2 < b.2) {
                best = Some(n);
            }
        }
        best.map_or((0, 0), |(cx, cy, _)| (cx, cy))
    }
}

impl Default for DisplayLayout {
    fn default() -> Self {
        Self::empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::edid::{cta861_vic_mode, ParsedEdid};

    fn sink(vic: u8, width_mm: u16, name: &[u8]) -> ParsedEdid {
        let m = cta861_vic_mode(vic).unwrap();
        ParsedEdid::fixed_panel(m, width_mm, width_mm * 9 / 16, name)
    }

    #[test]
    fn display_layout_extended_mirrored_mixed_dpi_and_hotplug() {
        let uhd = sink(97, 600, b"MKP 4K");
        let fhd = sink(16, 527, b"MKP FHD");
        let mut l = DisplayLayout::empty();
        assert_eq!((l.virtual_bounds(), l.clamp_cursor(5, 5), l.hit_test(0, 0)), (DisplayRect::default(), (0, 0), None), "no heads");
        assert!(l.apply_hotplug(0, 0x100, ConnectorKind::DisplayPort, Some(&uhd)));
        assert!(l.apply_hotplug(1, 0x200, ConnectorKind::Hdmi, Some(&fhd)));
        assert!(!l.apply_hotplug(1, 0x200, ConnectorKind::Hdmi, Some(&fhd)), "the same sink again changes nothing");
        assert!(!l.apply_hotplug(7, 0x800, ConnectorKind::Hdmi, Some(&fhd)), "no head 7");
        let (h0, h1) = (*l.head(0).unwrap(), *l.head(1).unwrap());
        assert_eq!((h0.scale_pct, h1.scale_pct), (150, 100), "163 DPI vs 93 DPI");
        assert_eq!((h0.rect, h1.rect), (DisplayRect { x: 0, y: 0, w: 3840, h: 2160 }, DisplayRect { x: 3840, y: 0, w: 1920, h: 1080 }));
        assert_eq!(l.virtual_bounds(), DisplayRect { x: 0, y: 0, w: 5760, h: 2160 }, "extended bounding box");
        assert_eq!(l.primary_head, 0);

        // Hit-test across the boundary.
        assert_eq!(l.hit_test(3839, 100), Some((0, 3839, 100)));
        assert_eq!(l.hit_test(3840, 100), Some((1, 0, 100)));
        assert_eq!(l.hit_test(4000, 1500), None, "below the shorter monitor");
        assert_eq!(l.hit_test(-1, 0), None);
        // Clamping: off the right edge, into the dead area, past the top-left.
        assert_eq!(l.clamp_cursor(9000, 500), (5759, 500));
        assert_eq!(l.clamp_cursor(5000, 1200), (5000, 1079), "onto the 1080p head, not stuck in the gap");
        assert_eq!(l.clamp_cursor(3900, 2000), (3839, 2000), "the 4K head is closer");
        assert_eq!(l.clamp_cursor(-50, -50), (0, 0));
        assert_eq!(l.clamp_cursor(i32::MIN, i32::MAX), (0, 2159), "no overflow at the extremes");

        // A mode change re-lays out; an absent head refuses.
        let wqhd = DisplayMode { hactive: 2560, vactive: 1440, ..uhd.preferred_mode };
        assert!(l.set_head_mode(0, wqhd, Some(125)));
        assert_eq!((l.head(0).unwrap().scale_pct, l.head(1).unwrap().rect.x), (125, 2560));
        assert!(!l.set_head_mode(3, wqhd, None));
        assert!(l.set_head_mode(0, uhd.preferred_mode, Some(150)));

        // Mirrored: everything at the origin, bounds of the largest.
        l.set_arrange(ArrangeMode::Mirrored);
        assert_eq!((l.head(0).unwrap().rect.x, l.head(1).unwrap().rect.x), (0, 0));
        assert_eq!(l.virtual_bounds(), DisplayRect { x: 0, y: 0, w: 3840, h: 2160 });
        assert_eq!(l.hit_test(10, 10), Some((0, 10, 10)), "the primary answers first");
        l.set_arrange(ArrangeMode::Extended);

        // Unplugging the primary promotes the survivor, which moves to the origin.
        assert!(l.apply_hotplug(0, 0x100, ConnectorKind::DisplayPort, None));
        assert_eq!((l.primary_head, l.head(0), l.head(1).unwrap().rect.x), (1, None, 0));
        assert_eq!(l.virtual_bounds(), DisplayRect { x: 0, y: 0, w: 1920, h: 1080 });
        // Replugged, it comes back as a secondary to the right of the new primary.
        assert!(l.apply_hotplug(0, 0x100, ConnectorKind::DisplayPort, Some(&uhd)));
        assert_eq!((l.primary_head, l.head(0).unwrap().rect.x), (1, 1920));
        // A head whose sink changed takes the new sink's preferred mode and scale.
        l.head_mut(1).unwrap().brightness_pct = Some(40);
        assert!(l.apply_hotplug(1, 0x200, ConnectorKind::Hdmi, Some(&uhd)));
        assert_eq!((l.head(1).unwrap().mode.hactive, l.head(1).unwrap().brightness_pct), (3840, None));
    }
}
