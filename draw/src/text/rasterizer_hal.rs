//! The rasteriser under the HAL: glyphs are not rasterised here. This session asks
//! the host's font service for the glyphs it draws and keeps what it answered (an atlas
//! rectangle, or slug curves, per glyph and size); the atlases, the distance fields and the
//! workers that make them are the host's. A glyph that has not arrived draws its usual rectangle
//! with zero coverage and reports that draw's pending keys through `Fonts::prepare_textures`.
//! The Cx client pumps for those requests and rebuilds before presentation (bounded at 250 ms).

use super::{
    font::{Font, FontId, GlyphId},
    geom::{Point, Rect, Size},
    sdfer::Sdfer,
    msdfer::Msdfer,
    slug_atlas::SlugGlyphInfo,
};
use crate::makepad_platform::{hal_font_wire as wire, HalFontSource, HalGlyphEntry};
use fxhash::{FxHashMap, FxHashSet};
pub use makepad_font_core::raster::{
    AtlasKind, GlyphSource, MsdfComplexitySettings, MsdfResolutionSettings, OutlineRasterizationMode,
    OutlineSdf, RasterizedGlyph, Settings,
};
use makepad_font_core::raster::{plan_color, plan_outline_raster, COLOR_PADDING};
use smallvec::SmallVec;

/// Frames a glyph may go undrawn before the session lets go of its atlas slot.
const IDLE_FRAMES: u64 = 600;
/// How often (frames) the idle glyphs are looked for.
const SWEEP_FRAMES: u64 = 120;

/// How a font is named to the host.
#[derive(Clone, Debug)]
pub enum OpenSource {
    Path(String),
    /// a font that is not a file (assets): its bytes
    Bytes(Vec<u8>),
}

#[derive(Clone, Debug)]
pub struct OpenSpec {
    pub local: u32,
    pub index: u32,
    pub vars: Vec<(u32, f32)>,
    pub source: OpenSource,
}

impl OpenSpec {
    pub fn source(&self) -> HalFontSource<'_> {
        match &self.source {
            OpenSource::Path(p) => HalFontSource::Path(p),
            OpenSource::Bytes(b) => HalFontSource::Bytes(b),
        }
    }
}

/// (the session's font id, request kind, glyphs with their size)
pub type GlyphRequest = (u32, u32, Vec<(u32, f32)>);

/// What the client has to say to the host this turn.
#[derive(Default)]
pub struct Outbox {
    pub opens: Vec<OpenSpec>,
    pub requests: Vec<GlyphRequest>,
    /// Like `requests`, but nothing waits for these: a stand-in draws until they arrive.
    pub background_requests: Vec<GlyphRequest>,
    pub releases: Vec<(u32, u32)>,
    /// Slots in use since the last sweep: the host keeps them over unused ones when it evicts.
    pub touches: Vec<(u32, u32)>,
    /// Requests referenced by this draw, including ones sent by an earlier draw.
    /// (font, glyph, kind, size bits); the Cx client decides which must precede presentation.
    pub pending: Vec<(u32, u32, u32, u32)>,
    /// A glyph still on its way was looked up with no draw list to claim it.
    pub awaited_without_list: bool,
}

impl Outbox {
    pub fn is_empty(&self) -> bool {
        self.opens.is_empty() && self.requests.is_empty() && self.background_requests.is_empty() && self.releases.is_empty() && self.touches.is_empty() && self.pending.is_empty() && !self.awaited_without_list
    }
}

/// A glyph key: the session's font id, glyph, request kind.
type Key = (u32, u16, u32);

/// A glyph a draw list draws: (session font id, glyph, request kind). A list keeps these with
/// its instances; while the list is alive its glyphs are in use (see `GlyphClient::sweep`).
pub type GlyphUse = [u32; 3];

struct Held {
    dpxs_bits: u32,
    entry: HalGlyphEntry,
    used: u64,
}

/// A size of a glyph the host had no room for, and the frame it was last drawn in (0: not since
/// the host's answer).
struct NoRoom {
    dpxs_bits: u32,
    used: u64,
}

/// A font the session opened with the host.
struct LocalFont {
    /// The font file and face it's an instance of (a key of `GlyphClient::groups`).
    group: u64,
    /// Its variation axis values: the nearest instance stands in for a new one.
    coords: Vec<(u32, f32)>,
    /// The host couldn't open it.
    failed: bool,
}

/// What `GlyphClient::slug` answers: the glyph's curves (or the zero-curve box while they are on
/// their way), or nothing to draw.
pub enum SlugLookup {
    Ready(SlugGlyphInfo),
    Empty,
}

pub enum Lookup {
    Ready(HalGlyphEntry),
    /// the host knows the glyph has no image
    Empty,
    /// asked for, not here yet
    Pending,
}

#[derive(Default)]
pub struct GlyphClient {
    locals: FxHashMap<FontId, u32>,
    /// The opened fonts: local id `n` is at `n - 1`, as 0 names no font (see `local_font`).
    fonts: Vec<LocalFont>,
    /// The locals per font file and face: instances of one variable font (animated weight/width)
    /// stand in for each other.
    groups: FxHashMap<u64, Vec<u32>>,
    /// Nearly every glyph is held at one size, and nearly every slot by one entry: neither
    /// allocates beyond its map.
    ready: FxHashMap<Key, SmallVec<[Held; 1]>>,
    /// atlas slot -> the held entries that sit in it, and its generation
    slots: FxHashMap<u32, (u32, SmallVec<[(Key, u32); 1]>)>,
    requested: FxHashSet<(Key, u32)>,
    draw_pending: FxHashSet<(Key, u32)>,
    out_opens: Vec<OpenSpec>,
    out_requests: FxHashMap<(u32, u32), Vec<(u32, f32)>>,
    out_releases: Vec<(u32, u32)>,
    /// The SDFs this frame's text is waiting on with slug curves in their place, per font.
    out_background_requests: FxHashMap<u32, Vec<(u32, f32)>>,
    /// The fonts and sizes (as `f32` bits) whose printable ASCII we've already asked for.
    prewarm_sdf_sizes: FxHashSet<(u32, u32)>,
    /// The printable ASCII we ask for after this frame's own glyphs: (font, size, glyphs).
    out_prewarms: Vec<(u32, f32, Vec<GlyphId>)>,
    /// The pending list's storage, handed back by [`GlyphClient::recycle`]: a draw that
    /// waits on glyphs lists them every frame, and that list allocates once, not per frame.
    out_pending: Vec<(u32, u32, u32, u32)>,
    raster_generation: u32,
    slug_generation: u32,
    /// The raster atlas's height: when it shrinks, the slots past it are gone, or all of them in the background.
    raster_height: u32,
    /// bumped when entries are taken away (eviction, a new atlas): runs built on them are stale
    epoch: u64,
    /// Glyphs looked up since they were last handed to a draw list (`take_uses`): the keys
    /// the list that is drawing records, so a list kept on screen keeps its glyphs.
    uses: Vec<GlyphUse>,
    /// A lookup since the last `take_uses` drew a stand-in or nothing for a glyph on its way.
    uses_awaited: bool,
    /// Lookups of glyphs on their way that no draw list took (`uses_awaited` at a frame's end).
    out_awaited_without_list: bool,
    out_touches: Vec<(u32, u32)>,
    frame: u64,
    /// The frame the slots in use were last touched at.
    touched_at: u64,
    /// The host took slots back: the next frame end touches the ones in use, so its next eviction
    /// knows what's on screen.
    touch_soon: bool,
    /// Glyphs the host had no room for (`NO_ROOM`), by size; no list is empty. They draw without
    /// holding a frame back, and are asked for again at a touch.
    no_room: FxHashMap<Key, SmallVec<[NoRoom; 1]>>,
    /// The next touch asks again for the glyphs in `no_room` still drawn.
    retry_no_room: bool,
}

impl GlyphClient {
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Glyphs asked for and not answered.
    pub fn pending(&self) -> usize {
        self.requested.len()
    }

    /// Requests held for the draw's end (`take_outbox`), not yet sent to the host; a font's
    /// ASCII warm-up counts whole.
    pub fn queued(&self) -> usize {
        let requests: usize = self.out_requests.values().map(Vec::len).sum();
        let background: usize = self.out_background_requests.values().map(Vec::len).sum();
        let warmups: usize = self.out_prewarms.iter().map(|(_, _, glyphs)| glyphs.len()).sum();
        requests + background + warmups
    }

