//! Glyph rasterisation shared by the text layout and the HAL's font service: the settings, the
//! atlas rectangle packer, and the pure steps that turn a glyph outline (or an embedded bitmap)
//! into pixels. A *plan* is the cheap part (size, atlas key, metrics, from the outline's bounds);
//! rendering it is the expensive part, so a caller that finds the key in its atlas never pays it.

use {
    super::{
        font::{Font, GlyphId},
        font_atlas::{GlyphImageKey, GlyphImageKind},
        geom::{Point, Rect, Size},
        glyph_outline::{GlyphOutline, OutlineComplexity},
        image::{Bgra, Image, SubimageMut, R},
        msdfer::{self, Msdfer},
        sdfer::{self, Sdfer},
    },
    std::rc::Rc,
};

#[derive(Clone, Copy, Debug)]
pub struct Settings {
    pub sdfer: sdfer::Settings,
    pub msdfer: msdfer::Settings,
    pub msdf_resolution: MsdfResolutionSettings,
    pub msdf_complexity: MsdfComplexitySettings,
    pub outline_rasterization_mode: OutlineRasterizationMode,
    pub atlas_size: Size<usize>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            sdfer: sdfer::Settings {
                padding: 4,
                radius: 8.0,
                cutoff: 0.25,
            },
            msdfer: msdfer::Settings {
                padding: 4,
                radius: 8.0,
                cutoff: 0.25,
                corner_angle_threshold: 3.0,
            },
            msdf_resolution: MsdfResolutionSettings {
                min_request_dpxs_per_em: 20.0,
                min_dpxs_per_em: 32.0,
                base_dpxs_per_em: 64.0,
                max_dpxs_per_em: 128.0,
                target_feature_texels: 1.75,
                dpx_quantum: 8.0,
                min_feature_floor_ems: 1.0 / 1024.0,
            },
            msdf_complexity: MsdfComplexitySettings {
                max_outline_commands: 180,
                max_estimated_segments: 1000,
            },
            outline_rasterization_mode: OutlineRasterizationMode::Msdf,
            atlas_size: default_text_atlas_size(),
        }
    }
}

/// The glyph atlas size: 2048 x 2048 unless `MAKEPAD_TEXT_ATLAS_SIZE` (`1024` or `1024x2048`)
/// names another.
pub fn default_text_atlas_size() -> Size<usize> {
    std::env::var("MAKEPAD_TEXT_ATLAS_SIZE")
        .ok()
        .and_then(|raw| parse_text_atlas_size_value(raw.trim()))
        .unwrap_or_else(|| Size::new(2048, 2048))
}

pub fn parse_text_atlas_size_value(value: &str) -> Option<Size<usize>> {
    if value.is_empty() {
        return None;
    }

    fn parse_dim(dim: &str) -> Option<usize> {
        let parsed = dim.trim().parse::<usize>().ok()?;
        if (256..=8192).contains(&parsed) {
            Some(parsed)
        } else {
            None
        }
    }

    if let Some((w, h)) = value.split_once('x').or_else(|| value.split_once('X')) {
        return Some(Size::new(parse_dim(w)?, parse_dim(h)?));
    }

    let dim = parse_dim(value)?;
    Some(Size::new(dim, dim))
}

#[derive(Clone, Copy, Debug)]
pub struct MsdfResolutionSettings {
    pub min_request_dpxs_per_em: f32,
    pub min_dpxs_per_em: f32,
    pub base_dpxs_per_em: f32,
    pub max_dpxs_per_em: f32,
    pub target_feature_texels: f32,
    pub dpx_quantum: f32,
    pub min_feature_floor_ems: f32,
}

#[derive(Clone, Copy, Debug)]
pub struct MsdfComplexitySettings {
    pub max_outline_commands: usize,
    pub max_estimated_segments: usize,
}

#[derive(Clone, Copy, Debug)]
pub struct RasterizedGlyph {
    pub atlas_kind: AtlasKind,
    pub atlas_image_bounds: Rect<usize>,
    pub atlas_image_padding: usize,
    pub atlas_plane: u8,
    pub origin_in_dpxs: Point<f32>,
    pub dpxs_per_em: f32,
    /// What this glyph is (font, glyph, kind, size) when its pixels live in an atlas that is not
    /// this process's: the atlas rectangle above is a snapshot of an answer that can still arrive
    /// (`Unresolved`), be upgraded or be taken back. A draw from a kept glyph looks it up again
    /// through this key. Default (font 0) = an image this process owns; nothing to look up.
    pub source: GlyphSource,
}

/// The key a lent-atlas glyph is looked up by again at draw time (see `RasterizedGlyph::source`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub struct GlyphSource {
    /// the session's font id; 0 = none
    pub font: u32,
    pub glyph: u16,
    /// the request kind (the HAL font wire's `kind`)
    pub kind: u32,
    /// the requested pixels per em, as bits
    pub dpxs_bits: u32,
}

