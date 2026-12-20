//! The desktop over every GPU's outputs: which outputs make up which screen, where each
//! screen sits, and what each output scans out.
//!
//! Screens are placed in logical desktop points (mode pixels at the screen's scale), so
//! monitors of different densities line up. They never overlap and each touches another,
//! with the bounding box at (0, 0). The composition image holds every screen at its native
//! pixels, left to right (`slice`); an output shows its screen's slice scaled into `fit`.
//! Everything is computed whole from the connected outputs and the settings.

use super::{DisplayRect, OutputDescriptor, OutputId, OutputMode, PacingCandidate, MAX_OUTPUTS};

/// A rectangle in native pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SliceRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DisplayArrangement {
    #[default]
    Extended,
    /// Every output shows one screen, rendered for `optimise_for` (else the largest).
    Mirrored { optimise_for: Option<OutputId> },
}

/// What was asked of one connector. It stays while the output is unplugged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OutputSetting {
    /// Off (`off:NAME`): not driven.
    pub enabled: bool,
    /// Top left in logical points; `None`: right of the others.
    pub position: Option<(i32, i32)>,
    pub scale_pct: Option<u16>,
    pub mode: Option<OutputMode>,
    /// Extended only: show the screen of this output, which is not itself a mirror.
    pub mirror_of: Option<OutputId>,
}

impl Default for OutputSetting {
    fn default() -> Self {
        Self { enabled: true, position: None, scale_pct: None, mode: None, mirror_of: None }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VirtualPanels {
    /// Each panel shows the virtual desktop scaled to fit.
    Mirror,
    /// The panels are not driven.
    Off,
}

/// A desktop no panel defines, paced by its own clock (headless servers, Desk Link).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VirtualDisplay {
    pub width: u32,
    pub height: u32,
    pub refresh_mhz: u32,
    pub panels: VirtualPanels,
}

pub type VirtualHeadSpec = VirtualDisplay;

impl VirtualDisplay {
    pub const MIN_SIZE: u32 = 64;
    pub const MAX_SIZE: u32 = 16384;

    pub fn is_valid(&self) -> bool {
        let size = Self::MIN_SIZE..=Self::MAX_SIZE;
        size.contains(&self.width) && size.contains(&self.height) && (1000..=1_000_000).contains(&self.refresh_mhz)
    }
}

/// What one output shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Placement {
    pub id: OutputId,
    /// Screens are numbered left to right; mirrors share a number.
    pub screen: u8,
    /// The screen's rectangle of the logical desktop.
    pub rect: DisplayRect,
    /// The screen's rectangle of the composition image.
    pub slice: SliceRect,
    /// Where the slice shows in this output's own pixels (letterboxed when sizes differ).
    pub fit: SliceRect,
    pub mode: OutputMode,
    /// The scale the screen is rendered at.
    pub scale_pct: u16,
    pub primary: bool,
    pub optimise: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TopologyLayout {
    items: [Placement; MAX_OUTPUTS],
    len: usize,
    /// The logical desktop, from (0, 0).
    pub bounds: DisplayRect,
    pub composition: (u32, u32),
}

impl TopologyLayout {
    /// By screen, left to right.
    pub fn placements(&self) -> &[Placement] {
        &self.items[..self.len]
    }

    pub fn placement(&self, id: OutputId) -> Option<&Placement> {
        self.placements().iter().find(|p| p.id.same_connector(&id))
    }
}

/// `source` scaled to fit `output`, aspect kept and centred.
fn fit(source: (u32, u32), output: (u32, u32)) -> SliceRect {
    let (sw, sh) = (u64::from(source.0.max(1)), u64::from(source.1.max(1)));
    let (ow, oh) = (u64::from(output.0.max(1)), u64::from(output.1.max(1)));
    let (w, h) = if ow * sh <= oh * sw { (ow, ((sh * ow + sw / 2) / sw).clamp(1, oh)) } else { (((sw * oh + sh / 2) / sh).clamp(1, ow), oh) };
    SliceRect { x: ((ow - w) / 2) as u32, y: ((oh - h) / 2) as u32, width: w as u32, height: h as u32 }
}

#[derive(Clone, Copy, Debug, Default)]
struct Rect {
    x: i64,
    y: i64,
    w: i64,
    h: i64,
}

impl Rect {
    fn overlaps(&self, o: &Rect) -> bool {
        self.x < o.x + o.w && o.x < self.x + self.w && self.y < o.y + o.h && o.y < self.y + self.h
    }