    /// Font instances opened with the host (each variable-axis value is one).
    pub fn fonts_open(&self) -> usize {
        self.locals.len()
    }

    /// Entries held, for the memory report.
    pub fn held(&self) -> usize {
        self.ready.values().map(|v| v.len()).sum()
    }

    fn local_of(&mut self, font: &Font) -> u32 {
        if let Some(local) = self.locals.get(&font.id()) {
            return *local;
        }
        let data = font.data();
        let group = {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            match data.path() {
                Some(path) => path.hash(&mut h),
                None => (data.as_slice().len(), data.as_slice().as_ptr() as usize).hash(&mut h),
            }
            font.face().index().hash(&mut h);
            h.finish()
        };
        let source = match data.path() {
            Some(path) => OpenSource::Path(path.to_string_lossy().into_owned()),
            None => OpenSource::Bytes(data.as_slice().to_vec()),
        };
        let vars = font.variation_coords();
        self.fonts.push(LocalFont { group, coords: vars.clone(), failed: false });
        let local = self.fonts.len() as u32;
        self.locals.insert(font.id(), local);
        self.groups.entry(group).or_default().push(local);
        self.out_opens.push(OpenSpec { local, index: font.face().index(), vars, source });
        local
    }

    /// The font `local` names: none for 0 (no font) or an id this session never gave out.
    fn local_font(&self, local: u32) -> Option<&LocalFont> {
        self.fonts.get((local as usize).checked_sub(1)?)
    }

    /// Notes that a glyph the host had no room for is drawn now. False when there was room, or it
    /// wasn't asked for yet.
    fn draw_without_room(&mut self, key: &Key, bits: u32) -> bool {
        if self.no_room.is_empty() {
            return false;
        }
        let frame = self.frame;
        let size = self.no_room.get_mut(key).and_then(|sizes| sizes.iter_mut().find(|n| n.dpxs_bits == bits));
        size.map(|n| n.used = frame).is_some()
    }

    fn has_no_room(&self, key: &Key, bits: u32) -> bool {
        !self.no_room.is_empty()
            && self.no_room.get(key).is_some_and(|sizes| sizes.iter().any(|n| n.dpxs_bits == bits))
    }

    /// The glyph at about this size. A glyph of another size stands in while the exact one is on its
    /// way (the text scales it): zooming never blanks the text. Slug curves have no size.
    pub fn lookup(&mut self, font: &Font, glyph: GlyphId, dpxs: f32, kind: u32) -> Lookup {
        let local = self.local_of(font);
        self.lookup_local(local, glyph, dpxs, kind)
    }

    /// `lookup` by the session's font id (the font is open already).
    fn lookup_local(&mut self, local: u32, glyph: GlyphId, dpxs: f32, kind: u32) -> Lookup {
        if self.local_font(local).is_some_and(|f| f.failed) {
            return Lookup::Empty;
        }
        let sizeless = kind == wire::kind::SLUG;
        let bits = if sizeless { 0 } else { dpxs.to_bits() };
        let key: Key = (local, glyph, kind);
        self.uses.push([local, glyph as u32, kind]);
        let frame = self.frame;
        let mut stand_in = None;
        if let Some(held) = self.ready.get_mut(&key) {
            if let Some(h) = held.iter_mut().find(|h| h.dpxs_bits == bits) {
                h.used = frame;
                return match h.entry.atlas_kind {
                    wire::glyph::EMPTY => Lookup::Empty,
                    _ => Lookup::Ready(h.entry),
                };
            }
            // the nearest size, by ratio
            let want = dpxs.max(f32::MIN_POSITIVE);
            let near = held
                .iter_mut()
                .filter(|h| h.entry.atlas_kind != wire::glyph::EMPTY)
                .min_by(|a, b| ratio(f32::from_bits(a.dpxs_bits), want).total_cmp(&ratio(f32::from_bits(b.dpxs_bits), want)));
            if let Some(h) = near {
                h.used = frame;
                stand_in = Some(h.entry);
            }
        }
        // A new instance of a variable font (an animated axis) has nothing of its own yet: the
        // same glyph of another instance of the file stands in, so the text never blanks or
        // stalls the frame while the exact instance is made. An atlas image comes from the
        // nearest size; slug curves (sizeless) from the instance nearest on the axes, which for
        // an animated weight is the value drawn a frame before. A draw that records once into a
        // kept draw list (a Motion slide, a render target) is not drawn again when the answer
        // arrives, so without a stand-in it presented the letter blank: the motion deck's weight
        // wave flickered, a letter vanishing on each frame its weight stepped to a new value.
        if stand_in.is_none() {
            if let Some((font, members)) = self.local_font(local).and_then(|f| Some((f, self.groups.get(&f.group)?))) {
                let want = dpxs.max(f32::MIN_POSITIVE);
                let mut best: Option<(f32, HalGlyphEntry)> = None;
                for &other in members.iter().filter(|o| **o != local) {
                    let Some(held) = self.ready.get(&(other, glyph, kind)) else { continue };
                    for h in held.iter().filter(|h| h.entry.atlas_kind != wire::glyph::EMPTY) {
                        let r = if sizeless {
                            axis_distance(&font.coords, self.local_font(other).map_or(&[], |f| &f.coords))
                        } else {
                            ratio(f32::from_bits(h.dpxs_bits), want)
                        };
                        if best.as_ref().is_none_or(|b| r < b.0) {
                            best = Some((r, h.entry));
                        }
                    }
                }
                stand_in = best.map(|b| b.1);
            }
        }
        // one the host had no room for is asked for again only at a touch, and never waited for
        let no_room = self.draw_without_room(&key, bits);
        if !no_room && self.requested.insert((key, bits)) {
            self.out_requests.entry((local, kind)).or_default().push((glyph as u32, dpxs));
        }
        // a glyph with a stand-in does not hold the frame back: only a draw with nothing to show
        // for it waits
        if stand_in.is_none() && !no_room {
            self.draw_pending.insert((key, bits));
        }
        self.uses_awaited = true;
        match stand_in {
            Some(entry) => Lookup::Ready(entry),
            None => Lookup::Pending,
        }
    }

    /// The glyph's SDF if the host has sent it, or else asks for it without holding the frame, so
    /// the caller draws its slug curves until then. A font's first miss also asks for its ASCII.
    pub fn get_or_request_outline_sdf(&mut self, font: &Font, glyph: GlyphId, dpxs: f32) -> OutlineSdf {
        let local = self.local_of(font);
        if let Some(sdf) = self.held_outline_sdf(local, glyph, dpxs) {
            return sdf;
        }
        // a glyph with no outline (a space) has no SDF to ask the host for
        if font.glyph_outline_rc(glyph).is_none() {
            return OutlineSdf::Unavailable;
        }
        self.request_outline_sdf(local, glyph, dpxs);
        if self.prewarm_sdf_sizes.insert((local, dpxs.to_bits())) {
            let ascii = font.with_ttf_parser_face(|face| (' '..='~').filter_map(|ch| face.glyph_index(ch)).collect::<Vec<_>>());
            let glyphs = ascii.into_iter().map(|id| id.0).filter(|id| font.glyph_outline_rc(*id).is_some()).collect();
            self.out_prewarms.push((local, dpxs, glyphs));
        }
        OutlineSdf::Pending
    }

    /// An SDF kept from `get_or_request_outline_sdf` (a prepared run), looked up again by its key:
    /// one the host took back is asked for again the same way.
    pub fn refresh_outline_sdf(&mut self, glyph: RasterizedGlyph) -> OutlineSdf {
        let source = glyph.source;
        if source.font == 0 {
            return OutlineSdf::Ready(glyph);
        }
        let dpxs = f32::from_bits(source.dpxs_bits);
        if let Some(sdf) = self.held_outline_sdf(source.font, source.glyph, dpxs) {
            return sdf;
        }
        self.request_outline_sdf(source.font, source.glyph, dpxs);
        OutlineSdf::Pending
    }