/// What a look-up of an outline glyph's SDF found. Until it's `Ready`, the text draws the glyph's
/// slug curves in its place (`GlyphRendering::Hybrid`).
#[derive(Clone, Copy, Debug)]
pub enum OutlineSdf {
    Ready(RasterizedGlyph),
    /// asked for: the text draws again once it's here
    Pending,
    /// none is coming (no outline, no image, or no room for it)
    Unavailable,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AtlasKind {
    Grayscale,
    /// Bounds name the first of these adjacent, independently padded cells.
    Coverage { phases: u8 },
    Color,
    Msdf,
    /// Valid glyph metrics whose pixels have not arrived from the HAL yet. The draw samples
    /// `UNRESOLVED_RASTER_RECT`, independently of the glyph's image bounds.
    Unresolved,
}

/// The HAL reserves this transparent texel in every plane, including after atlas reclamation.
pub const UNRESOLVED_RASTER_RECT: Rect<usize> = Rect::new(Point::new(0, 0), Size::new(1, 1));

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum OutlineRasterizationMode {
    Sdf,
    Msdf,
}

pub fn glyph_outline_image_size(size_in_ems: Size<f32>, dpxs_per_em: f32) -> Size<usize> {
    let size_in_dpxs = size_in_ems * dpxs_per_em;
    Size::new(
        size_in_dpxs.width.ceil() as usize,
        size_in_dpxs.height.ceil() as usize,
    )
}

/// The largest raster size (device pixels per em) at which an outline glyph `size_in_ems` big, with
/// `padding` all around, fits within half the atlas's side in each dimension. A larger image could
/// never sit in the atlas beside the frame's other glyphs, so a bigger glyph is rasterized at this
/// size and drawn scaled (a glyph draws at its font size over its own `dpxs_per_em`): text that
/// big is soft, never a giant allocation. Infinite for an empty outline.
pub fn max_outline_dpxs_per_em(size_in_ems: Size<f32>, padding: usize, atlas_size: Size<usize>) -> f32 {
    // One pixel under the room, so the ceiling of the image size never passes it.
    let room = |side: usize| ((side / 2).saturating_sub(2 * padding) as f32 - 1.0).max(1.0);
    let fit = |room: f32, ems: f32| if ems > 0.0 { room / ems } else { f32::INFINITY };
    fit(room(atlas_size.width), size_in_ems.width).min(fit(room(atlas_size.height), size_in_ems.height))
}

pub fn is_msdf_complexity_acceptable(
    settings: MsdfComplexitySettings,
    complexity: OutlineComplexity,
) -> bool {
    complexity.outline_commands <= settings.max_outline_commands
        && complexity.estimated_segments <= settings.max_estimated_segments
}

// ---- plans: what rasterising a glyph needs, known from the outline's bounds alone

/// At this size the default distance field no longer needs minification.
pub const MAX_COVERAGE_DPXS_PER_EM: f32 = 32.0;

/// One atlas allocation, lookup and upload. The vertex shader selects a
/// padded cell after layout and scrolling, on the final device pixel grid.
pub const COVERAGE_PHASES: usize = 2;

pub fn coverage_phase_rect(mut strip: Rect<usize>, phase: usize) -> Rect<usize> {
    debug_assert!(phase < COVERAGE_PHASES && strip.size.width % COVERAGE_PHASES == 0);
    strip.size.width /= COVERAGE_PHASES;
    strip.origin.x += phase * strip.size.width;
    strip
}

pub fn supports_native_coverage(dpxs_per_em: f32) -> bool {
    dpxs_per_em > 0.0 && dpxs_per_em <= MAX_COVERAGE_DPXS_PER_EM
}

/// A single-plane outline. Coverage also needs the exact scale in its cache key:
/// two sizes with the same rounded bounds do not have the same stem weights.
pub struct SdfPlan {
    pub key: GlyphImageKey,
    pub coverage: bool,
    pub padding: usize,
    pub origin_in_dpxs: Point<f32>,
    pub dpxs_per_em: f32,
    zones: [f32; 3],
    outline: Rc<GlyphOutline>,
}

impl SdfPlan {
    /// The quad spans one cell even when the atlas holds multiple phases.
    pub fn image_size(&self) -> Size<usize> {
        if self.coverage { coverage_phase_rect(self.key.size.into(), 0).size } else { self.key.size }
    }

    /// The atlas pixels including transparent padding.
    pub fn render(&self, sdfer: &mut Sdfer) -> Image<R> {
        if self.coverage {
            let mut image = Image::new(self.key.size);
            let fit = self.outline.grid_fit(self.dpxs_per_em, &self.zones);
            for i in 0..COVERAGE_PHASES {
                let inner = coverage_phase_rect(self.key.size.into(), i).unpad(self.padding);
                fit.rasterize(i, self.origin_in_dpxs.y, &mut image.subimage_mut(inner));
            }
            return image;
        }
        render_sdf(sdfer, &self.outline, self.dpxs_per_em, self.key.size)
    }

