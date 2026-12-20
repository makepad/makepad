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
//!
//! [`DisplayLayout`] is one GPU's heads. [`DisplayTopology`] and its companions are the
//! desktop over every GPU: arrangement, mirroring, pacing, pipe allocation, the mode
//! ladder and hot-plug reconciliation, with the Linux direct backend's semantics. Also
//! fixed size; over `n <= MAX_OUTPUTS` outputs a layout is O(n^3) at worst, on changes
//! only.
#![forbid(unsafe_code)]

mod modes;
mod output;
mod pacing;
mod pipes;
mod topology;

pub use modes::*;
pub use output::*;
pub use pacing::*;
pub use pipes::*;
pub use topology::*;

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
    /// USB-C DisplayPort alternate mode.
    UsbC,
    Other,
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

    fn out(gpu_id: u16, head: u8, display_id: u32) -> OutputId {
        OutputId { gpu_id, head, display_id }
    }

    /// An output whose monitor lists `modes` as (width, height, Hz), the first preferred.
    fn output(id: OutputId, kind: ConnectorKind, scale_pct: u16, modes: &[(u32, u32, u32)]) -> OutputDescriptor {
        let mut d = OutputDescriptor::new(id, kind, edid_fingerprint(&id.display_id.to_le_bytes()));
        d.scale_pct = scale_pct;
        for (i, &(w, h, hz)) in modes.iter().enumerate() {
            d.push_mode(OutputMode { preferred: i == 0, ..OutputMode::new(w, h, hz * 1000) });
        }
        d
    }

    fn rect(x: i32, y: i32, w: u32, h: u32) -> DisplayRect {
        DisplayRect { x, y, w, h }
    }

    fn slice(x: u32, y: u32, width: u32, height: u32) -> SliceRect {
        SliceRect { x, y, width, height }
    }

    #[test]
    fn cross_gpu_extended_mirrored_mixed_dpi_and_hotplug_promotion() {
        let (dp, edp, hdmi) = (out(1, 0, 0x100), out(0, 0, 1), out(1, 1, 0x200));
        let panel = output(edp, ConnectorKind::Edp, 200, &[(2880, 1800, 120)]);
        let ext = output(dp, ConnectorKind::DisplayPort, 125, &[(2560, 1440, 144)]);
        let tv = output(hdmi, ConnectorKind::Hdmi, 100, &[(1920, 1080, 60)]);
        let mut t = DisplayTopology::new();
        assert_eq!((t.layout().bounds, t.primary()), (DisplayRect::default(), None));
        assert!(t.connect(ext));
        assert_eq!(t.primary(), Some(dp));
        assert!(t.connect(panel));
        assert_eq!(t.primary(), Some(edp), "the built-in panel outranks a monitor");

        let l = t.layout();
        let (a, b) = (*l.placement(edp).unwrap(), *l.placement(dp).unwrap());
        assert_eq!((a.rect, b.rect), (rect(0, 0, 1440, 900), rect(1440, 0, 2048, 1152)), "200% and 125%");
        assert_eq!((a.slice, b.slice), (slice(0, 0, 2880, 1800), slice(2880, 0, 2560, 1440)));
        assert_eq!((a.scale_pct, b.scale_pct, l.bounds, l.composition), (200, 125, rect(0, 0, 3488, 1152), (5440, 1800)));

        // An overlapping or detached position snaps to the nearest free edge.
        for (asked, got) in [((1000, 100), (1440, 100)), ((100, 600), (100, 900)), ((5000, 0), (1440, 0)), ((-4000, 0), (0, 0)), ((0, 950), (0, 900))] {
            assert!(t.set_setting(dp, OutputSetting { position: Some(asked), ..Default::default() }));
            assert!(t.set_setting(edp, OutputSetting { position: Some((0, 0)), ..Default::default() }));
            let l = t.layout();
            let (a, b) = (l.placement(edp).unwrap().rect, l.placement(dp).unwrap().rect);
            if asked.0 < 0 {
                assert_eq!((b.x, a.x), (0, 2048), "left of the panel, moved to the origin");
            } else {
                assert_eq!((b.x - a.x, b.y - a.y), got, "{asked:?}");
            }
        }
        for id in [edp, dp] {
            assert!(t.set_setting(id, OutputSetting::default()));
        }

        // Mirrored: rendered once for the chosen output, letterboxed elsewhere.
        t.set_arrangement(DisplayArrangement::Mirrored { optimise_for: Some(dp) });
        let l = t.layout();
        let (a, b) = (*l.placement(edp).unwrap(), *l.placement(dp).unwrap());
        assert_eq!((a.screen, b.screen, a.rect, a.scale_pct), (0, 0, b.rect, 125));
        assert_eq!((l.composition, a.fit, b.fit), ((2560, 1440), slice(0, 90, 2880, 1620), slice(0, 0, 2560, 1440)));
        assert!(b.optimise && !a.optimise);
        t.set_arrangement(DisplayArrangement::Mirrored { optimise_for: None });
        assert_eq!(t.layout().composition, (2880, 1800), "the largest");

        // Extended with one mirror group, and an output turned off.
        t.set_arrangement(DisplayArrangement::Extended);
        assert!(t.connect(tv));
        assert!(t.set_setting(hdmi, OutputSetting { mirror_of: Some(dp), ..Default::default() }));
        let l = t.layout();
        assert_eq!((l.placement(hdmi).unwrap().screen, l.placement(dp).unwrap().screen, l.composition), (1, 1, (5440, 1800)));
        assert!(t.set_setting(edp, OutputSetting { enabled: false, scale_pct: Some(900), ..Default::default() }));
        assert_eq!((t.primary(), t.layout().placement(edp), t.scale_pct(edp)), (Some(dp), None, 400));
        assert!(t.set_setting(edp, OutputSetting::default()));

        // Unplugging the primary promotes a survivor; a replug does not take it back.
        assert_eq!(t.primary(), Some(edp));
        assert!(t.disconnect(edp));
        assert_eq!((t.primary(), t.layout().placement(dp).unwrap().rect.x), (Some(dp), 0));
        assert!(t.disconnect(dp) && t.connect(ext));
        assert_eq!(t.primary(), Some(hdmi), "an equal rank does not steal the primary");
        t.set_primary(Some(dp));
        assert_eq!(t.primary(), Some(dp));

        // A virtual desktop replaces the panels' own.
        let v = VirtualDisplay { width: 1920, height: 1080, refresh_mhz: 90_000, panels: VirtualPanels::Mirror };
        assert!(!t.set_virtual_display(Some(VirtualDisplay { width: 1, ..v })));
        assert!(t.set_virtual_display(Some(v)));
        let l = t.layout();
        assert_eq!((l.composition, l.placement(dp).unwrap().fit, t.pacing_candidates(0).1), ((1920, 1080), slice(0, 0, 2560, 1440), 0));
        assert!(t.set_virtual_display(Some(VirtualDisplay { panels: VirtualPanels::Off, ..v })));
        assert!(t.layout().placements().is_empty());

        // EDID descriptors carry the monitor's preferred mode, name and scale.
        let e = sink(97, 600, b"MKP 4K");
        let d = OutputDescriptor::from_edid(dp, ConnectorKind::UsbC, &e, edid_fingerprint(b"a"));
        assert_eq!((d.name_str(), d.scale_pct, d.preferred_mode().unwrap().width), ("MKP 4K", 150, 3840));
        assert_eq!(edid_fingerprint(b"a"), 0xaf63_dc4c_8601_ec8c);
    }

    #[test]
    fn head_allocator_picks_own_then_unlit_then_parked_then_gop() {
        let (a, b, c, d) = (out(2, 0, 1), out(2, 0, 2), out(2, 0, 4), out(2, 0, 8));
        let mut h = HeadAllocator::new(2, 3);
        h.set_boot_raster(0, a.display_id);
        h.set_boot_raster(2, 0x80);
        assert_eq!(h.pick_pipe(out(1, 0, 1), !0, &[]), None, "another GPU's output");
        assert_eq!(h.acquire(a, !0, &[a, b]), Some(PipePick::Own(0)), "the boot raster stays on its connector");
        assert_eq!(h.acquire(b, !0, &[a, b]), Some(PipePick::Unlit(1)));
        assert_eq!(h.pick_pipe(c, !0, &[a, b, c]), Some(PipePick::BootGop { pipe: 2, from: 0x80 }));
        assert_eq!(h.pick_pipe(c, !0, &[out(2, 0, 0x80)]), None, "a driven connector keeps its raster");

        assert_eq!(h.park(b), Some(1));
        assert_eq!(h.pick_pipe(c, !0, &[]), Some(PipePick::Parked { pipe: 1, from: 2 }), "parked before boot raster");
        assert_eq!(h.pick_pipe(b, !0, &[]), Some(PipePick::Own(1)), "a parked output takes its own again");
        assert_eq!(h.acquire(c, !0, &[]), Some(PipePick::Parked { pipe: 1, from: 2 }));
        assert_eq!((h.pipe_of(2), h.pipe_of(4)), (None, Some(1)));

        assert_eq!(h.release(c), Some(1));
        assert_eq!((h.pipe_of(1), h.pipe_of(0x80)), (Some(0), Some(2)), "siblings are untouched");
        assert_eq!(h.pick_pipe(d, 0b001, &[]), None, "its only pipe shows another output");
        assert_eq!(h.acquire(d, !0, &[]), Some(PipePick::Unlit(1)));
    }

    #[test]
    fn mode_demotion_steps_down_and_resets_on_monitor_swap() {
        let id = out(0, 0, 1);
        let modes = [(2560, 1440, 60), (2560, 1440, 144), (1920, 1080, 60), (1920, 1080, 120), (1280, 720, 60)];
        let mut d = output(id, ConnectorKind::DisplayPort, 100, &modes);
        let list = |l: &ModeLadder| l.rungs().iter().map(|m| (m.width, m.refresh_mhz / 1000)).collect::<std::vec::Vec<_>>();
        let mut demotions = Demotions::default();
        let ladder = ModeLadder::new(&d, None, None, None);
        assert_eq!(list(&ladder), [(2560, 144), (2560, 60), (1920, 120), (1920, 60), (1280, 60), (1024, 60)]);
        assert_eq!(list(&ModeLadder::new(&d, Some(OutputMode::new(1920, 1080, 0)), None, None))[..2], [(1920, 120), (1920, 60)]);

        // A mode that showed frames is tried once more before it steps down.
        let fast = OutputMode::new(2560, 1440, 144_000);
        assert!(!demotions.failed(&d, fast, true));
        assert_eq!(demotions.below(&d), None);
        assert!(demotions.failed(&d, fast, true));
        let step = |d: &OutputDescriptor, x: &Demotions| ModeLadder::new(d, None, None, x.below(d)).step();
        assert_eq!(step(&d, &demotions), ModeStep::Set(OutputMode::new(2560, 1440, 60_000)));
        for want in [(1920, 120), (1920, 60), (1280, 60), (1024, 60)] {
            let ModeStep::Set(m) = step(&d, &demotions) else { panic!() };
            assert!(demotions.failed(&d, m, false));
            let ModeStep::Set(next) = step(&d, &demotions) else { panic!() };
            assert_eq!((next.width, next.refresh_mhz / 1000), want);
        }
        assert!(demotions.failed(&d, OutputMode::SAFE, false));
        assert!(ModeLadder::new(&d, None, None, demotions.below(&d)).is_exhausted());
        assert_eq!(step(&d, &demotions), ModeStep::Set(OutputMode::SAFE), "never nothing");
        d.owns_gop_fb = true;
        assert_eq!(step(&d, &demotions), ModeStep::KeepGop);

        // Another monitor on the connector starts from its own modes.
        let mut other = d;
        other.fingerprint = 7;
        assert_eq!((demotions.below(&other), step(&other, &demotions)), (None, ModeStep::Set(OutputMode::new(2560, 1440, 144_000))));
        let mut t = DisplayTopology::new();
        t.connect(other);
        demotions.keep(&t);
        assert_eq!(demotions.below(&d), None);

        // A long mode list keeps the preferred and the largest.
        let mut long = output(id, ConnectorKind::Hdmi, 100, &[(640, 480, 60)]);
        for w in 0..2 * MAX_OUTPUT_MODES as u32 {
            long.push_mode(OutputMode::new(800 + w, 600, 60_000));
        }
        assert_eq!(long.modes().len(), MAX_OUTPUT_MODES);
        assert!(long.find_mode(OutputMode::new(640, 480, 0)).is_some() && long.find_mode(OutputMode::new(863, 600, 0)).is_some());
    }

    #[test]
    fn pacing_choice_auto_slowest_fastest_and_named_output() {
        let (edp, dp, hdmi) = (out(0, 0, 1), out(1, 0, 2), out(1, 1, 4));
        let mut t = DisplayTopology::new();
        let choose = |t: &DisplayTopology, p: DisplayPacing| {
            let (c, n) = t.pacing_candidates(0);
            pacing_choice(&c[..n], &p)
        };
        assert_eq!(choose(&t, DisplayPacing::Auto), None);
        t.connect(output(edp, ConnectorKind::Edp, 200, &[(2880, 1800, 120)]));
        t.connect(output(dp, ConnectorKind::DisplayPort, 100, &[(2560, 1440, 144)]));
        t.connect(output(hdmi, ConnectorKind::Hdmi, 100, &[(1920, 1080, 60)]));
        assert_eq!(choose(&t, DisplayPacing::Auto), Some(dp));
        assert_eq!(choose(&t, DisplayPacing::Fastest), Some(dp));
        assert_eq!(choose(&t, DisplayPacing::Slowest), Some(hdmi));
        assert_eq!(choose(&t, DisplayPacing::Output(edp)), Some(edp));
        assert_eq!(choose(&t, DisplayPacing::Output(out(3, 0, 9))), Some(dp), "a gone output falls back");
        // Mirrored: the optimise-for output paces under Auto.
        t.set_arrangement(DisplayArrangement::Mirrored { optimise_for: Some(hdmi) });
        assert_eq!((choose(&t, DisplayPacing::Auto), choose(&t, DisplayPacing::Fastest)), (Some(hdmi), Some(dp)));
        // Equal refresh: the primary.
        t.set_arrangement(DisplayArrangement::Extended);
        assert!(t.set_current_mode(dp, OutputMode::new(2560, 1440, 120_000)));
        assert_eq!(choose(&t, DisplayPacing::Fastest), Some(edp));
    }

    #[test]
    fn reconcile_preserves_working_outputs_on_sibling_hotplug() {
        let (a, b) = (out(0, 0, 1), out(1, 0, 2));
        let first = output(a, ConnectorKind::Edp, 100, &[(1920, 1200, 60)]);
        let second = output(b, ConnectorKind::DisplayPort, 100, &[(2560, 1440, 144), (1920, 1080, 60)]);
        let (mut t, mut demotions, working) = (DisplayTopology::new(), Demotions::default(), Working::default());
        let plan = |t: &DisplayTopology, live: &[LiveOutput], d: &Demotions| reconcile_outputs(t, live, d, &working).actions().collect::<std::vec::Vec<_>>();
        let live = |d: &OutputDescriptor| LiveOutput { id: d.id, fingerprint: d.fingerprint, mode: d.preferred_mode().unwrap(), requested: None, parked: false, failed: false };
        let set = |d: &OutputDescriptor| ModeStep::Set(d.preferred_mode().unwrap());

        t.connect(first);
        assert_eq!(plan(&t, &[], &demotions), [ReconcileAction::Start { id: a, step: set(&first) }]);
        t.connect(second);
        assert_eq!(plan(&t, &[live(&first)], &demotions), [ReconcileAction::Keep(a), ReconcileAction::Start { id: b, step: set(&second) }]);
        t.disconnect(b);
        assert_eq!(plan(&t, &[live(&first), live(&second)], &demotions), [ReconcileAction::Release(b), ReconcileAction::Keep(a)]);
        t.connect(second);

        // A failure rebuilds that output alone, one step down.
        assert!(demotions.failed(&second, second.preferred_mode().unwrap(), false));
        let broken = LiveOutput { failed: true, ..live(&second) };
        let down = ModeStep::Set(OutputMode::new(1920, 1080, 60_000));
        assert_eq!(plan(&t, &[live(&first), broken], &demotions), [ReconcileAction::Keep(a), ReconcileAction::Rebuild { id: b, step: down }]);

        // Off parks it, on starts it again; the neighbour is kept throughout.
        assert!(t.set_setting(b, OutputSetting { enabled: false, ..Default::default() }));
        assert_eq!(plan(&t, &[live(&first), live(&second)], &demotions), [ReconcileAction::Park(b), ReconcileAction::Keep(a)]);
        let parked = LiveOutput { parked: true, ..live(&second) };
        assert_eq!(plan(&t, &[live(&first), parked], &demotions), [ReconcileAction::Keep(a)]);
        demotions.forget(b);
        assert!(t.set_setting(b, OutputSetting::default()));
        assert_eq!(plan(&t, &[live(&first), parked], &demotions), [ReconcileAction::Keep(a), ReconcileAction::Start { id: b, step: set(&second) }]);

        // Asking for the shown mode changes nothing; another mode rebuilds.
        let ask = |m| OutputSetting { mode: Some(m), ..Default::default() };
        assert!(t.set_setting(b, ask(second.preferred_mode().unwrap())));
        assert_eq!(plan(&t, &[live(&second)], &demotions)[1], ReconcileAction::Keep(b));
        assert!(t.set_setting(b, ask(OutputMode::new(1920, 1080, 0))));
        assert_eq!(plan(&t, &[live(&second)], &demotions)[1], ReconcileAction::Rebuild { id: b, step: down });

        // Another monitor on the connector rebuilds it and drops the old request.
        let mut swapped = second;
        swapped.fingerprint = 7;
        t.connect(swapped);
        assert_eq!(t.setting(b).mode, None);
        assert_eq!(plan(&t, &[live(&first), live(&second)], &demotions), [ReconcileAction::Keep(a), ReconcileAction::Rebuild { id: b, step: set(&second) }]);

        let off = VirtualDisplay { width: 1280, height: 720, refresh_mhz: 60_000, panels: VirtualPanels::Off };
        assert!(t.set_virtual_display(Some(off)));
        assert_eq!(plan(&t, &[live(&first)], &demotions), [ReconcileAction::Release(a)]);
    }
}