    /// The SDF if it's held, or `Unavailable` if none is coming; `None` when it has to be asked for.
    fn held_outline_sdf(&mut self, local: u32, glyph: GlyphId, dpxs: f32) -> Option<OutlineSdf> {
        if self.local_font(local).is_some_and(|f| f.failed) {
            return Some(OutlineSdf::Unavailable);
        }
        let bits = dpxs.to_bits();
        let key: Key = (local, glyph, wire::kind::SDF);
        let frame = self.frame;
        if let Some(h) = self.ready.get_mut(&key).and_then(|held| held.iter_mut().find(|h| h.dpxs_bits == bits)) {
            h.used = frame;
            let entry = h.entry;
            if entry.atlas_kind == wire::glyph::EMPTY {
                return Some(OutlineSdf::Unavailable);
            }
            self.uses.push([local, glyph as u32, wire::kind::SDF]);
            let source = GlyphSource { font: local, glyph, kind: wire::kind::SDF, dpxs_bits: bits };
            return Some(OutlineSdf::Ready(self.rasterized_from(&entry, source)));
        }
        // one the host had no room for draws its slug curves, and is asked for again only at a touch
        if self.draw_without_room(&key, bits) {
            self.uses.push([local, glyph as u32, wire::kind::SDF]);
            self.uses_awaited = true;
            return Some(OutlineSdf::Unavailable);
        }
        None
    }

    fn request_outline_sdf(&mut self, local: u32, glyph: GlyphId, dpxs: f32) {
        if self.requested.insert(((local, glyph, wire::kind::SDF), dpxs.to_bits())) {
            self.out_background_requests.entry(local).or_default().push((glyph as u32, dpxs));
        }
    }

    pub fn raster(
        &mut self,
        font: &Font,
        glyph: GlyphId,
        dpxs: f32,
        kind: u32,
        settings: &Settings,
    ) -> Option<RasterizedGlyph> {
        let local = self.local_of(font);
        let sizeless = kind == wire::kind::SLUG;
        let source = GlyphSource { font: local, glyph, kind, dpxs_bits: if sizeless { 0 } else { dpxs.to_bits() } };
        match self.lookup_local(local, glyph, dpxs, kind) {
            Lookup::Ready(e) => Some(self.rasterized_from(&e, source)),
            Lookup::Empty => None,
            Lookup::Pending => {
                // Use the host's metric calculation, including bitmap strike scaling and SDF
                // padding/minimum resolution. Planning does not render pixels or allocate a slot.
                // AUTO starts with this same SDF plan; its MSDF upgrade preserves the rectangle.
                let (size, padding, origin, scale) = if let Some(plan) = plan_color(font, glyph, dpxs) {
                    (
                        plan.key.size,
                        COLOR_PADDING,
                        plan.origin_in_dpxs,
                        plan.dpxs_per_em,
                    )
                } else {
                    let plan = plan_outline_raster(font, glyph, dpxs, settings, kind == wire::kind::COVERAGE)?;
                    (
                        plan.image_size(),
                        plan.padding,
                        plan.origin_in_dpxs,
                        plan.dpxs_per_em,
                    )
                };
                Some(RasterizedGlyph {
                    atlas_kind: AtlasKind::Unresolved,
                    // No AtlasInfo is needed to draw an unresolved instance. Its texels are set
                    // separately from these bounds, which describe the eventual glyph rectangle.
                    atlas_image_bounds: Rect::new(Point::new(0, 0), size),
                    atlas_image_padding: padding,
                    atlas_plane: 0,
                    origin_in_dpxs: origin,
                    dpxs_per_em: scale,
                    source,
                })
            }
        }
    }

    /// A glyph kept from an earlier draw (a prepared run, a cached cell), looked up again: the
    /// answer that arrived since, an upgraded slot, or a new request when its entry was taken
    /// back. Kept glyphs are used glyphs: this keeps their slots from being let go. A glyph still
    /// on its way stays as it was (its rectangle is already the eventual one) and is reported
    /// pending for this draw, like any text drawn this frame.
    pub fn refresh(&mut self, glyph: RasterizedGlyph) -> RasterizedGlyph {
        let source = glyph.source;
        if source.font == 0 {
            return glyph;
        }
        match self.lookup_local(source.font, source.glyph, f32::from_bits(source.dpxs_bits), source.kind) {
            Lookup::Ready(e) => self.rasterized_from(&e, source),
            // nothing there (any more): its old rectangle may hold another glyph now
            Lookup::Empty | Lookup::Pending => RasterizedGlyph { atlas_kind: AtlasKind::Unresolved, ..glyph },
        }
    }

    fn rasterized_from(&self, e: &HalGlyphEntry, source: GlyphSource) -> RasterizedGlyph {
        RasterizedGlyph { source, ..self.rasterized(e) }
    }

    pub fn rasterized(&self, e: &HalGlyphEntry) -> RasterizedGlyph {
        RasterizedGlyph {
            atlas_kind: match e.atlas_kind {
                wire::glyph::COLOR => AtlasKind::Color,
                wire::glyph::MSDF => AtlasKind::Msdf,
                wire::glyph::COVERAGE => AtlasKind::Coverage { phases: (e.size_h as u8).max(1) },
                _ => AtlasKind::Grayscale,
            },
            atlas_image_bounds: Rect::new(Point::new(e.rect[0] as usize, e.rect[1] as usize), Size::new(e.rect[2] as usize, e.rect[3] as usize)),
            atlas_image_padding: e.padding as usize,
            atlas_plane: e.plane as u8,
            origin_in_dpxs: Point::new(e.origin[0], e.origin[1]),
            dpxs_per_em: e.scale,
            source: GlyphSource::default(),
        }
    }

    /// A slug glyph kept from an earlier draw (a prepared run), looked up again (see `refresh`).
    pub fn refresh_slug(&mut self, glyph: SlugGlyphInfo) -> SlugGlyphInfo {
        let source = glyph.source;
        if source.font == 0 {
            return glyph;
        }
        match self.lookup_local(source.font, source.glyph, 0.0, wire::kind::SLUG) {
            Lookup::Ready(e) => SlugGlyphInfo { source, ..Self::slug_info(&e) },
            // nothing there (any more): its old curves may be another glyph's now
            Lookup::Empty | Lookup::Pending => SlugGlyphInfo { curve_offset: 0, curve_count: 0, ..glyph },
        }
    }

    /// A slug glyph of `font` as the client holds it, with the key a kept copy is looked up by.
    pub fn slug(&mut self, font: &Font, glyph: GlyphId) -> SlugLookup {
        let local = self.local_of(font);
        let source = GlyphSource { font: local, glyph, kind: wire::kind::SLUG, dpxs_bits: 0 };
        match self.lookup_local(local, glyph, 0.0, wire::kind::SLUG) {
            Lookup::Ready(e) => SlugLookup::Ready(SlugGlyphInfo { source, ..Self::slug_info(&e) }),
            Lookup::Empty => SlugLookup::Empty,
            Lookup::Pending => match Self::unresolved_slug_info(font, glyph) {
                Some(info) => SlugLookup::Ready(SlugGlyphInfo { source, ..info }),
                None => SlugLookup::Empty,
            },
        }
    }

    /// The slug curves a kept SDF draws as while it's not held, or `None` while they're on their way.
    pub fn slug_stand_in(&mut self, source: GlyphSource) -> Option<SlugGlyphInfo> {
        match self.lookup_local(source.font, source.glyph, 0.0, wire::kind::SLUG) {
            Lookup::Ready(e) => Some(Self::slug_info(&e)),
            Lookup::Empty | Lookup::Pending => None,
        }
    }

    pub fn slug_info(e: &HalGlyphEntry) -> SlugGlyphInfo {
        SlugGlyphInfo {
            origin_in_ems: Point::new(e.origin[0], e.origin[1]),
            size_in_ems: Size::new(e.scale, e.size_h),
            curve_offset: e.rect[0] as usize,
            curve_count: e.rect[1] as usize,
            band_offset: e.rect[2] as usize,
            band_count: e.rect[3] as usize,
            fill_flags: 0,
            source: GlyphSource::default(),
        }
    }