    /// A copy of the outline for a thread that renders it.
    pub fn outline(&self) -> GlyphOutline {
        (*self.outline).clone()
    }
}

/// Renders the distance field of `outline`, `size` pixels (the coverage plus the padding all around).
pub fn render_sdf(sdfer: &mut Sdfer, outline: &GlyphOutline, dpxs_per_em: f32, size: Size<usize>) -> Image<R> {
    let image_size = size - Size::from(sdfer.settings().padding) * 2;
    let mut coverage = Image::new(image_size);
    outline.rasterize(dpxs_per_em, &mut coverage.subimage_mut(image_size.into()));
    let mut sdf = Image::<R>::new(size);
    sdfer.coverage_to_sdf(
        &coverage.subimage(image_size.into()),
        &mut sdf.subimage_mut(Rect::from(size)),
    );
    sdf
}

pub fn plan_outline_sdf(
    font: &Font,
    glyph_id: GlyphId,
    dpxs_per_em: f32,
    settings: &Settings,
) -> Option<SdfPlan> {
    plan_outline_raster(font, glyph_id, dpxs_per_em, settings, false)
}

/// Raster text drawn at its native size can keep small glyphs as analytical coverage.
/// Clients that require distance fields (including scaled text) use `plan_outline_sdf`.
pub fn plan_outline_raster(
    font: &Font,
    glyph_id: GlyphId,
    mut dpxs_per_em: f32,
    settings: &Settings,
    prefer_coverage: bool,
) -> Option<SdfPlan> {
    debug_assert_eq!(settings.sdfer.padding, settings.msdfer.padding);
    let coverage = prefer_coverage && supports_native_coverage(dpxs_per_em);
    if !coverage {
        dpxs_per_em = dpxs_per_em.max(settings.msdf_resolution.min_dpxs_per_em);
    }
    let mut outline = None;
    let bounds_in_ems = font.glyph_outline_bounds_in_ems(glyph_id, &mut outline)?;
    let outline = outline.unwrap_or_else(|| font.glyph_outline_rc(glyph_id).unwrap());
    let padding = if coverage { 1 } else { settings.sdfer.padding };
    let mut room = settings.atlas_size;
    if coverage {
        room.width /= COVERAGE_PHASES;
    }
    dpxs_per_em = dpxs_per_em.min(max_outline_dpxs_per_em(bounds_in_ems.size, padding, room));
    let mut origin_in_dpxs = bounds_in_ems.origin * dpxs_per_em;
    let size = if coverage {
        // Integrate in baseline coordinates, including the fractional row
        // under a curved bottom or a descender. Allow for the rightmost phase.
        origin_in_dpxs.y = origin_in_dpxs.y.floor();
        let last = (COVERAGE_PHASES - 1) as f32 / COVERAGE_PHASES as f32;
        let w = (bounds_in_ems.size.width * dpxs_per_em + last).ceil() as usize;
        let h = ((bounds_in_ems.max().y * dpxs_per_em).ceil() - origin_in_dpxs.y) as usize;
        Size::new((w + 2 * padding) * COVERAGE_PHASES, h + 2 * padding)
    } else {
        glyph_outline_image_size(bounds_in_ems.size, dpxs_per_em) + Size::from(padding) * 2
    };
    Some(SdfPlan {
        coverage,
        key: GlyphImageKey {
            font_id: font.id(),
            glyph_id,
            size,
            kind: GlyphImageKind::OutlineSdf,
        },
        padding,
        origin_in_dpxs,
        dpxs_per_em,
        zones: [0.0, font.x_height_in_ems() * dpxs_per_em, font.cap_height_in_ems() * dpxs_per_em],
        outline,
    })
}

/// A glyph outline as a multi-channel distance field. Small text, and outlines too complex for
/// the MSDF generator, have no plan: they use the plain distance field.
pub struct MsdfPlan {
    pub key: GlyphImageKey,
    pub padding: usize,
    pub origin_in_dpxs: Point<f32>,
    pub dpxs_per_em: f32,
    outline: Rc<GlyphOutline>,
}

impl MsdfPlan {
    /// A copy of the outline for a thread that renders it.
    pub fn outline(&self) -> GlyphOutline {
        (*self.outline).clone()
    }
}

pub fn plan_outline_msdf(
    font: &Font,
    glyph_id: GlyphId,
    dpxs_per_em: f32,
    settings: &Settings,
) -> Option<MsdfPlan> {
    // Always keep small text on SDF, even if an MSDF slot already exists.
    if dpxs_per_em <= settings.msdf_resolution.min_request_dpxs_per_em {
        return None;
    }
    let mut outline = None;
    let bounds_in_ems = font.glyph_outline_bounds_in_ems(glyph_id, &mut outline)?;
    let outline = outline.unwrap_or_else(|| font.glyph_outline_rc(glyph_id).unwrap());
    if !is_msdf_complexity_acceptable(settings.msdf_complexity, outline.complexity()) {
        return None;
    }
    let padding = settings.msdfer.padding;
    let dpxs_per_em = dpxs_per_em.max(settings.msdf_resolution.min_dpxs_per_em)
        .min(max_outline_dpxs_per_em(bounds_in_ems.size, padding, settings.atlas_size));
    let image_size = glyph_outline_image_size(bounds_in_ems.size, dpxs_per_em);
    Some(MsdfPlan {
        key: GlyphImageKey {
            font_id: font.id(),
            glyph_id,
            size: image_size + Size::from(padding) * 2,
            kind: GlyphImageKind::OutlineMsdf,
        },
        padding,
        origin_in_dpxs: bounds_in_ems.origin * dpxs_per_em,
        dpxs_per_em,
        outline,
    })
}

/// Renders the multi-channel distance field of `outline`, `size` pixels.
pub fn render_msdf(msdfer: &mut Msdfer, outline: &GlyphOutline, dpxs_per_em: f32, size: Size<usize>) -> Image<Bgra> {
    let mut msdf = Image::<Bgra>::new(size);
    msdfer.outline_to_msdf(outline, dpxs_per_em, &mut msdf.subimage_mut(Rect::from(size)));
    msdf
}

/// An embedded colour bitmap of a glyph, scaled toward the display size.
pub struct ColorPlan {
    pub key: GlyphImageKey,
    /// the bitmap (without padding)
    pub target: Size<usize>,
    pub origin_in_dpxs: Point<f32>,
    pub dpxs_per_em: f32,
}

pub const COLOR_PADDING: usize = 2;

pub fn plan_color(font: &Font, glyph_id: GlyphId, dpxs_per_em: f32) -> Option<ColorPlan> {
    // Keep a little extra resolution above the display size so minor magnification
    // (line scaling, fractional DPI) stays crisp without re-introducing aliasing.
    const HEADROOM: f32 = 1.5;

    font.with_glyph_raster_image(glyph_id, dpxs_per_em, |raster_image| {
        let native = raster_image.decode_size();
        let native_dpxs = raster_image.dpxs_per_em();

        // Color emoji ship at one large native strike; pre-shrink toward display size so it
        // isn't minified (no mipmaps) into a blocky look. Never upscale.
        let scale = if native_dpxs > 0.0 {
            (dpxs_per_em * HEADROOM / native_dpxs).clamp(0.0, 1.0)
        } else {
            1.0
        };
        // Quantize the scale into coarse buckets (powers of 1.25, rounded up toward
        // native). The atlas slot and the strike decode below are keyed by the
        // resulting size, so without this a continuous zoom or a fractional-DPI
        // change re-decodes the full strike and allocates a fresh slot for every
        // sub-pixel size step. Rounding up keeps at least the requested resolution,
        // and the achieved-scale compensation below keeps the on-screen size exact.
        const SIZE_BUCKET_FACTOR: f32 = 1.25;
        let scale = if scale > 0.0 && scale < 1.0 {
            let steps = ((1.0 / scale).ln() / SIZE_BUCKET_FACTOR.ln() + 1.0e-3).floor();
            (1.0 / SIZE_BUCKET_FACTOR.powf(steps)).min(1.0)
        } else {
            scale
        };
        let target = if scale < 1.0 {
            Size::new(
                ((native.width as f32 * scale).round() as usize).max(1),
                ((native.height as f32 * scale).round() as usize).max(1),
            )
        } else {
            native
        };
        // Scale actually achieved after integer rounding. Scaling both origin_in_dpxs
        // and dpxs_per_em by it keeps the glyph's on-screen size & position invariant
        // (the draw side works in em units = *_in_dpxs / dpxs_per_em).
        //
        // width and height are rounded independently above, so their ratios can differ
        // slightly; we apply one uniform scale (origin is scaled on both axes and
        // dpxs_per_em is a scalar), so use the geometric mean of the per-axis ratios to
        // spread the sub-pixel rounding error evenly instead of distorting one axis.
        let achieved_w = if native.width > 0 {
            target.width as f32 / native.width as f32
        } else {
            1.0
        };
        let achieved_h = if native.height > 0 {
            target.height as f32 / native.height as f32
        } else {
            1.0
        };
        let achieved = (achieved_w * achieved_h).sqrt();

        Some(ColorPlan {
            key: GlyphImageKey {
                font_id: font.id(),
                glyph_id,
                size: target + Size::from(2 * COLOR_PADDING),
                kind: GlyphImageKind::Color,
            },
            target,
            origin_in_dpxs: raster_image.origin_in_dpxs() * achieved,
            dpxs_per_em: native_dpxs * achieved,
        })
    })?
}

impl ColorPlan {
    /// Decodes the bitmap into `out` (`key.size` pixels: the bitmap inside the padding).
    pub fn render(&self, font: &Font, glyph_id: GlyphId, dpxs_per_em: f32, out: SubimageMut<Bgra>) {
        font.with_glyph_raster_image(glyph_id, dpxs_per_em, |raster_image| {
            let size = out.size();
            let mut inner = out.subimage_mut(Rect::from(size).unpad(COLOR_PADDING));
            raster_image.decode_scaled(&mut inner);
        });
    }
}

// ---- the atlas rectangle packer

#[derive(Clone, Copy, Debug)]
pub struct AtlasSlot {
    pub rect: Rect<usize>,
    pub plane: AtlasPlane,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AtlasPlane {
    R,
    G,
    B,
    A,
}

impl AtlasPlane {
    pub fn from_index(index: usize) -> Self {
        match index & 3 {
            0 => Self::R,
            1 => Self::G,
            2 => Self::B,
            _ => Self::A,
        }
    }