    /// Shares a length of edge (a corner is a gap).
    fn touches(&self, o: &Rect) -> bool {
        let across = self.x < o.x + o.w && o.x < self.x + self.w;
        let down = self.y < o.y + o.h && o.y < self.y + self.h;
        (down && (self.x + self.w == o.x || o.x + o.w == self.x)) || (across && (self.y + self.h == o.y || o.y + o.h == self.y))
    }
}

/// `want` if it overlaps nothing and touches something, else the closest such position
/// against an edge of a placed screen.
fn snap(placed: &[Rect], want: Rect) -> Rect {
    let valid = |r: &Rect| !placed.iter().any(|p| p.overlaps(r)) && placed.iter().any(|p| p.touches(r));
    let Some(rightmost) = placed.iter().max_by_key(|p| p.x + p.w) else { return want };
    if valid(&want) {
        return want;
    }
    let along = |v: i64, start: i64, len: i64, own: i64| v.clamp(start - own + 1, start + len - 1);
    let distance = |r: &Rect| (r.x - want.x) * (r.x - want.x) + (r.y - want.y) * (r.y - want.y);
    // Right of the rightmost screen is always free.
    let mut best = Rect { x: rightmost.x + rightmost.w, y: along(want.y, rightmost.y, rightmost.h, want.h), ..want };
    for p in placed {
        for x in [p.x - want.w, p.x + p.w] {
            for y in [along(want.y, p.y, p.h, want.h), p.y, p.y + p.h - want.h] {
                let r = Rect { x, y, ..want };
                if valid(&r) && distance(&r) < distance(&best) {
                    best = r;
                }
            }
        }
        for y in [p.y - want.h, p.y + p.h] {
            for x in [along(want.x, p.x, p.w, want.w), p.x, p.x + p.w - want.w] {
                let r = Rect { x, y, ..want };
                if valid(&r) && distance(&r) < distance(&best) {
                    best = r;
                }
            }
        }
    }
    best
}

#[derive(Clone, Copy, Debug)]
struct Stored {
    id: OutputId,
    /// The monitor `setting` was made for (0: not seen yet).
    fingerprint: u64,
    setting: OutputSetting,
}

#[derive(Clone, Copy, Debug)]
struct Entry {
    desc: OutputDescriptor,
    /// The mode the display engine set; `None` until it says.
    current: Option<OutputMode>,
}

/// The connected outputs of every GPU and how they are arranged.
#[derive(Clone, Debug)]
pub struct DisplayTopology {
    outputs: [Option<Entry>; MAX_OUTPUTS],
    stored: [Option<Stored>; MAX_OUTPUTS],
    arrangement: DisplayArrangement,
    primary: Option<OutputId>,
    chosen_primary: Option<OutputId>,
    virtual_display: Option<VirtualDisplay>,
}

impl Default for DisplayTopology {
    fn default() -> Self {
        Self::new()
    }
}

impl DisplayTopology {
    pub const fn new() -> Self {
        Self { outputs: [None; MAX_OUTPUTS], stored: [None; MAX_OUTPUTS], arrangement: DisplayArrangement::Extended, primary: None, chosen_primary: None, virtual_display: None }
    }

    fn index(&self, id: OutputId) -> Option<usize> {
        self.outputs.iter().position(|e| e.as_ref().is_some_and(|e| e.desc.id.same_connector(&id)))
    }

    fn entry(&self, id: OutputId) -> Option<&Entry> {
        self.outputs[self.index(id)?].as_ref()
    }