    /// The zero-curve slot covers nothing, but has the same box as the host's slug curves.
    pub fn unresolved_slug_info(font: &Font, glyph: GlyphId) -> Option<SlugGlyphInfo> {
        let bounds = font.glyph_outline_rc(glyph)?.bounds_in_ems();
        if bounds.size.width <= 0.000001 || bounds.size.height <= 0.000001 {
            return None;
        }
        Some(SlugGlyphInfo {
            origin_in_ems: bounds.origin,
            size_in_ems: bounds.size,
            curve_offset: 0,
            curve_count: 0,
            band_offset: 0,
            band_count: 0,
            fill_flags: 0,
            source: GlyphSource::default(),
        })
    }

    // ---- the host's answers

    pub fn on_opened(&mut self, local: u32, status: u32) {
        if status != wire::font_status::OPENED {
            if let Some(font) = (local as usize).checked_sub(1).and_then(|i| self.fonts.get_mut(i)) {
                font.failed = true;
            }
            // nothing will come for what was asked of it
            self.requested.retain(|((l, _, _), _)| *l != local);
        }
    }

    pub fn on_atlas(&mut self, kind: u32, generation: u32, height: u32) {
        let old = if kind == wire::atlas::SLUG { &mut self.slug_generation } else { &mut self.raster_generation };
        let changed = *old != 0 && *old != generation;
        *old = generation;
        if changed {
            // every entry of the older generation is void
            let slug = kind == wire::atlas::SLUG;
            self.ready.retain(|(_, _, k), _| (*k == wire::kind::SLUG) != slug);
            self.slots.retain(|_, (_, keys)| keys.first().is_none_or(|((_, _, k), _)| (*k == wire::kind::SLUG) != slug));
            if !slug {
                self.prewarm_sdf_sizes.clear();
            }
            self.epoch += 1;
        }
        if kind == wire::atlas::RASTER {
            // the ASCII asked for ahead of time may be gone with the slots a shrink took back
            if height < self.raster_height {
                self.prewarm_sdf_sizes.clear();
            }
            self.raster_height = height;
        }
        // a new size may have room for what had none
        if !self.no_room.is_empty() {
            self.retry_no_room = true;
            self.touch_soon = true;
        }
    }

    pub fn on_ready(&mut self, local: u32, entries: &[HalGlyphEntry]) {
        let frame = self.frame;
        for e in entries {
            if e.replaces != 0 {
                self.upgrade(e);
                continue;
            }
            let key: Key = (local, e.glyph as u16, e.kind);
            self.requested.remove(&(key, e.dpxs_bits));
            if e.atlas_kind == wire::glyph::NO_ROOM {
                // asked for once more if it's still drawn at the next touch, which tells the host
                // exactly what's on screen, then only once there may be room
                let sizes = self.no_room.entry(key).or_default();
                if sizes.iter().all(|n| n.dpxs_bits != e.dpxs_bits) {
                    sizes.push(NoRoom { dpxs_bits: e.dpxs_bits, used: 0 });
                    self.retry_no_room = true;
                    self.touch_soon = true;
                }
                continue;
            }
            if let Some(sizes) = self.no_room.get_mut(&key) {
                sizes.retain(|n| n.dpxs_bits != e.dpxs_bits);
                if sizes.is_empty() {
                    self.no_room.remove(&key);
                }
            }
            let held = self.ready.entry(key).or_default();
            match held.iter_mut().find(|h| h.dpxs_bits == e.dpxs_bits) {
                Some(h) => {
                    h.entry = *e;
                    h.used = frame;
                }
                None => held.push(Held { dpxs_bits: e.dpxs_bits, entry: *e, used: frame }),
            }
            if e.slot != 0 {
                self.slots.entry(e.slot).or_insert_with(|| (e.slot_gen, SmallVec::new())).1.push((key, e.dpxs_bits));
            }
        }
    }

    /// The plain field of slot `e.replaces` became a multi-channel one: its entries now name the
    /// new slot and rectangle (size, padding and metrics are the same).
    fn upgrade(&mut self, e: &HalGlyphEntry) {
        let Some((_, keys)) = self.slots.remove(&e.replaces) else { return };
        for (key, bits) in &keys {
            if let Some(h) = self.ready.get_mut(key).and_then(|v| v.iter_mut().find(|h| h.dpxs_bits == *bits)) {
                h.entry.atlas_kind = e.atlas_kind;
                h.entry.plane = e.plane;
                h.entry.rect = e.rect;
                h.entry.padding = e.padding;
                h.entry.slot = e.slot;
                h.entry.slot_gen = e.slot_gen;
            }
        }
        self.slots.insert(e.slot, (e.slot_gen, keys));
        // nothing names the plain field's slot any more
        self.out_releases.push((e.replaces, e.replaces_gen));
    }

    pub fn on_evicted(&mut self, slots: &[(u32, u32)]) {
        for (slot, gen) in slots {
            let Some((held_gen, keys)) = self.slots.remove(slot) else { continue };
            if held_gen != *gen {
                self.slots.insert(*slot, (held_gen, keys));
                continue;
            }
            for (key, bits) in keys {
                if let Some(v) = self.ready.get_mut(&key) {
                    v.retain(|h| h.dpxs_bits != bits);
                    if v.is_empty() {
                        self.ready.remove(&key);
                    }
                }
            }
            self.epoch += 1;
            self.touch_soon = true;
            self.retry_no_room = true;
        }
    }

    /// The glyphs looked up since the last call, for the draw list that drew them.
    pub fn take_uses(&mut self, into: &mut Vec<GlyphUse>) -> bool {
        into.append(&mut self.uses);
        std::mem::take(&mut self.uses_awaited)
    }

    /// Whether this frame's end sweeps (`sweep`): the caller then names the glyphs its kept
    /// draw lists still show.
    pub fn sweep_due(&self) -> bool {
        (self.frame + 1).is_multiple_of(SWEEP_FRAMES) || self.touch_soon
    }

    /// A glyph a live draw list shows: in use, every size of it held.
    pub fn retained(&mut self, glyph: GlyphUse) {
        let frame = self.frame;
        let key = (glyph[0], glyph[1] as u16, glyph[2]);
        if let Some(held) = self.ready.get_mut(&key) {
            for h in held.iter_mut() {
                h.used = frame;
            }
        }
        if !self.no_room.is_empty() {
            if let Some(sizes) = self.no_room.get_mut(&key) {
                for n in sizes.iter_mut() {
                    n.used = frame;
                }
            }
        }
    }

    /// The end of a draw. Every `SWEEP_FRAMES`: glyphs not in use for `IDLE_FRAMES` are let go
    /// of (their slots become the host's first candidates when its atlas is full), and the slots
    /// in use are touched, so a full atlas takes back what is least recently DRAWN, not what was
    /// delivered first.
    ///
    /// In use = looked up by a draw, or kept on screen by a live draw list (the caller reports
    /// those with `retained` before this, when `sweep_due`). A list that is not redrawn (a
    /// render target painted again from its kept instances, a code pane at rest) shows its
    /// glyphs without looking them up. Before, they were let go after IDLE_FRAMES, the host
    /// drew other glyphs into their slots, and words went blank or garbled ("Re ax").
    ///
    /// Right after the host takes slots back, or has no room for a glyph, the ones this frame drew
    /// are touched at its end too: a resting screen draws too few frames to say what it still shows.
    pub fn end_frame(&mut self) {
        self.frame += 1;
        // lookups no draw list took (a measurement) are no one's
        self.uses.clear();
        self.out_awaited_without_list |= std::mem::take(&mut self.uses_awaited);
        let sweep = self.frame.is_multiple_of(SWEEP_FRAMES);
        let soon = std::mem::take(&mut self.touch_soon);
        if !soon && !sweep {
            return;
        }
        if sweep {
            let limit = self.frame.saturating_sub(IDLE_FRAMES);
            self.release_idle(limit);
            // what's on screen changed since the last sweep, so there may be room now
            self.retry_no_room = true;
        }
        let last = std::mem::replace(&mut self.touched_at, self.frame);
        // only this frame's glyphs when the host needs to know exactly what's on screen
        let since = if soon { self.frame - 1 } else { last };
        self.out_touches.clear();
        for held in self.ready.values() {
            for h in held {
                if h.used >= since && h.entry.slot != 0 {
                    self.out_touches.push((h.entry.slot, h.entry.slot_gen));
                }
            }
        }
        self.out_touches.sort_unstable();
        self.out_touches.dedup();
        if std::mem::take(&mut self.retry_no_room) {
            // the host places them once it has this touch, so it can take back what's not drawn now
            let mut again = Vec::new();
            let requested = &self.requested;
            self.no_room.retain(|key, sizes| {
                sizes.retain(|n| {
                    let drawn = n.used >= since;
                    if drawn {
                        again.push((*key, n.dpxs_bits));
                    }
                    // one still on its way stays until its answer, so that answer isn't news
                    drawn || requested.contains(&(*key, n.dpxs_bits))
                });
                !sizes.is_empty()
            });
            for (key, bits) in again {
                if self.requested.insert((key, bits)) {
                    self.out_requests.entry((key.0, key.2)).or_default().push((key.1 as u32, f32::from_bits(bits)));
                }
            }
        }
    }