    pub fn index(self) -> u8 {
        match self {
            Self::R => 0,
            Self::G => 1,
            Self::B => 2,
            Self::A => 3,
        }
    }

    #[inline]
    pub fn set(self, pixel: Bgra, value: u8) -> Bgra {
        match self {
            Self::R => Bgra::new(pixel.b(), pixel.g(), value, pixel.a()),
            Self::G => Bgra::new(pixel.b(), value, pixel.r(), pixel.a()),
            Self::B => Bgra::new(value, pixel.g(), pixel.r(), pixel.a()),
            Self::A => Bgra::new(pixel.b(), pixel.g(), pixel.r(), value),
        }
    }

    pub fn get(self, pixel: Bgra) -> u8 {
        match self {
            Self::R => pixel.r(),
            Self::G => pixel.g(),
            Self::B => pixel.b(),
            Self::A => pixel.a(),
        }
    }
}

#[derive(Debug)]
pub struct MultiPlaneAllocator {
    planes: [RectPacker; 4],
    /// The room free in all four planes. Kept as slots are taken: intersecting the planes' free
    /// rectangles for each shared slot costs the square of their number.
    common: RectPacker,
    plane_used_area: [usize; 4],
    round_robin_cursor: usize,
}

impl MultiPlaneAllocator {
    pub fn new(size: Size<usize>) -> Self {
        Self {
            planes: std::array::from_fn(|_| RectPacker::new(size)),
            common: RectPacker::new(size),
            plane_used_area: [0; 4],
            round_robin_cursor: 0,
        }
    }

    pub fn reset(&mut self, size: Size<usize>) {
        self.planes = std::array::from_fn(|_| RectPacker::new(size));
        self.common = RectPacker::new(size);
        self.plane_used_area = [0; 4];
        self.round_robin_cursor = 0;
    }

    /// Starts over with exactly `used` taken: a slot of one plane takes its rectangle in that
    /// plane, a shared slot (`None`) in all four. Used after an eviction; false when one does
    /// not fit (the allocator then holds what fitted before it).
    pub fn rebuild(&mut self, size: Size<usize>, used: impl IntoIterator<Item = (Rect<usize>, Option<AtlasPlane>)>) -> bool {
        self.reset(size);
        // Top to bottom, the free rectangles above the row being filled are final: set aside, they
        // are not looked at again for every rectangle below them.
        let mut used: Vec<_> = used.into_iter().collect();
        used.sort_unstable_by_key(|(rect, _)| (rect.origin.y, rect.origin.x));
        let mut settled: [Vec<Rect<usize>>; 5] = Default::default();
        let mut row = 0;
        let mut all = true;
        for (rect, plane) in used {
            if rect.origin.y > row {
                row = rect.origin.y;
                for (packer, settled) in self.planes.iter_mut().chain([&mut self.common]).zip(&mut settled) {
                    packer.settle_above(row, settled);
                }
            }
            self.common.subtract(rect);
            let area = rect.size.width.saturating_mul(rect.size.height);
            match plane {
                Some(plane) => {
                    let i = plane.index() as usize;
                    all &= self.planes[i].reserve(rect);
                    self.plane_used_area[i] = self.plane_used_area[i].saturating_add(area);
                }
                None => {
                    for (plane, used_area) in self.planes.iter_mut().zip(&mut self.plane_used_area) {
                        all &= plane.reserve(rect);
                        *used_area = used_area.saturating_add(area);
                    }
                }
            }
        }
        for (packer, settled) in self.planes.iter_mut().chain([&mut self.common]).zip(&mut settled) {
            packer.free_rects.append(settled);
        }
        all
    }