    /// A monitor arrived or changed. Another monitor on a known connector drops the mode
    /// and scale asked for the old one. False when [`MAX_OUTPUTS`] are connected already.
    pub fn connect(&mut self, desc: OutputDescriptor) -> bool {
        let Some(i) = self.index(desc.id).or_else(|| self.outputs.iter().position(Option::is_none)) else { return false };
        let current = self.outputs[i].filter(|e| e.desc.fingerprint == desc.fingerprint).and_then(|e| e.current);
        self.outputs[i] = Some(Entry { desc, current });
        if let Some(s) = self.stored.iter_mut().flatten().find(|s| s.id.same_connector(&desc.id)) {
            if s.fingerprint != 0 && s.fingerprint != desc.fingerprint {
                s.setting.mode = None;
                s.setting.scale_pct = None;
            }
            s.fingerprint = desc.fingerprint;
        }
        self.elect();
        true
    }

    pub fn disconnect(&mut self, id: OutputId) -> bool {
        let Some(i) = self.index(id) else { return false };
        self.outputs[i] = None;
        self.elect();
        true
    }

    pub fn get(&self, id: OutputId) -> Option<&OutputDescriptor> {
        self.entry(id).map(|e| &e.desc)
    }

    /// The connected outputs, in no particular order.
    pub fn outputs(&self) -> impl Iterator<Item = &OutputDescriptor> {
        self.outputs.iter().flatten().map(|e| &e.desc)
    }

    pub fn setting(&self, id: OutputId) -> OutputSetting {
        self.stored.iter().flatten().find(|s| s.id.same_connector(&id)).map_or_else(OutputSetting::default, |s| s.setting)
    }

    /// Also valid for a connector not plugged in yet. A full table gives up the setting of
    /// an unplugged one; false if there is none.
    pub fn set_setting(&mut self, id: OutputId, mut setting: OutputSetting) -> bool {
        setting.scale_pct = setting.scale_pct.map(|s| s.clamp(100, 400));
        let slot = self
            .stored
            .iter()
            .position(|s| s.is_some_and(|s| s.id.same_connector(&id)))
            .or_else(|| self.stored.iter().position(Option::is_none))
            .or_else(|| self.stored.iter().position(|s| s.is_some_and(|s| self.index(s.id).is_none())));
        let Some(slot) = slot else { return false };
        let fingerprint = self.get(id).map_or(0, |d| d.fingerprint);
        self.stored[slot] = Some(Stored { id, fingerprint, setting });
        self.elect();
        true
    }

    pub fn arrangement(&self) -> DisplayArrangement {
        self.arrangement
    }

    pub fn set_arrangement(&mut self, arrangement: DisplayArrangement) {
        self.arrangement = arrangement;
    }

    pub fn virtual_display(&self) -> Option<VirtualDisplay> {
        self.virtual_display
    }

    /// False (nothing changes) for an invalid size or refresh.
    pub fn set_virtual_display(&mut self, display: Option<VirtualDisplay>) -> bool {
        let valid = display.is_none_or(|d| d.is_valid());
        if valid {
            self.virtual_display = display;
        }
        valid
    }

    pub fn primary(&self) -> Option<OutputId> {
        self.primary
    }

    /// The user's main screen; it applies whenever that output is connected and on.
    pub fn set_primary(&mut self, id: Option<OutputId>) {
        self.chosen_primary = id;
        self.elect();
    }

    /// The chosen output, else the current primary unless a better ranked one is there,
    /// else the best ranked.
    fn elect(&mut self) {
        let on = |id: &OutputId| self.setting(*id).enabled && self.index(*id).is_some();
        let by_id = |id: OutputId| self.get(id).map(|d| d.id);
        let primary = self.chosen_primary.filter(on).and_then(by_id).or_else(|| {
            let rank = |d: &OutputDescriptor| (d.connector.connector_rank(), d.id.connector());
            let best = self.outputs().filter(|d| on(&d.id)).min_by_key(|d| rank(d))?;
            let kept = self.primary.filter(on).and_then(|p| self.get(p));
            Some(kept.filter(|k| k.connector.connector_rank() <= best.connector.connector_rank()).unwrap_or(best).id)
        });
        self.primary = primary;
    }

