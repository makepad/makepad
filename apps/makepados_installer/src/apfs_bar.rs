//! `ApfsBarView`: the internal APFS container as one proportional,
//! segmented bar with a one-line legend. The booted macOS group and its
//! system support volumes are drawn as one locked "safe" segment, MakepadOS
//! mint (with the space a planned boot stub and Store will take) and free
//! space as the recessed track. Every non-empty segment keeps a visible sliver
//! (`MIN_SLIVER`) so a 128 MiB volume beside 250 GiB still shows.
//!
//! Cost: the segments are rebuilt only when a scan arrives; a draw is one
//! track quad, one quad per segment (at most a handful) and the legend text.

use makepad_os_apple_installer::{ApfsContainer, VolumeInfo};
use makepad_widgets::*;

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*

    mod.widgets.ApfsBarViewBase = #(ApfsBarView::register_widget(vm))

    mod.widgets.ApfsBarView = set_type_default() do mod.widgets.ApfsBarViewBase{
        width: Fill
        height: 58
        draw_track +: {
            color: #0a0f16
            radius: uniform(7.0)
            pixel: fn() {
                let sdf = Sdf2d.viewport(self.pos * self.rect_size)
                sdf.box(0.0, 0.0, self.rect_size.x, self.rect_size.y, self.radius)
                sdf.fill_keep(self.color)
                sdf.stroke(#243144, 1.0)
                return sdf.result
            }
        }
        draw_seg +: {
            radius: uniform(4.0)
            pixel: fn() {
                let sdf = Sdf2d.viewport(self.pos * self.rect_size)
                sdf.box(1.0, 1.0, self.rect_size.x - 2.0, self.rect_size.y - 2.0, self.radius)
                sdf.fill(self.color)
                return sdf.result
            }
        }
        draw_text +: {color: #dce5ef text_style: theme.font_regular{font_size: 9.5}}
        draw_muted +: {color: #8493a8 text_style: theme.font_regular{font_size: 9}}
    }
}

/// The narrowest a non-empty segment is drawn, in points.
pub const MIN_SLIVER: f64 = 14.0;
const BAR_HEIGHT: f64 = 28.0;
const GIB: f64 = (1u64 << 30) as f64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SegmentKind {
    LockedMacos,
    MakepadOs,
    Other,
    Free,
}

impl SegmentKind {
    fn color(self) -> Vec4f {
        match self {
            SegmentKind::LockedMacos => vec4(0.498, 0.545, 0.839, 1.0), // #7f8bd6
            SegmentKind::MakepadOs => vec4(0.561, 0.886, 0.749, 1.0),   // #8fe2bf
            SegmentKind::Other => vec4(0.420, 0.475, 0.553, 1.0),       // #6b798d
            SegmentKind::Free => vec4(0.141, 0.192, 0.267, 1.0),        // #243144
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct BarSegment {
    pub label: String,
    pub kind: SegmentKind,
    pub bytes: u64,
    pub locked: bool,
}

/// Groups the container's volumes into the bar's segments, in drawing
/// order: locked macOS (with the system support volumes it boots from),
/// MakepadOS, other volumes, free. `planned` bytes (a new boot stub and its
/// Store, carved out of this container) move from free to MakepadOS.
pub fn segments_from_container(c: &ApfsContainer, boot: &VolumeInfo, planned: u64) -> Vec<BarSegment> {
    segments_from_container_with_allocated(c, boot, planned, 0)
}

/// Like [`segments_from_container`], plus `allocated` bytes for MakepadOS
/// partitions already carved beside this container (so they display in mint
/// without subtracting from `c.free`).
pub fn segments_from_container_with_allocated(
    c: &ApfsContainer,
    boot: &VolumeInfo,
    planned: u64,
    allocated: u64,
) -> Vec<BarSegment> {
    let planned = planned.min(c.free);
    const SUPPORT: &[&str] = &["Preboot", "Recovery", "VM", "Update", "xART", "Hardware", "Installer", "iSCPreboot"];
    let mut sums = [0u64; 3];
    for v in &c.volumes {
        let k = if !boot.group.is_empty() && v.group.eq_ignore_ascii_case(&boot.group)
            || v.name == boot.name
            || v.roles.iter().any(|r| SUPPORT.contains(&r.as_str()))
        {
            0
        } else if v.name.starts_with("MakepadOS") {
            1
        } else {
            2
        };
        sums[k] += v.used;
    }
    let mp_label = if allocated > 0 && planned == 0 { "MakepadOS (ready)" } else { "MakepadOS" };
    let mut out = vec![
        BarSegment { label: format!("{} (safe)", boot.name), kind: SegmentKind::LockedMacos, bytes: sums[0], locked: true },
        BarSegment { label: mp_label.into(), kind: SegmentKind::MakepadOs, bytes: sums[1] + planned + allocated, locked: false },
    ];
    if sums[2] > 0 {
        out.push(BarSegment { label: "Other".into(), kind: SegmentKind::Other, bytes: sums[2], locked: false });
    }
    out.push(BarSegment { label: "Free".into(), kind: SegmentKind::Free, bytes: c.free - planned, locked: false });
    out
}

/// Widths for `segments` across `bar_width`: proportional to bytes, every
/// non-empty segment at least `min` wide, empty ones zero, and the widths
/// summing to `bar_width` exactly. Segments under the minimum are pinned to
/// it and the rest share what remains, repeated until none falls under (at
/// most one pass per segment). A bar too narrow for every sliver splits
/// evenly.
pub fn layout_segments(segments: &[BarSegment], bar_width: f64, min: f64) -> Vec<f64> {
    let live: Vec<usize> = (0..segments.len()).filter(|&i| segments[i].bytes > 0).collect();
    let mut widths = vec![0.0; segments.len()];
    if live.is_empty() || bar_width <= 0.0 {
        return widths;
    }
    if bar_width < min * live.len() as f64 {
        for &i in &live {
            widths[i] = bar_width / live.len() as f64;
        }
        return widths;
    }
    let mut pinned = vec![false; segments.len()];
    loop {
        let free: Vec<usize> = live.iter().copied().filter(|&i| !pinned[i]).collect();
        let pinned_width = (live.len() - free.len()) as f64 * min;
        let free_bytes: f64 = free.iter().map(|&i| segments[i].bytes as f64).sum();
        let share = bar_width - pinned_width;
        let mut changed = false;
        for &i in &live {
            widths[i] = if pinned[i] { min } else { share * segments[i].bytes as f64 / free_bytes };
            if !pinned[i] && widths[i] < min {
                pinned[i] = true;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    // Rounding: the last live segment takes the remainder so the sum is exact.
    let last = *live.last().unwrap();
    let others: f64 = live.iter().filter(|&&i| i != last).map(|&i| widths[i]).sum();
    widths[last] = bar_width - others;
    widths
}

pub fn gib(bytes: u64) -> String {
    format!("{:.1} GiB", bytes as f64 / GIB)
}

#[derive(Script, ScriptHook, Widget)]
pub struct ApfsBarView {
    #[uid]
    uid: WidgetUid,
    #[source]
    source: ScriptObjectRef,
    #[walk]
    walk: Walk,
    #[redraw]
    #[area]
    area: Area,
    #[live]
    draw_track: DrawColor,
    #[live]
    draw_seg: DrawColor,
    #[live]
    draw_text: DrawText,
    #[live]
    draw_muted: DrawText,
    #[rust]
    segments: Vec<BarSegment>,
    #[rust]
    container: Option<(ApfsContainer, VolumeInfo)>,
    #[rust]
    planned: u64,
    #[rust]
    allocated: u64,
}

impl ApfsBarView {
    pub fn set_container(&mut self, cx: &mut Cx, c: &ApfsContainer, boot: &VolumeInfo) {
        self.container = Some((c.clone(), boot.clone()));
        self.rebuild(cx);
    }

    /// The bytes a planned install will take; rebuilt only when it changed.
    pub fn set_planned(&mut self, cx: &mut Cx, bytes: u64) {
        if std::mem::replace(&mut self.planned, bytes) != bytes {
            self.rebuild(cx);
        }
    }

    /// Already-carved MakepadOS partition bytes beside `Macintosh HD`.
    pub fn set_allocated(&mut self, cx: &mut Cx, bytes: u64) {
        if std::mem::replace(&mut self.allocated, bytes) != bytes {
            self.rebuild(cx);
        }
    }

    fn rebuild(&mut self, cx: &mut Cx) {
        if let Some((c, boot)) = &self.container {
            self.segments = segments_from_container_with_allocated(c, boot, self.planned, self.allocated);
        }
        self.area.redraw(cx);
    }
}

impl Widget for ApfsBarView {
    fn handle_event(&mut self, _cx: &mut Cx, _event: &Event, _scope: &mut Scope) {}

    fn draw_walk(&mut self, cx: &mut Cx2d, _scope: &mut Scope, walk: Walk) -> DrawStep {
        let rect = cx.walk_turtle_with_area(&mut self.area, walk);
        let (x0, y0) = (rect.pos.x.floor(), rect.pos.y.floor());
        let width = rect.size.x.floor();
        if self.segments.is_empty() {
            self.draw_muted.draw_abs(cx, dvec2(x0, y0 + 4.0), "Scanning the internal APFS container…");
            return DrawStep::done();
        }
        let bar = Rect { pos: dvec2(x0, y0), size: dvec2(width, BAR_HEIGHT) };
        self.draw_track.draw_abs(cx, bar);
        let widths = layout_segments(&self.segments, width - 4.0, MIN_SLIVER);
        let mut x = bar.pos.x + 2.0;
        for (seg, w) in self.segments.iter().zip(&widths) {
            if *w > 0.0 && seg.kind != SegmentKind::Free {
                self.draw_seg.color = seg.kind.color();
                self.draw_seg.draw_abs(cx, Rect { pos: dvec2(x, bar.pos.y + 2.0), size: dvec2(*w, BAR_HEIGHT - 4.0) });
            }
            x += w;
        }
        // One-line legend: a swatch, the name and its size per segment, in
        // columns weighted by text length so a long name never meets the next swatch.
        let weight = |s: &BarSegment| (s.label.chars().count() + 12) as f64;
        let total: f64 = self.segments.iter().map(weight).sum();
        let ly = bar.pos.y + BAR_HEIGHT + 14.0;
        let mut lx = x0;
        for seg in &self.segments {
            let column = (width * weight(seg) / total).floor();
            self.draw_seg.color = seg.kind.color();
            self.draw_seg.draw_abs(cx, Rect { pos: dvec2(lx, ly + 1.0), size: dvec2(12.0, 12.0) });
            self.draw_text.draw_abs(cx, dvec2(lx + 18.0, ly), &format!("{}  {}", seg.label, gib(seg.bytes)));
            lx += column;
        }
        DrawStep::done()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segments_sum_to_width_with_visible_min_sliver_and_locked_flag() {
        let host = makepad_os_apple_installer::sim::host().unwrap();
        let mut c = host.containers[0].clone();
        // A 500 GiB container with a tiny 128 MiB MakepadOS volume.
        c.ceiling = 500 << 30;
        for v in &mut c.volumes {
            if v.name.starts_with("MakepadOS") {
                v.used = if v.name.ends_with("Data") { 0 } else { 128 << 20 };
            }
        }
        let segs = segments_from_container(&c, &host.boot_volume, 0);
        let mac = segs.iter().find(|s| s.kind == SegmentKind::LockedMacos).expect("macOS segment");
        assert!(mac.locked && mac.label.starts_with("Macintosh HD"), "Macintosh HD is locked: {mac:?}");
        assert!(!segs.iter().any(|s| s.kind == SegmentKind::MakepadOs && s.locked), "MakepadOS is not locked");
        let mpos = segs.iter().position(|s| s.kind == SegmentKind::MakepadOs).unwrap();
        assert_eq!(segs[mpos].bytes, 128 << 20);
        for bar_width in [300.0, 640.0, 1013.5] {
            let widths = layout_segments(&segs, bar_width, MIN_SLIVER);
            let sum: f64 = widths.iter().sum();
            assert!((sum - bar_width).abs() < 1e-9, "widths sum {sum} != bar {bar_width}");
            for (s, w) in segs.iter().zip(&widths) {
                if s.bytes > 0 {
                    assert!(*w >= MIN_SLIVER - 1e-9, "{} is {w} px at {bar_width}", s.label);
                } else {
                    assert_eq!(*w, 0.0, "{} is empty", s.label);
                }
            }
            assert!(widths[mpos] < 20.0, "128 MiB stays a sliver, not a share: {}", widths[mpos]);
        }
        // Too narrow for every sliver: an even split that still fills the bar.
        let narrow = layout_segments(&segs, 30.0, MIN_SLIVER);
        assert!((narrow.iter().sum::<f64>() - 30.0).abs() < 1e-9);
        // A planned 64 GiB stub and Store moves exactly that from Free to MakepadOS.
        let planned = segments_from_container(&c, &host.boot_volume, 64 << 30);
        let bytes = |s: &[BarSegment], k| s.iter().find(|s| s.kind == k).unwrap().bytes;
        assert_eq!(bytes(&planned, SegmentKind::MakepadOs), (128 << 20) + (64 << 30), "planned space shows as MakepadOS");
        assert_eq!(bytes(&segs, SegmentKind::Free) - bytes(&planned, SegmentKind::Free), 64 << 30, "and leaves Free");
        // Already-carved MakepadOS space shows as ready without shrinking Free.
        let ready = segments_from_container_with_allocated(&c, &host.boot_volume, 0, 128 << 30);
        assert_eq!(bytes(&ready, SegmentKind::MakepadOs), (128 << 20) + (128 << 30));
        assert_eq!(bytes(&ready, SegmentKind::Free), bytes(&segs, SegmentKind::Free));
        assert!(ready.iter().any(|s| s.label == "MakepadOS (ready)"));
    }
}