    fn release_idle(&mut self, limit: u64) {
        let mut dropped: Vec<(Key, u32, u32)> = Vec::new();
        self.ready.retain(|key, held| {
            held.retain(|h| {
                let keep = h.used >= limit;
                if !keep {
                    dropped.push((*key, h.dpxs_bits, h.entry.slot));
                }
                keep
            });
            !held.is_empty()
        });
        for (key, bits, slot) in dropped {
            if let Some((gen, keys)) = self.slots.get_mut(&slot) {
                keys.retain(|k| *k != (key, bits));
                if keys.is_empty() {
                    self.out_releases.push((slot, *gen));
                    self.slots.remove(&slot);
                }
            }
        }
    }

    pub fn take_outbox(&mut self) -> Outbox {
        let mut requests: Vec<GlyphRequest> = self.out_requests.drain().map(|((local, kind), glyphs)| (local, kind, glyphs)).collect();
        requests.sort_by_key(|r| (r.0, r.1));
        let mut background_requests: Vec<GlyphRequest> = self.out_background_requests.drain().map(|(local, glyphs)| (local, wire::kind::SDF, glyphs)).collect();
        background_requests.sort_by_key(|r| r.0);
        // the ASCII goes last, so the host starts on this frame's own glyphs
        for (local, dpxs, ascii) in std::mem::take(&mut self.out_prewarms) {
            let bits = dpxs.to_bits();
            let mut glyphs = Vec::new();
            for id in ascii {
                let key: Key = (local, id, wire::kind::SDF);
                let is_held = self.ready.get(&key).is_some_and(|held| held.iter().any(|h| h.dpxs_bits == bits));
                if !is_held && !self.has_no_room(&key, bits) && self.requested.insert((key, bits)) {
                    glyphs.push((id as u32, dpxs));
                }
            }
            if !glyphs.is_empty() {
                background_requests.push((local, wire::kind::SDF, glyphs));
            }
        }
        let mut pending = std::mem::take(&mut self.out_pending);
        pending.extend(self.draw_pending.drain().map(|((font, glyph, kind), bits)| (font, glyph as u32, kind, bits)));
        let awaited_without_list = std::mem::take(&mut self.out_awaited_without_list);
        Outbox { opens: std::mem::take(&mut self.out_opens), requests, background_requests, releases: std::mem::take(&mut self.out_releases), touches: std::mem::take(&mut self.out_touches), pending, awaited_without_list }
    }

    /// Takes back an outbox's pending and touch lists once the host has been told, for the next
    /// frame's.
    pub fn recycle(&mut self, outbox: Outbox) {
        let Outbox { mut pending, mut touches, .. } = outbox;
        pending.clear();
        self.out_pending = pending;
        // touches made since that outbox was taken are still to be sent
        if self.out_touches.is_empty() {
            touches.clear();
            self.out_touches = touches;
        }
    }
}

/// How far apart two instances of a font are on their variation axes (an axis one of them
/// does not name counts as its full value).
fn axis_distance(a: &[(u32, f32)], b: &[(u32, f32)]) -> f32 {
    let value = |v: &[(u32, f32)], tag: u32| v.iter().find(|(t, _)| *t == tag).map(|(_, x)| *x);
    let mut d = 0.0;
    for &(tag, x) in a {
        d += (x - value(b, tag).unwrap_or(0.0)).abs();
    }
    for &(tag, x) in b {
        if value(a, tag).is_none() {
            d += x.abs();
        }
    }
    d
}

fn ratio(have: f32, want: f32) -> f32 {
    let r = have.max(f32::MIN_POSITIVE) / want;
    if r < 1.0 { 1.0 / r } else { r }
}

#[derive(Debug)]
pub struct Rasterizer {
    settings: Settings,
    sdfer: Sdfer,
    msdfer: Msdfer,
    client: GlyphClient,
}

impl std::fmt::Debug for GlyphClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GlyphClient").field("held", &self.held()).field("pending", &self.pending()).finish()
    }
}

impl Rasterizer {
    pub fn new(settings: Settings) -> Self {
        Self { settings, sdfer: Sdfer::new(settings.sdfer), msdfer: Msdfer::new(settings.msdfer), client: GlyphClient::default() }
    }

    /// Bumped when glyph entries were taken away: what was built on them is stale.
    pub fn epoch(&self) -> u64 {
        self.client.epoch()
    }

    pub fn client(&self) -> &GlyphClient {
        &self.client
    }

    pub fn client_mut(&mut self) -> &mut GlyphClient {
        &mut self.client
    }

    pub fn sdfer(&self) -> &Sdfer {
        &self.sdfer
    }

    pub fn msdfer(&self) -> &Msdfer {
        &self.msdfer
    }

    pub fn msdf_resolution(&self) -> MsdfResolutionSettings {
        self.settings.msdf_resolution
    }

    pub fn msdf_complexity(&self) -> MsdfComplexitySettings {
        self.settings.msdf_complexity
    }

    pub fn outline_rasterization_mode(&self) -> OutlineRasterizationMode {
        self.settings.outline_rasterization_mode
    }

    pub fn set_outline_rasterization_mode(&mut self, mode: OutlineRasterizationMode) {
        self.settings.outline_rasterization_mode = mode;
    }

    /// A field serves every size up to the smallest one made, so those sizes all ask for that one.
    pub fn rasterize_glyph(&mut self, font: &Font, glyph_id: GlyphId, dpxs_per_em: f32) -> Option<RasterizedGlyph> {
        let dpxs_per_em = if font.has_glyph_raster_image(glyph_id, dpxs_per_em) { dpxs_per_em } else {
            dpxs_per_em.max(self.settings.msdf_resolution.min_dpxs_per_em)
        };
        let kind = match self.settings.outline_rasterization_mode {
            OutlineRasterizationMode::Sdf => wire::kind::SDF,
            OutlineRasterizationMode::Msdf => wire::kind::AUTO,
        };
        self.client
            .raster(font, glyph_id, dpxs_per_em, kind, &self.settings)
    }

    pub(crate) fn rasterize_coverage(&mut self, font: &Font, glyph: GlyphId, dpxs: f32) -> Option<RasterizedGlyph> {
        self.client.raster(font, glyph, dpxs, wire::kind::COVERAGE, &self.settings)
    }

    /// See `GlyphClient::get_or_request_outline_sdf`. Sizes below the minimum all use the same
    /// atlas image, so they all ask for it at the minimum.
    pub fn get_or_queue_glyph_outline_sdf(&mut self, font: &Font, glyph_id: GlyphId, dpxs_per_em: f32) -> OutlineSdf {
        self.client.get_or_request_outline_sdf(font, glyph_id, dpxs_per_em.max(self.settings.msdf_resolution.min_dpxs_per_em))
    }

    /// See `GlyphClient::refresh`: what a kept glyph draws as now.
    pub fn refresh_glyph(&mut self, glyph: RasterizedGlyph) -> RasterizedGlyph {
        self.client.refresh(glyph)
    }

    /// See `GlyphClient::refresh_slug`.
    pub fn refresh_slug_glyph(&mut self, glyph: SlugGlyphInfo) -> SlugGlyphInfo {
        self.client.refresh_slug(glyph)
    }