    pub fn allocate_sdf_slot(&mut self, size: Size<usize>) -> Option<AtlasSlot> {
        // Try the least occupied plane first. Stable ordering breaks ties
        // in round-robin order. Search for a fit only until one succeeds.
        let mut order = [0, 1, 2, 3].map(|i| (self.round_robin_cursor + i) & 3);
        order.sort_by_key(|&plane| self.plane_used_area[plane]);
        let (plane, rect) = order.into_iter().find_map(|plane| {
            self.planes[plane].allocate(size).map(|rect| (plane, rect))
        })?;
        self.common.subtract(rect);
        let area = size.width.saturating_mul(size.height);
        self.plane_used_area[plane] = self.plane_used_area[plane].saturating_add(area);
        self.round_robin_cursor = (plane + 1) & 3;
        Some(AtlasSlot {
            rect,
            plane: AtlasPlane::from_index(plane),
        })
    }

    pub fn allocate_shared_slot(&mut self, size: Size<usize>) -> Option<Rect<usize>> {
        let placed = self.common.allocate(size)?;
        for plane in &mut self.planes {
            plane.subtract(placed);
        }
        let area = size.width.saturating_mul(size.height);
        for used in &mut self.plane_used_area {
            *used = used.saturating_add(area);
        }
        Some(placed)
    }
}

#[derive(Clone, Debug)]
pub struct RectPacker {
    size: Size<usize>,
    free_rects: Vec<Rect<usize>>,
}

impl RectPacker {
    fn new(size: Size<usize>) -> Self {
        Self {
            size,
            free_rects: vec![Rect::from(size)],
        }
    }

    fn allocate(&mut self, size: Size<usize>) -> Option<Rect<usize>> {
        if size.width == 0 || size.height == 0 {
            return None;
        }
        let origin = choose_best_fit_origin(&self.free_rects, size)?;
        let rect = Rect::new(origin, size);
        self.subtract(rect);
        Some(rect)
    }

    fn reserve(&mut self, used: Rect<usize>) -> bool {
        if used.size.width == 0 || used.size.height == 0 {
            return false;
        }
        if !Rect::from(self.size).contains_rect(used) {
            return false;
        }
        if !self
            .free_rects
            .iter()
            .copied()
            .any(|free| free.contains_rect(used))
        {
            return false;
        }
        self.subtract(used);
        true
    }

    /// Moves the free rectangles that end above `row` to `settled`. Cutting a rectangle at `row` or
    /// below changes none of them, nor leaves a piece inside one: such a piece reaches `row`.
    fn settle_above(&mut self, row: usize, settled: &mut Vec<Rect<usize>>) {
        self.free_rects.retain(|free| {
            let above = free.max().y < row;
            if above { settled.push(*free); }
            !above
        });
    }

    /// Removes a rectangle, of which part may be taken already.
    fn subtract(&mut self, used: Rect<usize>) {
        // No free rect is inside another, so none of the ones `used` misses can be inside a piece
        // cut from one it hits: only the pieces need pruning, which keeps a big atlas's rebuild fast.
        let mut pieces = Vec::new();
        self.free_rects.retain(|&free| {
            if rects_intersect(free, used) {
                split_free_rect(free, used, &mut pieces);
                false
            } else {
                true
            }
        });
        prune_contained_rects(&mut pieces);
        // A piece spans its parent's full width or height up to the cut.
        // A free rectangle containing it must touch that cut, since going
        // any further would have intersected `used`.
        let max = used.max();
        for &free in &self.free_rects {
            if free.origin.x == max.x || free.origin.y == max.y
                || free.max().x == used.origin.x || free.max().y == used.origin.y {
                pieces.retain(|piece| !free.contains_rect(*piece));
            }
        }
        self.free_rects.append(&mut pieces);
    }
}

fn choose_best_fit_origin(rects: &[Rect<usize>], size: Size<usize>) -> Option<Point<usize>> {
    let mut best_origin = None;
    let mut best_rank = (usize::MAX, usize::MAX, usize::MAX);
    for rect in rects.iter().copied() {
        if size.width > rect.size.width || size.height > rect.size.height {
            continue;
        }
        let leftover_w = rect.size.width - size.width;
        let leftover_h = rect.size.height - size.height;
        if leftover_w == 0 && leftover_h == 0 {
            return Some(rect.origin);
        }
        let short = leftover_w.min(leftover_h);
        let long = leftover_w.max(leftover_h);
        let area = rect.size.width * rect.size.height - size.width * size.height;
        let rank = (short, long, area);
        if rank < best_rank {
            best_rank = rank;
            best_origin = Some(rect.origin);
        }
    }
    best_origin
}

fn prune_contained_rects(rects: &mut Vec<Rect<usize>>) {
    let mut i = 0;
    while i < rects.len() {
        let mut remove_i = false;
        let mut j = i + 1;
        while j < rects.len() {
            if rects[i].contains_rect(rects[j]) {
                rects.swap_remove(j);
                continue;
            }
            if rects[j].contains_rect(rects[i]) {
                remove_i = true;
                break;
            }
            j += 1;
        }
        if remove_i {
            rects.swap_remove(i);
        } else {
            i += 1;
        }
    }
}

fn rects_intersect(a: Rect<usize>, b: Rect<usize>) -> bool {
    let a_max = a.max();
    let b_max = b.max();
    a.origin.x < b_max.x && a_max.x > b.origin.x && a.origin.y < b_max.y && a_max.y > b.origin.y
}

fn split_free_rect(free: Rect<usize>, used: Rect<usize>, out: &mut Vec<Rect<usize>>) {
    let free_max = free.max();
    let used_max = used.max();

    if used.origin.x < free_max.x && used_max.x > free.origin.x {
        if used.origin.y > free.origin.y {
            push_non_empty_rect(
                out,
                Rect::new(
                    free.origin,
                    Size::new(free.size.width, used.origin.y - free.origin.y),
                ),
            );
        }
        if used_max.y < free_max.y {
            push_non_empty_rect(
                out,
                Rect::new(
                    Point::new(free.origin.x, used_max.y),
                    Size::new(free.size.width, free_max.y - used_max.y),
                ),
            );
        }
    }

    if used.origin.y < free_max.y && used_max.y > free.origin.y {
        if used.origin.x > free.origin.x {
            push_non_empty_rect(
                out,
                Rect::new(
                    free.origin,
                    Size::new(used.origin.x - free.origin.x, free.size.height),
                ),
            );
        }
        if used_max.x < free_max.x {
            push_non_empty_rect(
                out,
                Rect::new(
                    Point::new(used_max.x, free.origin.y),
                    Size::new(free_max.x - used_max.x, free.size.height),
                ),
            );
        }
    }
}

fn push_non_empty_rect(out: &mut Vec<Rect<usize>>, rect: Rect<usize>) {
    if rect.size.width != 0 && rect.size.height != 0 {
        out.push(rect);
    }
}

#[cfg(test)]
mod tests {
    use super::{
        coverage_phase_rect, parse_text_atlas_size_value, plan_outline_msdf, plan_outline_raster,
        plan_outline_sdf, Point, Settings, Size, COVERAGE_PHASES,
    };