    /// The mode an output is laid out at: the one set, else the one asked for, else its
    /// preferred one.
    pub fn current_mode(&self, id: OutputId) -> Option<OutputMode> {
        let e = self.entry(id)?;
        let asked = self.setting(id).mode.and_then(|m| e.desc.find_mode(m));
        Some(e.current.or(asked).or_else(|| e.desc.preferred_mode()).unwrap_or(OutputMode::SAFE))
    }

    /// The display engine set `mode` on an output.
    pub fn set_current_mode(&mut self, id: OutputId, mode: OutputMode) -> bool {
        if mode.width == 0 || mode.height == 0 {
            return false;
        }
        let Some(e) = self.index(id).and_then(|i| self.outputs[i].as_mut()) else { return false };
        e.current = Some(mode);
        true
    }

    pub fn scale_pct(&self, id: OutputId) -> u16 {
        self.setting(id).scale_pct.or_else(|| self.get(id).map(|d| d.scale_pct)).unwrap_or(100).clamp(100, 400)
    }

    /// The output whose screen `id` shows.
    fn leader(&self, id: OutputId) -> OutputId {
        let target = self.setting(id).mirror_of.filter(|t| {
            !t.same_connector(&id) && self.index(*t).is_some() && self.setting(*t).enabled && self.setting(*t).mirror_of.is_none()
        });
        target.and_then(|t| self.get(t)).map_or(id, |d| d.id)
    }