    /// See `GlyphClient::take_uses`.
    pub fn take_glyph_uses(&mut self, into: &mut Vec<GlyphUse>) -> bool {
        self.client.take_uses(into)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        makepad_platform::HostBuf,
        text::{font::FontId as Fid, font_face::FontFace, layouter, rasterizer::Rasterizer as Rz},
    };
    use std::{cell::RefCell, rc::Rc};

    fn instance(id: u64, wght: f32) -> Font {
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../widgets/resources/RobotoFlex.ttf");
        let data = HostBuf::from_file_mmap_or_read(path).expect("font");
        let mut face = FontFace::from_data_and_index(data, 0).expect("face");
        face.set_variations(&[(u32::from_be_bytes(*b"wght"), wght)]);
        Font::new(Fid::from(id), Rc::new(RefCell::new(Rz::new(layouter::Settings::default().loader.rasterizer))), face, 0.0, 0.0)
    }

    fn entry(glyph: u32, size: f32, slot: u32) -> HalGlyphEntry {
        HalGlyphEntry {
            glyph, dpxs_bits: size.to_bits(), kind: wire::kind::SDF, atlas_kind: wire::glyph::GRAY, plane: 0,
            rect: [8, 8, 12, 14], padding: 2, origin: [1.0, 9.0], scale: size, size_h: 0.0, slot, slot_gen: 1, replaces: 0, replaces_gen: 0,
        }
    }

    #[test]
    fn coverage_answer_keeps_native_metrics_and_plane() {
        let font = instance(0xB0, 400.0);
        let mut rasterizer = Rz::new(Settings::default());
        let pending = rasterizer.rasterize_coverage(&font, 44, 11.5).unwrap();
        let local = pending.source.font;
        assert_eq!(pending.atlas_kind, AtlasKind::Unresolved);
        assert_eq!((pending.dpxs_per_em, pending.atlas_image_padding), (11.5, 1));
        assert_eq!(rasterizer.client.take_outbox().requests, [(local, wire::kind::COVERAGE, vec![(44, 11.5)])]);
        let size = pending.atlas_image_bounds.size;
        let answer = HalGlyphEntry {
            kind: wire::kind::COVERAGE, atlas_kind: wire::glyph::COVERAGE, plane: 2, padding: 1,
            rect: [8, 8, size.width as u32, size.height as u32], size_h: 2.0, ..entry(44, 11.5, 7)
        };
        // A single-cell host leaves size_h zero. Never sample its neighbour.
        let single = rasterizer.client.rasterized(&HalGlyphEntry { size_h: 0.0, ..answer });
        assert_eq!(single.atlas_kind, AtlasKind::Coverage { phases: 1 });
        rasterizer.client.on_ready(local, &wire::read_entries(&wire::pack_entries(&[answer]), 1));
        let ready = rasterizer.refresh_glyph(pending);
        assert_eq!((ready.atlas_kind, ready.atlas_plane), (AtlasKind::Coverage { phases: 2 }, 2));
        assert_eq!(ready.atlas_image_bounds.size, size);
        assert_eq!(ready.source, pending.source);
        // A neighbouring strike can stand in. Preserve its true scale so
        // the vertex shader won't snap a scaled bitmap to the device grid.
        let stand_in = rasterizer.rasterize_coverage(&font, 44, 13.0).unwrap();
        assert_eq!(stand_in.dpxs_per_em, 11.5);
        assert_eq!(stand_in.atlas_image_bounds, ready.atlas_image_bounds);
        assert_eq!(stand_in.source.dpxs_bits, 13.0f32.to_bits());
        assert_eq!(rasterizer.client.take_outbox().requests, [(local, wire::kind::COVERAGE, vec![(44, 13.0)])]);
        assert_eq!(rasterizer.rasterize_glyph(&font, 44, 11.5).unwrap().dpxs_per_em, 32.0);
    }

    /// A glyph kept from a draw while it was still on its way (a prepared run a widget caches,
    /// as Sandbox's HUD figures do) draws with its pixels once they arrive: the draw looks it up
    /// again by its key. Before, it stayed a zero-coverage placeholder forever ('STRIKE' drew
    /// as 'STR  E' on macOS: I and K were not in the atlas at that size when the run was shaped).
    #[test]
    fn a_kept_glyph_that_was_pending_draws_once_its_answer_arrives() {
        let a = instance(0xB1, 400.0);
        let settings = layouter::Settings::default().loader.rasterizer;
        let mut client = GlyphClient::default();
        let kept = client.raster(&a, 44, 24.0, wire::kind::SDF, &settings).expect("planned");
        assert_eq!(kept.atlas_kind, AtlasKind::Unresolved);
        assert_ne!(kept.source.font, 0, "a lent-atlas glyph carries its key");
        // a draw that asks before its end whether it waits on glyphs (a kept list) sees this one
        assert_eq!(client.queued(), 1, "a glyph asked for in this draw is queued until the draw's end sends it");
        // still on its way: it stays the placeholder and holds this draw
        let _ = client.take_outbox();
        assert_eq!(client.queued(), 0, "the draw's end sent it");
        assert_eq!(client.refresh(kept).atlas_kind, AtlasKind::Unresolved);
        assert!(!client.take_outbox().pending.is_empty(), "a kept pending glyph is reported pending");
        let local = kept.source.font;
        client.on_ready(local, &[entry(44, 24.0, 7)]);
        let now = client.refresh(kept);
        assert_eq!(now.atlas_kind, AtlasKind::Grayscale);
        assert_eq!(now.atlas_image_bounds, Rect::new(Point::new(8, 8), Size::new(12, 14)));
        assert_eq!(now.source, kept.source);
    }

    /// A lookup of a glyph on its way is handed to the list that took the draw's uses, and
    /// to the frame's end when no list did, which reports it in the outbox.
    #[test]
    fn a_glyph_on_its_way_is_claimed_by_a_list_or_reported_unclaimed() {
        let a = instance(0xB4, 400.0);
        let settings = layouter::Settings::default().loader.rasterizer;
        let mut client = GlyphClient::default();
        let _ = client.raster(&a, 48, 16.0, wire::kind::SDF, &settings);
        let mut list = Vec::new();
        assert!(client.take_uses(&mut list), "a pending glyph is awaited by the list");
        assert!(!client.take_uses(&mut list), "a list takes it once");
        client.end_frame();
        assert!(!client.take_outbox().awaited_without_list);
        let local = client.local_of(&a);
        let _ = client.raster(&a, 49, 16.0, wire::kind::SDF, &settings);
        client.end_frame();
        let outbox = client.take_outbox();
        assert!(outbox.awaited_without_list, "a lookup no list took is reported");
        client.on_ready(local, &[entry(48, 16.0, 13), entry(49, 16.0, 14)]);
        let _ = client.raster(&a, 48, 16.0, wire::kind::SDF, &settings);
        assert!(!client.take_uses(&mut list), "a glyph that is here is not awaited");
    }

    /// A glyph drawn only from a kept snapshot is in use: its slot is not let go after the idle
    /// frames (it was, and the host could give the slot to another glyph under the kept rect).
    #[test]
    fn a_kept_glyph_drawn_every_frame_keeps_its_slot() {
        let a = instance(0xB2, 400.0);
        let settings = layouter::Settings::default().loader.rasterizer;
        let mut client = GlyphClient::default();
        let first = client.raster(&a, 45, 30.0, wire::kind::SDF, &settings).expect("planned");
        client.on_ready(first.source.font, &[entry(45, 30.0, 9)]);
        let kept = client.raster(&a, 45, 30.0, wire::kind::SDF, &settings).expect("ready");
        assert_eq!(kept.atlas_kind, AtlasKind::Grayscale);
        for _ in 0..(IDLE_FRAMES + 2 * SWEEP_FRAMES) {
            let _ = client.refresh(kept);
            client.end_frame();
        }
        assert!(client.take_outbox().releases.is_empty(), "a glyph drawn every frame is not released");
        assert_eq!(client.held(), 1);
    }