    fn test_font(file: &str) -> super::Font {
        use crate::{font::{Font, FontId}, font_face::FontFace, HostBuf};
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../widgets/resources").join(file);
        let data = HostBuf::from_file_mmap_or_read(path).unwrap();
        Font::new(FontId::from(1), FontFace::from_data_and_index(data, 0).unwrap(), 0.0, 0.0)
    }

    #[test]
    fn single_plane_strips_balance_load_and_skip_fragmented_planes() {
        use super::{AtlasPlane, MultiPlaneAllocator, Rect};
        let size = Size::new(16, 16);
        let mut atlas = MultiPlaneAllocator::new(size);
        // The least occupied plane has room on both sides, but neither
        // gap can take a full strip. The other three tie on occupied area.
        let middle = Rect::new(Point::new(7, 0), Size::new(2, 16));
        let top = Rect::new(Point::new(0, 0), Size::new(16, 4));
        assert!(atlas.rebuild(size, [
            (middle, Some(AtlasPlane::R)), (top, Some(AtlasPlane::G)),
            (top, Some(AtlasPlane::B)), (top, Some(AtlasPlane::A)),
        ]));
        for plane in [AtlasPlane::G, AtlasPlane::B, AtlasPlane::A] {
            let slot = atlas.allocate_sdf_slot(Size::new(12, 8)).unwrap();
            assert_eq!(slot.plane, plane);
            assert_eq!(slot.rect.origin, Point::new(0, 4));
        }
        assert_eq!(atlas.allocate_sdf_slot(Size::new(6, 8)).unwrap().plane, AtlasPlane::R);
    }

    #[test]
    fn atlas_cuts_keep_exactly_the_maximal_free_rectangles() {
        use super::{rects_intersect, Rect, RectPacker};
        let size = Size::new(7, 6);
        let mut packer = RectPacker::new(size);
        let mut taken = Vec::new();
        assert!(packer.allocate(Size::new(0, 1)).is_none());
        for (x, y, w, h) in [(2, 1, 2, 2), (0, 3, 5, 1), (6, 0, 1, 4), (0, 0, 2, 3)] {
            let used = Rect::new(Point::new(x, y), Size::new(w, h));
            assert!(packer.reserve(used));
            assert!(!packer.reserve(used));
            taken.push(used);
            let free = &packer.free_rects;
            for (i, a) in free.iter().enumerate() {
                assert!(free.iter().enumerate().all(|(j, b)| i == j || !b.contains_rect(*a)));
            }
            // Exhaustively check the remaining space against the occupied cells.
            for x in 0..size.width {
                for y in 0..size.height {
                    for w in 1..=size.width - x {
                        for h in 1..=size.height - y {
                            let r = Rect::new(Point::new(x, y), Size::new(w, h));
                            assert_eq!(free.iter().any(|f| f.contains_rect(r)),
                                !taken.iter().any(|u| rects_intersect(*u, r)), "{r:?}");
                        }
                    }
                }
            }
        }
    }

    /// Shared slots come from exactly the room free in all four planes, however it came about:
    /// slot by slot, or rebuilt from the slots an eviction left.
    #[test]
    fn shared_slots_use_exactly_the_room_all_planes_have() {
        use super::{AtlasPlane, MultiPlaneAllocator, Rect};
        fn check_free(atlas: &MultiPlaneAllocator, used: &[(Rect<usize>, Option<AtlasPlane>)], size: Size<usize>) {
            let sorted = |rects: &[Rect<usize>]| {
                let mut rects: Vec<_> = rects.iter().map(|r| (r.origin.x, r.origin.y, r.size.width, r.size.height)).collect();
                rects.sort_unstable();
                rects
            };
            let taken = |packer: usize| {
                let mut cells = vec![false; size.width * size.height];
                for (r, plane) in used.iter().filter(|(_, p)| packer == 4 || p.is_none_or(|p| p.index() as usize == packer)) {
                    for y in r.origin.y..r.max().y {
                        for x in r.origin.x..r.max().x {
                            assert!(packer == 4 || !cells[y * size.width + x], "{r:?} in {plane:?} overlaps");
                            cells[y * size.width + x] = true;
                        }
                    }
                }
                cells
            };
            for (i, packer) in atlas.planes.iter().chain([&atlas.common]).enumerate() {
                let cells = taken(i);
                let clear = |x0: usize, y0: usize, x1: usize, y1: usize| (y0..y1).all(|y| cells[y * size.width + x0..y * size.width + x1].iter().all(|c| !c));
                // Every free rectangle that no side can move out of.
                let mut maximal = Vec::new();
                for (x0, y0) in (0..size.height).flat_map(|y| (0..size.width).map(move |x| (x, y))) {
                    for x1 in x0 + 1..=size.width {
                        if !clear(x0, y0, x1, y0 + 1) { break; }
                        let y1 = (y0 + 1..=size.height).take_while(|&y1| clear(x0, y1 - 1, x1, y1)).last().unwrap();
                        if !(x0 > 0 && clear(x0 - 1, y0, x0, y1) || x1 < size.width && clear(x1, y0, x1 + 1, y1) || y0 > 0 && clear(x0, y0 - 1, x1, y0)) {
                            maximal.push(Rect::new(Point::new(x0, y0), Size::new(x1 - x0, y1 - y0)));
                        }
                    }
                }
                assert_eq!(sorted(&packer.free_rects), sorted(&maximal), "packer {i}");
            }
        }
        let size = Size::new(24, 20);
        let mut atlas = MultiPlaneAllocator::new(size);
        let mut used = Vec::new();
        let mut seed = 1u32;
        let mut upto = |n: u32| { seed = seed.wrapping_mul(1664525).wrapping_add(1013904223); (seed >> 16) % n };
        for round in 0..8 {
            loop {
                let want = Size::new(2 + upto(5) as usize, 2 + upto(4) as usize);
                if upto(4) == 0 {
                    let Some(rect) = atlas.allocate_shared_slot(want) else { break };
                    used.push((rect, None));
                } else {
                    let Some(slot) = atlas.allocate_sdf_slot(want) else { break };
                    used.push((slot.rect, Some(slot.plane)));
                }
            }
            assert!(used.len() > 20, "round {round} fills the atlas");
            check_free(&atlas, &used, size);
            used.retain(|_| upto(3) != 0);
            assert!(atlas.rebuild(size, used.iter().rev().copied()));
            check_free(&atlas, &used, size);
        }
    }