    /// Where everything is now.
    pub fn layout(&self) -> TopologyLayout {
        let mut layout = TopologyLayout::default();
        // The outputs that are on: primary first, then by rank.
        let mut on = [(OutputId::default(), 0u8); MAX_OUTPUTS];
        let mut n = 0;
        for d in self.outputs().filter(|d| self.setting(d.id).enabled) {
            on[n] = (d.id, d.connector.connector_rank());
            n += 1;
        }
        let is_primary = |id: OutputId| self.primary.is_some_and(|p| p.same_connector(&id));
        on[..n].sort_unstable_by_key(|&(id, rank)| (!is_primary(id), rank, id.connector()));
        let on = &on[..n];

        if let Some(v) = self.virtual_display {
            let whole = SliceRect { x: 0, y: 0, width: v.width, height: v.height };
            layout.bounds = DisplayRect { x: 0, y: 0, w: v.width, h: v.height };
            layout.composition = (v.width, v.height);
            if v.panels == VirtualPanels::Mirror {
                for &(id, _) in on {
                    let mode = self.current_mode(id).unwrap_or(OutputMode::SAFE);
                    let fit = fit((v.width, v.height), (mode.width, mode.height));
                    layout.items[layout.len] = Placement { id, screen: 0, rect: layout.bounds, slice: whole, fit, mode, scale_pct: 100, primary: is_primary(id), optimise: false };
                    layout.len += 1;
                }
            }
            return layout;
        }

        // Each screen's optimise-for output, and for each output its screen.
        let mut heads = [OutputId::default(); MAX_OUTPUTS];
        let mut screen_of = [0usize; MAX_OUTPUTS];
        let mut screens = 0;
        let mirrored = match self.arrangement {
            DisplayArrangement::Mirrored { optimise_for } => Some(optimise_for),
            DisplayArrangement::Extended => None,
        };
        if let Some(wanted) = mirrored {
            let area = |id: OutputId| self.current_mode(id).map_or(0, |m| m.area());
            let largest = on.iter().enumerate().max_by_key(|(i, (id, _))| (area(*id), core::cmp::Reverse(*i))).map(|(_, (id, _))| *id);
            if let Some(head) = wanted.and_then(|w| on.iter().map(|&(id, _)| id).find(|id| id.same_connector(&w))).or(largest) {
                heads[0] = head;
                screens = 1;
            }
        } else {
            for (i, &(id, _)) in on.iter().enumerate() {
                let head = self.leader(id);
                screen_of[i] = heads[..screens].iter().position(|h| h.same_connector(&head)).unwrap_or_else(|| {
                    heads[screens] = head;
                    screens += 1;
                    screens - 1
                });
            }
        }

        // Positioned screens first, so the automatic ones go around them.
        let position = |s: usize| if mirrored.is_some() { None } else { self.setting(heads[s]).position };
        let mut order: [usize; MAX_OUTPUTS] = core::array::from_fn(|i| i);
        order[..screens].sort_unstable_by_key(|&s| (position(s).is_none(), position(s), s));
        let mut rects = [Rect::default(); MAX_OUTPUTS];
        let mut placed = [Rect::default(); MAX_OUTPUTS];
        for (k, &s) in order[..screens].iter().enumerate() {
            let mode = self.current_mode(heads[s]).unwrap_or(OutputMode::SAFE);
            let scale = i64::from(self.scale_pct(heads[s]));
            let logical = |px: u32| ((i64::from(px) * 100 + scale / 2) / scale).max(1);
            let right = placed[..k].iter().map(|r| r.x + r.w).max().unwrap_or(0);
            let top = placed[..k].iter().map(|r| r.y).min().unwrap_or(0);
            const FAR: i64 = 1 << 24;
            let (x, y) = position(s).map_or((right, top), |(x, y)| (i64::from(x).clamp(-FAR, FAR), i64::from(y).clamp(-FAR, FAR)));
            placed[k] = snap(&placed[..k], Rect { x, y, w: logical(mode.width), h: logical(mode.height) });
            rects[s] = placed[k];
        }
        let x0 = placed[..screens].iter().map(|r| r.x).min().unwrap_or(0);
        let y0 = placed[..screens].iter().map(|r| r.y).min().unwrap_or(0);
        order[..screens].sort_unstable_by_key(|&s| (rects[s].x, rects[s].y));

        let mut slice_x = 0u32;
        for (number, &s) in order[..screens].iter().enumerate() {
            let head = heads[s];
            let source = self.current_mode(head).unwrap_or(OutputMode::SAFE);
            let r = rects[s];
            let rect = DisplayRect { x: (r.x - x0) as i32, y: (r.y - y0) as i32, w: r.w as u32, h: r.h as u32 };
            let slice = SliceRect { x: slice_x, y: 0, width: source.width, height: source.height };
            slice_x = slice_x.saturating_add(source.width);
            layout.bounds.w = layout.bounds.w.max(rect.x as u32 + rect.w);
            layout.bounds.h = layout.bounds.h.max(rect.y as u32 + rect.h);
            layout.composition = (slice_x, layout.composition.1.max(source.height));
            for (&(id, _), _) in on.iter().zip(screen_of).filter(|&(_, of)| of == s) {
                let mode = self.current_mode(id).unwrap_or(OutputMode::SAFE);
                let fit = fit((source.width, source.height), (mode.width, mode.height));
                layout.items[layout.len] = Placement {
                    id, screen: number as u8, rect, slice, fit, mode,
                    scale_pct: self.scale_pct(head),
                    primary: is_primary(id),
                    optimise: id.same_connector(&head),
                };
                layout.len += 1;
            }
        }
        layout
    }

    /// The outputs `pacing_choice` picks from, with their count. None with a virtual
    /// display, whose own clock paces.
    pub fn pacing_candidates(&self, rendering_gpu: u16) -> ([PacingCandidate; MAX_OUTPUTS], usize) {
        let mut out = [PacingCandidate::default(); MAX_OUTPUTS];
        if self.virtual_display.is_some() {
            return (out, 0);
        }
        let layout = self.layout();
        for (c, p) in out.iter_mut().zip(layout.placements()) {
            *c = PacingCandidate { id: p.id, refresh_mhz: p.mode.refresh_mhz, screen: p.screen, optimise: p.optimise, primary: p.primary, rendering_gpu: p.id.gpu_id == rendering_gpu };
        }
        (out, layout.placements().len())
    }
}