    /// A glyph on screen in a draw list that is not redrawn (a render target painted again from
    /// its kept instances, a code pane at rest) is not looked up for a long while, yet still
    /// shown: the draw list keeps its glyphs (`take_uses`), and at the sweep the caller names
    /// them (`retained`). They keep their slots; a glyph no list shows is let go. Before, they
    /// were released after IDLE_FRAMES and the host drew other glyphs into their slots (the
    /// Relax deck title read "Re ax" on a node).
    #[test]
    fn a_glyph_in_a_retained_list_keeps_its_slot_and_an_unshown_one_is_let_go() {
        let a = instance(0xB3, 400.0);
        let settings = layouter::Settings::default().loader.rasterizer;
        let mut client = GlyphClient::default();
        let shown = client.raster(&a, 46, 18.0, wire::kind::SDF, &settings).expect("planned");
        let mut list = Vec::new();
        client.take_uses(&mut list);
        let _ = client.raster(&a, 47, 18.0, wire::kind::SDF, &settings).expect("planned");
        client.on_ready(shown.source.font, &[entry(46, 18.0, 11), entry(47, 18.0, 12)]);
        let _ = client.take_outbox();
        assert_eq!(list, vec![[shown.source.font, 46, wire::kind::SDF]], "the list keeps what it drew");
        let mut releases = Vec::new();
        for _ in 0..(IDLE_FRAMES + 2 * SWEEP_FRAMES) {
            if client.sweep_due() {
                for glyph in &list {
                    client.retained(*glyph);
                }
            }
            client.end_frame();
            releases.extend(client.take_outbox().releases);
        }
        assert_eq!(releases, vec![(12, 1)], "only the glyph no list shows is let go");
        assert_eq!(client.held(), 1);
    }

    /// The slots in use are touched at every sweep, so the host's eviction takes the least
    /// recently DRAWN glyphs, not the ones delivered first (a title on screen for minutes was
    /// the oldest delivery, so the first taken when the store filled).
    #[test]
    fn the_sweep_touches_the_slots_in_use() {
        let a = instance(0xB4, 400.0);
        let settings = layouter::Settings::default().loader.rasterizer;
        let mut client = GlyphClient::default();
        let g = client.raster(&a, 48, 18.0, wire::kind::SDF, &settings).expect("planned");
        let _ = client.raster(&a, 49, 18.0, wire::kind::SDF, &settings).expect("planned");
        client.on_ready(g.source.font, &[entry(48, 18.0, 21), entry(49, 18.0, 22)]);
        let _ = client.take_outbox();
        let mut touches = Vec::new();
        // the first sweep still sees both deliveries; the second only what was drawn since
        for _ in 0..2 * SWEEP_FRAMES {
            let _ = client.raster(&a, 48, 18.0, wire::kind::SDF, &settings);
            client.end_frame();
            let out = client.take_outbox();
            if !out.touches.is_empty() {
                touches = out.touches;
            }
        }
        assert_eq!(touches, vec![(21, 1)], "only the slot drawn since the last sweep is touched");
    }

    /// A glyph the host had no room for (what's left in its atlas is all on screen) draws as
    /// nothing without holding the frame back. It's asked for once more right after the next
    /// touch, which names only what that frame drew, then again only once there may be room.
    #[test]
    fn a_glyph_with_no_room_draws_blank_without_waiting_and_is_asked_again_after_a_touch() {
        let a = instance(0xB6, 400.0);
        let settings = layouter::Settings::default().loader.rasterizer;
        let mut client = GlyphClient::default();
        let shown = client.raster(&a, 51, 20.0, wire::kind::SDF, &settings).expect("planned");
        let local = shown.source.font;
        let _ = client.raster(&a, 52, 20.0, wire::kind::SDF, &settings).expect("planned");
        client.on_ready(local, &[entry(51, 20.0, 61), entry(52, 20.0, 62)]);
        let _ = client.take_outbox();
        let asks_for = |out: &Outbox, glyph: u32| out.requests.iter().any(|r| r.2.iter().any(|g| g.0 == glyph));
        let no_room = HalGlyphEntry { atlas_kind: wire::glyph::NO_ROOM, ..entry(53, 20.0, 0) };
        // a frame draws 51 and a new glyph the host has no room for
        let _ = client.raster(&a, 51, 20.0, wire::kind::SDF, &settings);
        let _ = client.raster(&a, 53, 20.0, wire::kind::SDF, &settings);
        client.end_frame();
        assert!(asks_for(&client.take_outbox(), 53));
        client.on_ready(local, &[no_room]);
        let blank = client.raster(&a, 53, 20.0, wire::kind::SDF, &settings).expect("planned");
        assert_eq!(blank.atlas_kind, AtlasKind::Unresolved);
        let _ = client.raster(&a, 51, 20.0, wire::kind::SDF, &settings);
        client.end_frame();
        let out = client.take_outbox();
        assert!(out.pending.is_empty(), "a glyph with no room doesn't hold the frame");
        assert_eq!(out.touches, vec![(61, 1)], "only the slot this frame drew");
        assert!(asks_for(&out, 53), "asked for once more after the touch");
        // no room again: it stays blank and isn't asked for until something changes
        client.on_ready(local, &[no_room]);
        for _ in 0..3 {
            let _ = client.raster(&a, 53, 20.0, wire::kind::SDF, &settings);
            client.end_frame();
            let out = client.take_outbox();
            assert!(out.pending.is_empty() && out.requests.is_empty() && out.touches.is_empty());
        }
        // the host took a slot back, so there may be room now
        client.on_evicted(&[(62, 1)]);
        let _ = client.raster(&a, 53, 20.0, wire::kind::SDF, &settings);
        client.end_frame();
        assert!(asks_for(&client.take_outbox(), 53));
        client.on_ready(local, &[entry(53, 20.0, 63)]);
        assert_eq!(client.raster(&a, 53, 20.0, wire::kind::SDF, &settings).unwrap().atlas_kind, AtlasKind::Grayscale);
    }

    /// The host's "no room" is kept per size, found by the glyph alone: a live list that names the
    /// glyph keeps every refused size of it asked for, and no other glyph's.
    #[test]
    fn a_retained_glyph_keeps_all_its_sizes_without_room_and_no_other_glyphs() {
        let a = instance(0xB8, 400.0);
        let mut client = GlyphClient::default();
        let local = client.local_of(&a);
        let no_room = |glyph, size| HalGlyphEntry { atlas_kind: wire::glyph::NO_ROOM, ..entry(glyph, size, 0) };
        client.end_frame();
        client.end_frame();
        client.on_ready(local, &[no_room(60, 12.0), no_room(60, 24.0), no_room(61, 12.0)]);
        client.on_ready(local, &[no_room(60, 12.0)]);
        assert_eq!(client.no_room[&(local, 60, wire::kind::SDF)].len(), 2, "a size refused again is held once");
        client.end_frame();
        assert!(client.no_room.is_empty(), "glyphs nothing drew are forgotten at the touch");
        client.on_ready(local, &[no_room(60, 12.0), no_room(60, 24.0), no_room(61, 12.0)]);
        client.retained([local, 60, wire::kind::SDF]);
        client.end_frame();
        let mut asked: Vec<_> = client.take_outbox().requests.into_iter().flat_map(|r| r.2).collect();
        asked.sort_by(|x, y| x.1.total_cmp(&y.1));
        assert_eq!(asked, [(60, 12.0), (60, 24.0)], "both sizes of the shown glyph, not the unshown one");
        // room for one size leaves the other refused
        client.on_ready(local, &[entry(60, 12.0, 81)]);
        assert!(!client.has_no_room(&(local, 60, wire::kind::SDF), 12.0f32.to_bits()));
        assert!(client.has_no_room(&(local, 60, wire::kind::SDF), 24.0f32.to_bits()));
        client.on_ready(local, &[entry(60, 24.0, 82)]);
        assert!(client.no_room.is_empty(), "no empty list is left behind");
    }

    /// Local ids count up from 1 and index the opened fonts; 0 and ids never given out name none.
    #[test]
    fn local_ids_name_the_opened_fonts_and_nothing_else() {
        let (a, b) = (instance(0xD1, 300.0), instance(0xD2, 700.0));
        let mut client = GlyphClient::default();
        assert_eq!((client.local_of(&a), client.local_of(&b), client.local_of(&a)), (1, 2, 1));
        assert_eq!(client.fonts_open(), 2);
        assert_eq!(client.fonts[0].group, client.fonts[1].group, "two instances of one file");
        assert_ne!(client.fonts[0].coords, client.fonts[1].coords);
        for unknown in [0, 3, u32::MAX] {
            assert!(client.local_font(unknown).is_none());
            client.on_opened(unknown, wire::font_status::BAD);
            assert!(matches!(client.lookup_local(unknown, 5, 20.0, wire::kind::SDF), Lookup::Pending));
        }
        client.on_opened(2, wire::font_status::MISSING);
        assert!(matches!(client.lookup(&b, 5, 20.0, wire::kind::SDF), Lookup::Empty), "a font that didn't open draws nothing");
        assert!(matches!(client.lookup(&a, 5, 20.0, wire::kind::SDF), Lookup::Pending), "the other still draws");
    }