    #[test]
    fn small_outlines_keep_native_coverage_with_a_clear_border() {
        use super::{glyph_outline_image_size, Image, Sdfer};
        let font = test_font("IBMPlexSans-Text.ttf");
        let settings = Settings::default();
        let mut sdfer = Sdfer::new(settings.sdfer);
        for ch in ['e', 'm', '8', 'H'] {
            let glyph = font.face().with_ttf_parser_face(|face| face.glyph_index(ch)).unwrap().0;
            let outline = font.glyph_outline_rc(glyph).unwrap();
            for px in [9.0, 10.5, 12.0, 20.0] {
                let raw = glyph_outline_image_size(outline.size_in_ems(), px);
                let mut unhinted = Image::new(raw);
                outline.rasterize(px, &mut unhinted.subimage_mut(raw.into()));
                assert!(unhinted.as_pixels().chunks(raw.width).all(|row| row.iter().any(|p| p.r() > 0)));
            }
            for px in [9.0, 10.5, 12.0, 20.0, 20.01, 24.0, 32.0] {
                let plan = plan_outline_raster(&font, glyph, px, &settings, true).unwrap();
                assert!(plan.coverage);
                assert_eq!((plan.dpxs_per_em, plan.padding), (px, 1));
                let bounds = outline.bounds_in_ems();
                let bottom = (bounds.origin.y * px).floor();
                assert_eq!(plan.origin_in_dpxs, Point::new(bounds.origin.x * px, bottom));
                let size = Size::new(
                    (bounds.size.width * px + 0.5).ceil() as usize,
                    ((bounds.max().y * px).ceil() - bottom) as usize,
                );
                let cell = size + Size::from(2);
                assert_eq!(plan.image_size(), cell);
                assert_eq!(plan.key.size, Size::new(2 * cell.width, cell.height));
                let image = plan.render(&mut sdfer);
                let fit = outline.grid_fit(px, &[0.0, font.x_height_in_ems() * px, font.cap_height_in_ems() * px]);
                for i in 0..2 {
                    let mut expected = Image::new(size);
                    fit.rasterize(i, bottom, &mut expected.subimage_mut(size.into()));
                    for y in 0..cell.height {
                        for x in 0..cell.width {
                            let border = x == 0 || y == 0 || x > size.width || y > size.height;
                            let alpha = if border { 0 } else { expected[Point::new(x - 1, y - 1)].r() };
                            assert_eq!(image[Point::new(i * cell.width + x, y)].r(), alpha);
                        }
                    }
                    // A fractional extremum can round onto the next grid line.
                    // Every row between the two extremities must contain ink.
                    let ink = |row: &[super::R]| row.iter().any(|p| p.r() > 0);
                    let rows = expected.as_pixels().chunks_exact(size.width);
                    let first = rows.clone().position(ink).unwrap();
                    let last = rows.clone().rposition(ink).unwrap();
                    assert!(first <= 1 && last + 2 >= size.height);
                    assert!(rows.take(last + 1).skip(first).all(ink));
                }
            }
            for (px, native) in [(32.01, true), (12.0, false)] {
                let plan = plan_outline_raster(&font, glyph, px, &settings, native).unwrap();
                assert!(!plan.coverage);
                assert_eq!((plan.dpxs_per_em, plan.padding), (px.max(32.0), settings.sdfer.padding));
                assert_eq!(plan.render(&mut sdfer).size(), plan.key.size);
            }
        }
    }