    /// The touch list goes out with the outbox and comes back with `recycle`, so a sweep reuses
    /// its storage, and a recycled outbox never drops touches made since it was taken.
    #[test]
    fn the_touch_list_reuses_its_storage() {
        let a = instance(0xB9, 400.0);
        let mut client = GlyphClient::default();
        let local = client.local_of(&a);
        client.on_ready(local, &[entry(70, 18.0, 91), entry(71, 18.0, 92)]);
        let touch = |client: &mut GlyphClient| {
            client.retained([local, 70, wire::kind::SDF]);
            client.touch_soon = true;
            client.end_frame();
        };
        touch(&mut client);
        let first = client.take_outbox();
        assert_eq!(first.touches, [(91, 1), (92, 1)]);
        let storage = first.touches.as_ptr();
        client.recycle(first);
        assert!(client.out_touches.is_empty(), "a recycled list isn't sent again");
        touch(&mut client);
        let second = client.take_outbox();
        assert_eq!((second.touches.as_slice(), second.touches.as_ptr()), (&[(91, 1)][..], storage));
        touch(&mut client);
        client.recycle(second);
        assert_eq!(client.out_touches, [(91, 1)], "touches not sent yet stay");
    }

    /// Once the multi-channel field replaces a glyph's plain one, nothing names the plain field's
    /// slot any more: the session lets go of it, so the host can take it back first.
    #[test]
    fn an_upgrade_lets_go_of_the_plain_fields_slot() {
        let a = instance(0xB7, 400.0);
        let settings = layouter::Settings::default().loader.rasterizer;
        let mut client = GlyphClient::default();
        let g = client.raster(&a, 54, 60.0, wire::kind::AUTO, &settings).expect("planned");
        client.on_ready(g.source.font, &[HalGlyphEntry { kind: wire::kind::AUTO, ..entry(54, 60.0, 71) }]);
        let _ = client.take_outbox();
        let up = HalGlyphEntry { kind: wire::kind::AUTO, atlas_kind: wire::glyph::MSDF, dpxs_bits: 0, replaces: 71, replaces_gen: 1, ..entry(54, 60.0, 72) };
        client.on_ready(0, &[up]);
        assert_eq!(client.take_outbox().releases, vec![(71, 1)]);
        assert_eq!(client.raster(&a, 54, 60.0, wire::kind::AUTO, &settings).unwrap().atlas_kind, AtlasKind::Msdf);
    }

    /// A slug glyph kept in a prepared run is looked up again when drawn: curves taken back and
    /// delivered again elsewhere draw from where they are now.
    #[test]
    fn a_kept_slug_glyph_follows_its_curves() {
        let a = instance(0xB5, 400.0);
        let mut client = GlyphClient::default();
        let SlugLookup::Ready(kept) = client.slug(&a, 50) else { panic!("an outline glyph") };
        assert_eq!(kept.curve_count, 0, "on its way");
        let local = kept.source.font;
        let slug = |offset: u32, slot: u32| HalGlyphEntry {
            glyph: 50, dpxs_bits: 0, kind: wire::kind::SLUG, atlas_kind: wire::glyph::SLUG, plane: 0,
            rect: [offset, 12, 0, 0], padding: 0, origin: [0.0; 2], scale: 0.5, size_h: 0.7, slot, slot_gen: 1, replaces: 0, replaces_gen: 0,
        };
        client.on_ready(local, &[slug(100, 31)]);
        assert_eq!(client.refresh_slug(kept).curve_offset, 100);
        client.on_evicted(&[(31, 1)]);
        assert_eq!(client.refresh_slug(kept).curve_count, 0, "taken back: drawn as nothing (not someone else's curves), asked for again");
        client.on_ready(local, &[slug(400, 32)]);
        assert_eq!(client.refresh_slug(kept).curve_offset, 400);
    }

    /// An animated axis makes a new font instance per value: until its own glyph arrives the
    /// same glyph of another instance of the file stands in (no blank, no frame held back).
    #[test]
    fn a_new_variable_instance_draws_with_a_sibling_until_its_own_glyph_arrives() {
        let (a, b) = (instance(0xA1, 300.0), instance(0xA2, 301.0));
        let mut client = GlyphClient::default();
        // the first instance is asked for and answered
        assert!(matches!(client.lookup(&a, 5, 20.0, wire::kind::SDF), Lookup::Pending));
        let la = client.local_of(&a);
        let entry = HalGlyphEntry {
            glyph: 5, dpxs_bits: 20.0f32.to_bits(), kind: wire::kind::SDF, atlas_kind: wire::glyph::GRAY, plane: 0,
            rect: [4, 4, 16, 16], padding: 2, origin: [0.0; 2], scale: 20.0, size_h: 0.0, slot: 9, slot_gen: 1, replaces: 0, replaces_gen: 0,
        };
        client.on_ready(la, &[entry]);
        let _ = client.take_outbox();
        // the second instance: nothing of its own, a sibling's glyph stands in and holds nothing back
        assert!(matches!(client.lookup(&b, 5, 20.0, wire::kind::SDF), Lookup::Ready(_)));
        let out = client.take_outbox();
        assert!(out.pending.is_empty(), "a glyph with a stand-in does not hold the frame");
        assert!(out.requests.iter().any(|r| !r.2.is_empty()), "its own glyph is still asked for");
    }

    /// Slug curves (all text by default) of a new variable instance: the curves of the instance
    /// nearest on the axis stand in until its own arrive, never the zero-curve box. Before, a
    /// letter whose animated weight stepped to a value not drawn yet drew blank for that frame
    /// (the motion deck's weight wave flickered: Motion records a frame once, so the HAL's wait
    /// for the answer redrew nothing).
    #[test]
    fn a_new_variable_instance_draws_slug_curves_of_the_nearest_weight_until_its_own_arrive() {
        let (light, heavy, mid) = (instance(0xC1, 300.0), instance(0xC2, 800.0), instance(0xC3, 760.0));
        let mut client = GlyphClient::default();
        let slug = |offset: u32, slot: u32| HalGlyphEntry {
            glyph: 50, dpxs_bits: 0, kind: wire::kind::SLUG, atlas_kind: wire::glyph::SLUG, plane: 0,
            rect: [offset, 12, 0, 0], padding: 0, origin: [0.0; 2], scale: 0.5, size_h: 0.7, slot, slot_gen: 1, replaces: 0, replaces_gen: 0,
        };
        let SlugLookup::Ready(first) = client.slug(&light, 50) else { panic!("an outline glyph") };
        assert_eq!(first.curve_count, 0, "the first instance of the file has nothing to stand in");
        client.on_ready(first.source.font, &[slug(100, 41)]);
        let SlugLookup::Ready(second) = client.slug(&heavy, 50) else { panic!("an outline glyph") };
        assert_eq!(second.curve_offset, 100, "the only other instance stands in");
        client.on_ready(second.source.font, &[slug(200, 42)]);
        let _ = client.take_outbox();
        // a weight not drawn before: the nearest weight's curves, and nothing holds the frame
        let SlugLookup::Ready(now) = client.slug(&mid, 50) else { panic!("an outline glyph") };
        assert_eq!((now.curve_offset, now.curve_count), (200, 12), "760 draws with 800's curves, not blank");
        let out = client.take_outbox();
        assert!(out.pending.is_empty(), "a stand-in does not hold the frame");
        assert!(out.requests.iter().any(|r| r.1 == wire::kind::SLUG && r.2.iter().any(|g| g.0 == 50)), "its own curves are asked for");
        // its own curves, once here
        client.on_ready(now.source.font, &[slug(300, 43)]);
        assert_eq!(client.refresh_slug(now).curve_offset, 300);
    }
}