    #[test]
    fn native_caps_keep_a_solid_bar_and_even_stems_at_both_x_phases() {
        let settings = Settings::default();
        let mut sdfer = super::Sdfer::new(settings.sdfer);
        for file in ["IBMPlexSans-Text.ttf", "IBMPlexSans-SemiBold.ttf", "LiberationMono-Regular.ttf",
            "NotoSans-Regular.ttf", "jetbrains_mono_variable.ttf"] {
            let font = test_font(file);
            for pt in 9..=24 {
                let px = pt as f32 * 96.0 / 72.0;
                let cap = (font.cap_height_in_ems() * px).round() as usize;
                let mut widths = Vec::new();
                for ch in ['T', 'H'] {
                    let glyph = font.face().with_ttf_parser_face(|face| face.glyph_index(ch)).unwrap().0;
                    let plan = plan_outline_raster(&font, glyph, px, &settings, true).unwrap();
                    assert!(plan.coverage);
                    let image = plan.render(&mut sdfer);
                    let baseline = (image.size().height as f32 + plan.origin_in_dpxs.y) as usize - plan.padding;
                    let top = baseline - cap;
                    for i in 0..COVERAGE_PHASES {
                        let cell = coverage_phase_rect(image.size().into(), i);
                        let alpha = |x, y| image[Point::new(cell.origin.x + x, y)].r() as f32 / 255.0;
                        let w = cell.size.width;
                        let peak = |y| (0..w).map(|x| alpha(x, y)).fold(0.0f32, f32::max);
                        assert!(peak(top - 1) < 0.2 && peak(baseline) < 0.2, "{file} {pt} {ch} {i}");
                        assert!(peak(top) > 0.8 && peak(baseline - 1) > 0.8, "{file} {pt} {ch} {i}");
                        if ch == 'T' {
                            // Away from the junction with the vertical stem.
                            let bar = alpha(1 + w / 4, top);
                            assert!(bar >= 0.85, "{file} {pt} {i} bar {bar}");
                        }
                        let (end, y) = if ch == 'T' { (w, top + cap / 2) } else { (w / 2, top + cap / 4) };
                        let stem = (0..end).map(|x| alpha(x, y));
                        assert!(stem.clone().fold(0.0f32, f32::max) >= 0.85, "{file} {pt} {ch} {i}");
                        widths.push(stem.sum::<f32>());
                    }
                }
                assert!(widths.iter().all(|w| (w - widths[0]).abs() < 0.2), "{file} {pt} {widths:?}");
            }
        }
    }

    #[test]
    fn a_nearby_dot_or_terminal_does_not_distort_a_thin_stroke() {
        let settings = Settings::default();
        let mut sdfer = super::Sdfer::new(settings.sdfer);
        for (file, ch, pt) in [
            ("NotoSans-Regular.ttf", 'i', 9.0),
            ("IBMPlexSans-SemiBold.ttf", 'i', 10.0),
            ("jetbrains_mono_variable.ttf", 'e', 10.0),
            ("jetbrains_mono_variable.ttf", 'e', 11.0),
        ] {
            let font = test_font(file);
            let glyph = font.face().with_ttf_parser_face(|face| face.glyph_index(ch)).unwrap().0;
            let px = pt * 96.0 / 72.0;
            let plan = plan_outline_raster(&font, glyph, px, &settings, true).unwrap();
            let image = plan.render(&mut sdfer);
            let baseline = (image.size().height as f32 + plan.origin_in_dpxs.y) as usize - plan.padding;
            let height = (font.x_height_in_ems() * px).round() as usize;
            let mut widths = [0.0; COVERAGE_PHASES];
            for (i, width) in widths.iter_mut().enumerate() {
                let cell = coverage_phase_rect(image.size().into(), i);
                let alpha = |x, y| image[Point::new(cell.origin.x + x, y)].r() as f32 / 255.0;
                let w = cell.size.width;
                if ch == 'i' {
                    *width = (0..w).map(|x| alpha(x, baseline - height / 2)).sum();
                    assert!(*width >= 0.95);
                } else {
                    let middle = height / 2;
                    assert!((middle - 1..=middle + 1).any(|y| alpha(w / 2, baseline - y) >= 0.85));
                }
            }
            if ch == 'i' {
                assert!((widths[0] - widths[1]).abs() < 0.1, "{file} {pt} {widths:?}");
            }
        }
    }

    /// A glyph asked for at a huge size (a label zoomed far in, 3D text seen up close) plans and
    /// renders at the size its atlas can hold, and draws scaled: the 16,000 px request that once
    /// took a gigabyte per glyph now takes a bounded image. Ordinary sizes are untouched.
    #[test]
    fn a_huge_outline_glyph_rasterizes_at_the_atlas_bound() {
        use crate::{font::{Font, FontId}, font_face::FontFace, sdfer::Sdfer, HostBuf};
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../widgets/resources/IBMPlexSans-Text.ttf");
        let data = HostBuf::from_file_mmap_or_read(path).expect("the test font reads");
        let font = Font::new(FontId::from(1), FontFace::from_data_and_index(data, 0).expect("the test font parses"), 0.0, 0.0);
        let glyph = font.face().with_ttf_parser_face(|face| face.glyph_index('M')).expect("the font has M").0;
        let settings = Settings { atlas_size: Size::new(2048, 2048), ..Settings::default() };
        let room = 2048 / 2;
        let huge = 16_000.0;

        let sdf = plan_outline_sdf(&font, glyph, huge, &settings).expect("M has an outline");
        assert!(sdf.key.size.width <= room && sdf.key.size.height <= room, "bounded plan: the padded SDF fits half the atlas side, {:?}", sdf.key.size);
        assert!(sdf.dpxs_per_em < huge / 10.0, "capped size: the raster is far below the request, {}", sdf.dpxs_per_em);
        let image = sdf.render(&mut Sdfer::new(settings.sdfer));
        assert_eq!(image.size(), sdf.key.size, "bounded render: the image is the planned one, not the requested size");
        assert!(image.size().width > room / 2, "still sharp: the capped glyph uses most of its room");

        let msdf = plan_outline_msdf(&font, glyph, huge, &settings).expect("M takes a multi-channel field");
        assert!(msdf.key.size.width <= room && msdf.key.size.height <= room, "bounded MSDF plan: {:?}", msdf.key.size);

        let small = plan_outline_sdf(&font, glyph, 64.0, &settings).expect("M has an outline");
        assert_eq!(small.dpxs_per_em, 64.0, "ordinary sizes rasterize as asked");
    }

    #[test]
    fn parses_text_atlas_size_from_env_value() {
        assert_eq!(
            parse_text_atlas_size_value("1024"),
            Some(Size::new(1024, 1024))
        );
        assert_eq!(
            parse_text_atlas_size_value("1024x2048"),
            Some(Size::new(1024, 2048))
        );
        assert_eq!(
            parse_text_atlas_size_value("1024X2048"),
            Some(Size::new(1024, 2048))
        );
        assert_eq!(parse_text_atlas_size_value(""), None);
        assert_eq!(parse_text_atlas_size_value("64"), None);
        assert_eq!(parse_text_atlas_size_value("bogus"), None);
    }
}
