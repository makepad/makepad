#[cfg(target_arch = "wasm32")]
use super::{
    font_atlas::{ColorAtlas, GlyphImageKind},
    geom::Size,
    image::{Bgra, Image},
    msdfer::Msdfer,
    rasterizer::{CompletedMsdfJob, CompletedOutlineJob, CompletedSdfJob, QueuedOutlineJob},
    sdfer::Sdfer,
    slug_atlas::SlugAtlas,
};
#[cfg(target_arch = "wasm32")]
use makepad_font_core::raster::render_sdf;
use {
    super::{
        font::{Font, FontId, GlyphId},
        font_face::FontFace,
        font_family::{FontFamily, FontFamilyId},
        layouter::{self, LaidoutText, LayoutParams, Layouter},
        loader::{FontDefinition, FontFamilyDefinition},
        rasterizer::{OutlineRasterizationMode, Rasterizer},
        slug_atlas::SlugGlyphCacheResult,
        system_fallback::SystemFallback,
    },
    crate::makepad_platform::*,
    fxhash::FxHashSet,
    std::{cell::RefCell, rc::Rc},
};
#[cfg(target_arch = "wasm32")]
use std::mem::ManuallyDrop;

/// How we draw glyphs that have outlines. Color glyphs like emoji always come from the atlas.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GlyphRendering {
    /// Native coverage for small, low-density text. Otherwise Slug or the backend's atlas.
    #[default]
    PlatformDefault,
    /// The GPU draws every glyph from its outline's curves.
    Slug,
    /// Glyphs below 128 dpx/em come from the SDF atlas, and a frame waits for the ones it's missing.
    Atlas,
    /// Like `Atlas`, but a glyph draws with Slug until its SDF is ready instead of waiting for it.
    ///
    /// The web has no worker to build SDFs without threads, so there this is the same as `Atlas`.
    Hybrid,
}

pub fn get_glyph_rendering(cx: &Cx) -> GlyphRendering {
    cx.get_global_ref::<GlyphRendering>().copied().unwrap_or_default()
}

/// Sets how we draw glyphs from now on, redrawing everything if text already exists.
///
/// It's fine to call this before any text exists, like in `app_main!`'s `configure`.
pub fn set_glyph_rendering(cx: &mut Cx, glyph_rendering: GlyphRendering) {
    if *cx.global::<GlyphRendering>() == glyph_rendering {
        return;
    }
    *cx.global::<GlyphRendering>() = glyph_rendering;
    if !cx.has_global::<Rc<RefCell<Fonts>>>() {
        return;
    }
    let fonts = cx.get_global::<Rc<RefCell<Fonts>>>().clone();
    fonts.borrow_mut().apply_glyph_rendering(glyph_rendering);
    cx.redraw_all();
}

/// How long a grown atlas waits for new glyphs before it goes back to its base size.
#[cfg(target_arch = "wasm32")]
const ATLAS_IDLE_SECS: f64 = 300.0;

/// How long after a window's last scale change its scale counts as still.
#[cfg(not(target_arch = "wasm32"))]
const SCALE_SETTLE_SECS: f64 = 0.2;

/// Whether a window's scale is moving (a scale slider, a pinch): changing again before it settled.
/// Strikes fitted to one exact size would each be drawn for a single frame then, so text draws
/// from images that serve every size, and gets its strikes back once the scale rests.
#[derive(Default)]
struct ScaleMotion {
    /// Each window's scale and when it last changed.
    #[cfg(not(target_arch = "wasm32"))]
    seen: Vec<(WindowId, f64, Option<f64>)>,
    #[cfg(not(target_arch = "wasm32"))]
    settle: Timer,
    moving: bool,
}

#[cfg(not(target_arch = "wasm32"))]
impl ScaleMotion {
    /// Takes the windows' scales as a draw finds them; true when a moving scale moved on.
    fn follow(&mut self, scales: impl Iterator<Item = (WindowId, f64)>, now: f64) -> bool {
        let mut moved = false;
        let mut kept = 0;
        for (window, scale) in scales {
            let changed = match self.seen.get(kept) {
                Some((id, old, changed)) if *id == window => {
                    if *old == scale { *changed } else {
                        moved |= changed.is_some_and(|at| now - at < SCALE_SETTLE_SECS);
                        Some(now)
                    }
                }
                _ => None,
            };
            if kept < self.seen.len() { self.seen[kept] = (window, scale, changed); } else { self.seen.push((window, scale, changed)); }
            kept += 1;
        }
        self.seen.truncate(kept);
        self.moving |= moved;
        moved
    }
}

#[derive(Default)]
struct LazyFontRequests {
    requested: FxHashSet<(FontFamilyId, LazyFontFamily)>,
}

impl LazyFontRequests {
    fn take_for_glyph_miss(
        &mut self,
        family_id: FontFamilyId,
        lazy_family: LazyFontFamily,
        text: &str,
    ) -> bool {
        text.chars().any(|ch| lazy_family.contains(ch))
            && self.requested.insert((family_id, lazy_family))
    }

    fn contains(&self, family_id: FontFamilyId, lazy_family: LazyFontFamily) -> bool {
        self.requested.contains(&(family_id, lazy_family))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FontsMemoryBytes {
    pub atlas_bytes: usize,
    pub layout_cache_bytes: usize,
}

pub struct Fonts {
    layouter: Layouter,
    lazy_font_requests: LazyFontRequests,
    pub(crate) system_fallback: SystemFallback,
    missing_font_paths: FxHashSet<String>,
    #[cfg(target_arch = "wasm32")]
    needs_prepare_atlases: bool,
    /// The glyph atlas. Under the HAL it is the host's texture, lent to this session.
    atlas_texture: Texture,
    #[cfg(not(target_arch = "wasm32"))]
    slug_curve_texture: Texture,
    /// Text glyphs keep their bands in the curve texture: a texel stands in for the shader's
    /// band texture.
    slug_band_texture: Texture,
    #[cfg(target_arch = "wasm32")]
    slug_atlas: SlugAtlas,
    /// Outside native coverage, outline glyphs at or above this size draw as Slug curves.
    slug_min_dpxs_per_em: f32,
    prefer_sdf_text: bool,
    scale_motion: ScaleMotion,
    glyph_rendering: GlyphRendering,
    default_outline_rasterization_mode: OutlineRasterizationMode,
    #[cfg(target_arch = "wasm32")]
    msdf_job_sender: Option<FromUISender<QueuedOutlineJob>>,
    #[cfg(target_arch = "wasm32")]
    msdf_result_receiver: ToUIReceiver<CompletedOutlineJob>,
    /// Upgrades the MSDF worker has sent (it raises the UI signal after each) and those
    /// applied at a draw: the signal hook redraws while sent > applied.
    #[cfg(target_arch = "wasm32")]
    msdf_sent: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    #[cfg(target_arch = "wasm32")]
    msdf_applied: usize,
    /// Glyph rasters sent to the MSDF worker and not applied yet.
    #[cfg(target_arch = "wasm32")]
    msdf_jobs_in_flight: usize,
    #[cfg(target_arch = "wasm32")]
    atlas_base_size: Size<usize>,
    #[cfg(target_arch = "wasm32")]
    atlas_shrink_timer: Timer,
    /// The `drawing_id` of the frame that fills an atlas we just emptied.
    #[cfg(target_arch = "wasm32")]
    atlas_refill_drawing: u64,
    /// Cleared once a refill fits.
    #[cfg(target_arch = "wasm32")]
    seen_atlas_overflow_hashes: FxHashSet<u64>,
    /// Fonts whose resource this process could not read (see
    /// [`Self::note_font_unavailable`]); their families render without them
    /// until the resource registry moves on (`unavailable_generation`).
    unavailable_fonts: FxHashSet<FontId>,
    /// The `Cx::script_resource_generation` the set was built under.
    unavailable_generation: u64,
}

impl Fonts {
    /// Under the HAL the atlases are the host's: textures lent to this session when it answers
    /// (`prepare_textures`), glyphs asked for as they are drawn.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn new(cx: &mut Cx, settings: layouter::Settings) -> Self {
        let layouter = Layouter::new(settings);
        if cx.prefers_sdf_text() {
            // These backends' text shader (`platform_text_override::sdf_only`) reads only the plain
            // field of a multi-channel glyph, so making one is work nobody sees.
            layouter.rasterizer().borrow_mut().set_outline_rasterization_mode(OutlineRasterizationMode::Sdf);
        }
        let default_outline_rasterization_mode = layouter.rasterizer().borrow().outline_rasterization_mode();
        let mut fonts = Self {
            layouter,
            lazy_font_requests: Default::default(),
            system_fallback: SystemFallback::new(cx.task_pool(), cx.font_set().prefers_system_fonts()),
            missing_font_paths: FxHashSet::default(),
            // Before AtlasInfo arrives, the unresolved slot is this transparent texel. The
            // lent host atlas reserves the same texel for the lifetime of its texture.
            atlas_texture: Texture::new_with_format(
                cx,
                TextureFormat::VecBGRAu8_32 {
                    width: 1,
                    height: 1,
                    data: Some(vec![0]),
                    updated: TextureUpdated::Full,
                },
            ),
            slug_curve_texture: Texture::new_with_format(cx, TextureFormat::Unknown),
            slug_band_texture: Texture::new_with_format(
                cx,
                TextureFormat::VecRGBAf32 { width: 1, height: 1, data: None, updated: TextureUpdated::Empty },
            ),
            // Backends advertising `info_flags::PREFER_SDF_TEXT` keep SDF atlas glyphs by default
            // while Slug-capable backends render Bezier curves directly.
            slug_min_dpxs_per_em: if cx.prefers_sdf_text() { f32::INFINITY } else { 0.0 },
            prefer_sdf_text: cx.prefers_sdf_text(),
            scale_motion: Default::default(),
            glyph_rendering: GlyphRendering::PlatformDefault,
            default_outline_rasterization_mode,
            unavailable_fonts: FxHashSet::default(),
            unavailable_generation: 0,
        };
        fonts.apply_configured_glyph_rendering(cx);
        fonts
    }

    #[cfg(target_arch = "wasm32")]
    pub fn new(cx: &mut Cx, settings: layouter::Settings) -> Self {
        let layouter = Layouter::new(settings);
        let atlas_size = layouter.rasterizer().borrow().color_atlas().size();
        let default_outline_rasterization_mode = layouter.rasterizer().borrow().outline_rasterization_mode();
        let msdf_result_receiver: ToUIReceiver<CompletedOutlineJob> = Default::default();
        let msdf_sent = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        #[cfg(not(target_feature = "atomics"))]
        let msdf_job_sender = None;
        #[cfg(target_feature = "atomics")]
        let msdf_job_sender = {
            let mut sender: FromUISender<QueuedOutlineJob> = Default::default();
            let worker_rx = sender.receiver().expect("MSDF worker receiver is taken exactly once");
            let worker_tx = msdf_result_receiver.sender();
            let worker_sent = msdf_sent.clone();
            let msdfer_settings = layouter.rasterizer().borrow().msdfer().settings();
            let sdfer_settings = layouter.rasterizer().borrow().sdfer().settings();
            match cx.spawn_worker(move || {
                let mut msdfer = Msdfer::new(msdfer_settings);
                let mut sdfer = Sdfer::new(sdfer_settings);
                while let Ok(job) = worker_rx.recv() {
                    let completed = render_outline_job(&mut msdfer, &mut sdfer, job);
                    // Count before the send so the UI signal sees the completed job.
                    worker_sent.fetch_add(1, std::sync::atomic::Ordering::Release);
                    if worker_tx.send(completed).is_err() { break; }
                }
            }) {
                Ok(task) => { task.detach(); Some(sender) }
                Err(_) => None,
            }
        };

        let mut fonts = Self {
            layouter,
            lazy_font_requests: Default::default(),
            system_fallback: SystemFallback::new(cx.task_pool(), cx.font_set().prefers_system_fonts()),
            missing_font_paths: FxHashSet::default(),
            needs_prepare_atlases: false,
            atlas_texture: Texture::new_with_format(
                cx,
                TextureFormat::VecBGRAu8_32 {
                    width: atlas_size.width,
                    height: atlas_size.height,
                    data: None,
                    updated: TextureUpdated::Empty,
                },
            ),
            slug_band_texture: Texture::new_with_format(
                cx,
                TextureFormat::VecRGBAf32 { width: 1, height: 1, data: None, updated: TextureUpdated::Empty },
            ),
            slug_atlas: SlugAtlas::new(cx),
            slug_min_dpxs_per_em: 0.0,
            prefer_sdf_text: false,
            scale_motion: Default::default(),
            glyph_rendering: GlyphRendering::PlatformDefault,
            default_outline_rasterization_mode,
            msdf_job_sender,
            msdf_result_receiver,
            msdf_sent,
            msdf_applied: 0,
            msdf_jobs_in_flight: 0,
            atlas_base_size: atlas_size,
            atlas_shrink_timer: Timer::empty(),
            atlas_refill_drawing: 0,
            seen_atlas_overflow_hashes: FxHashSet::default(),
            unavailable_fonts: FxHashSet::default(),
            unavailable_generation: 0,
        };
        fonts.apply_configured_glyph_rendering(cx);
        fonts
    }

    /// `set_glyph_rendering` can run before any text exists, so a new `Fonts` applies its choice here.
    fn apply_configured_glyph_rendering(&mut self, cx: &mut Cx) {
        let glyph_rendering = *cx.global::<GlyphRendering>();
        if glyph_rendering != GlyphRendering::PlatformDefault {
            self.apply_glyph_rendering(glyph_rendering);
        }
    }

    fn apply_glyph_rendering(&mut self, glyph_rendering: GlyphRendering) {
        let mut rasterizer = self.layouter.rasterizer().borrow_mut();
        let (slug_min_dpxs_per_em, outline_rasterization_mode) = match glyph_rendering {
            GlyphRendering::PlatformDefault => (
                if self.prefer_sdf_text { f32::INFINITY } else { 0.0 },
                self.default_outline_rasterization_mode,
            ),
            GlyphRendering::Slug => (0.0, OutlineRasterizationMode::Sdf),
            GlyphRendering::Atlas | GlyphRendering::Hybrid => (
                rasterizer.msdf_resolution().max_dpxs_per_em,
                OutlineRasterizationMode::Sdf,
            ),
        };
        rasterizer.set_outline_rasterization_mode(outline_rasterization_mode);
        self.slug_min_dpxs_per_em = slug_min_dpxs_per_em;
        self.glyph_rendering = glyph_rendering;
    }

    pub fn rasterizer(&self) -> &Rc<RefCell<Rasterizer>> {
        self.layouter.rasterizer()
    }

    pub fn outline_rasterization_mode(&self) -> OutlineRasterizationMode {
        self.layouter
            .rasterizer()
            .borrow()
            .outline_rasterization_mode()
    }

    pub fn set_outline_rasterization_mode(&mut self, mode: OutlineRasterizationMode) {
        self.layouter
            .rasterizer()
            .borrow_mut()
            .set_outline_rasterization_mode(mode);
    }

    pub fn grayscale_texture(&self) -> &Texture {
        &self.atlas_texture
    }

    pub fn color_texture(&self) -> &Texture {
        &self.atlas_texture
    }

    pub fn msdf_texture(&self) -> &Texture {
        &self.atlas_texture
    }

    pub fn slug_curve_texture(&self) -> &Texture {
        #[cfg(not(target_arch = "wasm32"))]
        return &self.slug_curve_texture;
        #[cfg(target_arch = "wasm32")]
        self.slug_atlas.curve_texture()
    }

    pub fn slug_band_texture(&self) -> &Texture {
        &self.slug_band_texture
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn coverage_size(&self, dpi: f64, dpxs_per_em: f32) -> Option<f32> {
        if self.scale_motion.moving || self.glyph_rendering != GlyphRendering::PlatformDefault || (dpi >= 2.0 && !self.prefer_sdf_text) {
            return None;
        }
        // Equivalent point sizes and font scales can differ by a few ulps.
        // Round only the strike key, well below a texel, before choosing a
        // renderer or fitting edges. Layout keeps the original advances.
        let size = (dpxs_per_em * 32768.0).round() / 32768.0;
        // Dense displays keep their continuous outlines, except for tiny atlas text.
        (makepad_font_core::raster::supports_native_coverage(size) && (dpi < 2.0 || size <= 20.0))
            .then_some(size)
    }

    pub fn should_use_slug_glyph(&self, dpxs_per_em: f32) -> bool {
        // Up to the smallest field every size shares one image; past it each size has its own.
        let shared = || self.layouter.rasterizer().borrow().msdf_resolution().min_dpxs_per_em;
        dpxs_per_em >= self.slug_min_dpxs_per_em || (self.scale_motion.moving && dpxs_per_em > shared())
    }

    /// Returns whether a glyph should come from an SDF the worker builds, drawing with Slug until then.
    pub fn should_use_hybrid_glyph(&self, dpxs_per_em: f32) -> bool {
        // On the web without threads there's no worker to wait for, so this draws like `Atlas`.
        #[cfg(target_arch = "wasm32")]
        if self.msdf_job_sender.is_none() {
            return false;
        }
        self.glyph_rendering == GlyphRendering::Hybrid && !self.should_use_slug_glyph(dpxs_per_em)
    }

    /// Selects the SDF/MSDF atlas for outline glyphs below `dpxs_per_em` (`f32::INFINITY`: the
    /// atlas at every size; `outline_rasterization_mode` picks SDF or MSDF). This threshold
    /// applies outside native coverage.
    pub fn set_slug_min_dpxs_per_em(&mut self, dpxs_per_em: f32) {
        self.slug_min_dpxs_per_em = dpxs_per_em.max(0.0);
    }

    pub fn slug_min_dpxs_per_em(&self) -> f32 {
        self.slug_min_dpxs_per_em
    }

    /// The slug curves of a glyph, from the host's curve texture. Asked for on the first look; until
    /// they arrive its usual rectangle draws the zero-curve slot (the text redraws on arrival).
    #[cfg(not(target_arch = "wasm32"))]
    pub fn get_or_cache_slug_glyph(
        &mut self,
        font: &Font,
        glyph_id: GlyphId,
    ) -> SlugGlyphCacheResult {
        use super::rasterizer::SlugLookup;
        let mut rasterizer = self.layouter.rasterizer().borrow_mut();
        match rasterizer.client_mut().slug(font, glyph_id) {
            SlugLookup::Ready(info) => SlugGlyphCacheResult::Ready(info),
            SlugLookup::Empty => SlugGlyphCacheResult::Unavailable,
        }
    }

    #[cfg(target_arch = "wasm32")]
    pub fn get_or_cache_slug_glyph(&mut self, font: &Font, glyph_id: GlyphId) -> SlugGlyphCacheResult {
        self.slug_atlas.get_or_cache_glyph(font, glyph_id)
    }

    /// Glyph requests this draw asked for and holds for its end (`prepare_textures`), when the
    /// host hears of them (`Cx::hal_count_queued_glyph_requests`).
    #[cfg(not(target_arch = "wasm32"))]
    pub fn queued_glyph_requests(&self) -> usize {
        self.layouter.rasterizer().try_borrow().map_or(0, |rasterizer| rasterizer.client().queued())
    }

    /// Glyph rasters queued for or running on the MSDF worker: text that
    /// draws with a fallback until they land (`Cx::pending_async_loads`).
    #[cfg(target_arch = "wasm32")]
    pub fn pending_glyph_rasters(&self) -> usize {
        let queued = self
            .layouter
            .rasterizer()
            .try_borrow()
            .map_or(0, |rasterizer| rasterizer.queued_outline_job_count());
        self.msdf_jobs_in_flight + queued
    }

    /// Under the HAL the host uploads the curves: nothing here waits for an upload.
    pub fn slug_cache_generation(&self) -> u64 {
        #[cfg(not(target_arch = "wasm32"))]
        return 0;
        #[cfg(target_arch = "wasm32")]
        self.slug_atlas.cache_generation()
    }

    pub fn slug_uploaded_generation(&self) -> u64 {
        #[cfg(not(target_arch = "wasm32"))]
        return 0;
        #[cfg(target_arch = "wasm32")]
        self.slug_atlas.uploaded_generation()
    }

    /// Uploads any newly appended SLUG curve/band data immediately so draw calls
    /// in the current frame can see glyphs cached during the draw loop.
    /// CPU bytes the text system holds: the glyph atlas pixels while the
    /// atlas (not its texture) owns them, and the laid-out text cache. Font
    /// file bytes are script resources and are counted by `Cx::memory_report`.
    pub fn memory_bytes(&self) -> FontsMemoryBytes {
        // under the HAL the atlas is the host's (its ledger counts it), not this session's
        #[cfg(not(target_arch = "wasm32"))]
        let atlas_bytes = 0;
        #[cfg(target_arch = "wasm32")]
        let atlas_bytes = self
            .layouter
            .rasterizer()
            .borrow()
            .color_atlas()
            .image()
            .as_pixels()
            .len()
            .saturating_mul(4);
        FontsMemoryBytes { atlas_bytes, layout_cache_bytes: self.layouter.cache_bytes() }
    }

    #[cfg(target_arch = "wasm32")]
    pub fn flush_slug_textures(&mut self, cx: &mut Cx) -> bool {
        self.slug_atlas.prepare_textures(cx)
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn flush_slug_textures(&mut self, _cx: &mut Cx) -> bool {
        false
    }

    pub fn is_font_family_known(&self, id: FontFamilyId) -> bool {
        self.layouter.is_font_family_known(id)
    }

    pub(crate) fn lazy_font_is_requested(
        &self,
        id: FontFamilyId,
        family: LazyFontFamily,
    ) -> bool {
        self.lazy_font_requests.contains(id, family)
    }

    pub(crate) fn take_lazy_font_request(
        &mut self,
        id: FontFamilyId,
        family: LazyFontFamily,
        text: &str,
    ) -> bool {
        let text = self.system_fallback.bundled_may_take(&mut self.layouter, id, text);
        let is_new_request = self.lazy_font_requests.take_for_glyph_miss(id, family, &text);
        if is_new_request {
            // The family expects this font from now on, so its fonts aren't all loaded anymore.
            self.layouter.font_family_generation += 1;
        }
        is_new_request
    }

    /// The OS fonts for the characters of `text` no face of the family
    /// covers ([`super::system_fallback`]); true when a face joined the
    /// families, so the text lays out again.
    pub fn request_system_fallback(&mut self, id: FontFamilyId, text: &str) -> bool {
        self.system_fallback.request(&mut self.layouter, id, text)
    }

    /// See [`SystemFallback::land`].
    pub(crate) fn land_system_fallbacks(&mut self) -> bool {
        self.system_fallback.land(&mut self.layouter)
    }

    /// See [`SystemFallback::request_emoji`].
    pub(crate) fn request_system_emoji<'a>(&mut self, id: FontFamilyId, text: &'a str) -> (Option<&'a str>, bool) {
        self.system_fallback.request_emoji(&mut self.layouter, id, text)
    }

    /// See [`SystemFallback::bundled_drew_unasked`].
    pub(crate) fn bundled_drew_unasked(&mut self, id: FontFamilyId, laidout: &LaidoutText) -> bool {
        self.system_fallback.bundled_drew_unasked(&mut self.layouter, id, laidout)
    }

    pub fn is_font_family_complete(
        &self,
        id: FontFamilyId,
        expected_member_count: usize,
    ) -> bool {
        self.layouter
            .loader
            .font_family_definitions
            .get(&id)
            .map(|def| {
                def.expected_member_count == expected_member_count
                    && def.font_ids.len() == expected_member_count
            })
            .unwrap_or(false)
    }

    /// Returns whether a family we laid out text with is still waiting for some of its fonts.
    ///
    /// That text changes once they arrive, which we only notice the next time the family is used.
    pub fn is_font_family_loading(&self, id: FontFamilyId) -> bool {
        self.layouter.loader.is_font_family_loading(id)
    }

    /// Records that `id`'s resource could not be read; true the first time,
    /// so the caller can say so once. The family drops the member instead
    /// of asking for it again every frame.
    pub fn note_font_unavailable(&mut self, id: FontId) -> bool {
        self.unavailable_fonts.insert(id)
    }

    /// A resource was registered or loaded since the unavailable set was
    /// built: forget it, so the missing members are asked for once more
    /// (a font file provisioned later, a resource registered again).
    pub fn sync_unavailable_fonts(&mut self, resource_generation: u64) {
        if self.unavailable_generation != resource_generation {
            self.unavailable_generation = resource_generation;
            self.unavailable_fonts.clear();
        }
    }

    pub fn is_font_unavailable(&self, id: FontId) -> bool {
        self.unavailable_fonts.contains(&id)
    }

    pub fn is_font_known(&self, id: FontId) -> bool {
        self.layouter.is_font_known(id)
    }

    /// The loaded font with this id (loading it from its definition when needed).
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn font(&mut self, id: FontId) -> Option<Rc<Font>> {
        self.layouter.is_font_known(id).then(|| self.layouter.loader.get_or_load_font(id).clone())
    }

    /// True the first time a resource path fails to load, so the error logs once.
    pub fn note_missing_font(&mut self, resource_path: &str) -> bool {
        self.missing_font_paths.insert(resource_path.to_string())
    }

    pub fn define_font_family(&mut self, id: FontFamilyId, definition: FontFamilyDefinition) {
        self.layouter.define_font_family(id, definition);
    }

    pub fn set_font_family_definition(
        &mut self,
        id: FontFamilyId,
        definition: FontFamilyDefinition,
    ) {
        self.layouter.set_font_family_definition(id, definition);
    }

    /// See [`Layouter::font_family_generation`].
    pub fn font_family_generation(&self) -> u64 {
        self.layouter.font_family_generation()
    }

    pub fn define_font(&mut self, id: FontId, definition: FontDefinition) {
        self.layouter.define_font(id, definition);
    }

    pub fn try_define_font(&mut self, id: FontId, definition: FontDefinition) -> bool {
        if self.is_font_known(id) {
            return false;
        }
        let Some(face) = FontFace::from_data_and_index(definition.data.clone(), definition.index) else {
            return false;
        };
        if !face.with_ttf_parser_face(|f| (16..=16384).contains(&f.units_per_em()) && f.number_of_glyphs() > 0) {
            return false;
        }
        self.layouter.define_font(id, definition);
        self.layouter.font_family_generation += 1;
        true
    }

    pub fn undefine_font(&mut self, id: FontId) -> bool {
        self.unavailable_fonts.remove(&id);
        self.layouter.undefine_font(id)
    }

    #[cfg(test)] pub(crate) fn layouter_mut(&mut self) -> &mut Layouter { &mut self.layouter }
    pub fn get_or_load_font_family(&mut self, id: FontFamilyId) -> Rc<FontFamily> {
        self.layouter.get_or_load_font_family(id)
    }

    pub fn get_or_layout(&mut self, params: impl LayoutParams) -> Rc<LaidoutText> {
        self.layouter.get_or_layout(params)
    }

    /// See [`layouter::Layouter::record_glyphs`].
    pub fn record_glyphs(&mut self, on: bool) {
        self.layouter.record_glyphs(on)
    }

    /// See [`layouter::Layouter::take_recorded_glyphs`].
    pub fn take_recorded_glyphs(&mut self) -> Vec<layouter::RecordedFont> {
        self.layouter.take_recorded_glyphs()
    }

    /// See [`layouter::Layouter::missing_glyphs`].
    pub fn missing_glyphs(&self) -> usize {
        self.layouter.missing_glyphs()
    }

    /// The end of a draw: the glyphs it asked for go to the host.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn prepare_textures(&mut self, cx: &mut Cx) -> bool {
        // Frame boundary for the layout cache's working-set protection.
        self.layouter.advance_cache_generation();
        let outbox = {
            let mut rasterizer = self.layouter.rasterizer().borrow_mut();
            let client = rasterizer.client_mut();
            if client.sweep_due() {
                // what the live draw lists show is in use, redrawn or not
                for list in cx.draw_lists.iter_live() {
                    for glyph in &list.glyph_uses {
                        client.retained(*glyph);
                    }
                }
            }
            client.end_frame();
            client.take_outbox()
        };
        // fonts first: a request for a font names it by the id it was opened under
        for open in &outbox.opens {
            cx.hal_font_open(open.local, open.index, &open.vars, open.source());
        }
        for (local, kind, glyphs) in &outbox.requests {
            cx.hal_glyph_request(*local, *kind, glyphs);
        }
        for (local, kind, glyphs) in &outbox.background_requests {
            cx.hal_glyph_request_background(*local, *kind, glyphs);
        }
        cx.hal_glyphs_pending(&outbox.pending);
        if outbox.awaited_without_list {
            cx.hal_redraw_all_on_glyph_answer();
        }
        if !outbox.releases.is_empty() {
            cx.hal_glyph_release(&outbox.releases);
        }
        if !outbox.touches.is_empty() {
            cx.hal_glyph_touch(&outbox.touches);
        }
        self.layouter.rasterizer().borrow_mut().client_mut().recycle(outbox);
        true
    }

    #[cfg(target_arch = "wasm32")]
    pub fn prepare_textures(&mut self, cx: &mut Cx) -> bool {
        assert!(!self.needs_prepare_atlases);
        // Frame boundary for the layout cache's working-set protection.
        self.layouter.advance_cache_generation();
        let overflow = std::mem::take(&mut self.layouter.rasterizer().borrow_mut().atlas_overflow_hash);
        let is_refill = cx.drawing_id() == self.atlas_refill_drawing;
        if is_refill && overflow == 0 {
            self.seen_atlas_overflow_hashes.clear();
        }
        // A refill already holds all it can of this frame's glyphs, so a reset wouldn't help it,
        // and it wouldn't help any later frame that misses the same glyphs either.
        if overflow != 0 && self.seen_atlas_overflow_hashes.insert(overflow) && !is_refill {
            self.layouter.rasterizer().borrow_mut().on_atlas_reset();
            self.atlas_refill_drawing = cx.drawing_id() + 1;
            return false;
        }
        // Same idea for the append-only slug glyph atlas: if it grew past its cap, clear it
        // here (before any upload below) and force a full redraw so every slug glyph rebuilds
        // into the fresh atlas. Returning false leaves the existing slug textures intact for
        // the current frame's GPU render.
        if self.slug_atlas.reset_if_needed() {
            return false;
        }
        let completed = self.apply_completed_outline_jobs() + self.dispatch_outline_jobs();
        if completed > 0 {
            cx.redraw_all();
        }
        let slug_changed = self.flush_slug_textures(cx);
        if slug_changed {
            cx.redraw_all();
        }
        self.prepare_atlas_texture(cx);
        self.needs_prepare_atlases = true;
        true
    }

    #[cfg(target_arch = "wasm32")]
    fn prepare_atlas_texture(&mut self, cx: &mut Cx) {
        let mut rasterizer = self.layouter.rasterizer().borrow_mut();
        let dirty_rect = rasterizer.color_atlas_mut().take_dirty_image().bounds();
        let size = rasterizer.color_atlas().size();
        let pixels = bgra_vec_into_u32(rasterizer.color_atlas_mut().take_pixels());
        // an atlas that grew goes up whole, into a texture of its new size
        let grew = match self.atlas_texture.get_format(cx) {
            TextureFormat::VecBGRAu8_32 { height, .. } if *height != size.height => {
                *height = size.height;
                true
            }
            _ => false,
        };
        self.atlas_texture.put_back_vec_u32(
            cx,
            pixels,
            (!grew).then(|| RectUsize::new(
                PointUsize::new(dirty_rect.origin.x, dirty_rect.origin.y),
                SizeUsize::new(dirty_rect.size.width, dirty_rect.size.height),
            )),
        );
        // A refill doesn't start the countdown, or a screen that needs the extra rows would
        // shrink and grow back forever. The next frame starts it instead.
        if size != self.atlas_base_size
            && cx.drawing_id() != self.atlas_refill_drawing
            && (!dirty_rect.is_empty() || self.atlas_shrink_timer.is_empty())
        {
            cx.stop_timer(self.atlas_shrink_timer);
            self.atlas_shrink_timer = cx.start_timeout(ATLAS_IDLE_SECS);
        }
    }

    /// Goes back to the base size, dropping the CPU pixels here and giving up the GPU texture.
    #[cfg(target_arch = "wasm32")]
    fn shrink_atlas(&mut self, cx: &mut Cx) {
        let size = self.atlas_base_size;
        let mut rasterizer = self.layouter.rasterizer().borrow_mut();
        if rasterizer.color_atlas().size() == size {
            return;
        }
        *rasterizer.color_atlas_mut() = ColorAtlas::new_zeroed(size);
        rasterizer.on_atlas_reset();
        let pixels = bgra_vec_into_u32(rasterizer.color_atlas_mut().take_pixels());
        self.atlas_texture.release(cx);
        self.atlas_texture.set_data_u32(cx, size.width, size.height, pixels);
        // the pixels are the texture's now, so the next draw takes them back
        self.needs_prepare_atlases = true;
        cx.stop_timer(self.atlas_shrink_timer);
        self.atlas_shrink_timer = Timer::empty();
        self.atlas_refill_drawing = cx.drawing_id() + 1;
    }

    /// A grown atlas goes back to its base size once it's been idle, or when the app goes to
    /// the background.
    #[cfg(target_arch = "wasm32")]
    pub(crate) fn handle_event(cx: &mut Cx, event: &Event) {
        if !matches!(event, Event::Background | Event::Timer(_)) {
            return;
        }
        let Some(fonts) = cx.get_global_ref::<Rc<RefCell<Fonts>>>().cloned() else { return };
        let Ok(mut fonts) = fonts.try_borrow_mut() else { return };
        match event {
            Event::Background => fonts.shrink_atlas(cx),
            Event::Timer(timer) if fonts.atlas_shrink_timer.is_timer(timer).is_some() => {
                fonts.shrink_atlas(cx);
                cx.redraw_all();
            }
            _ => {}
        }
    }

    /// Text gets the strikes of its exact size back once a moving scale rests.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn handle_event(cx: &mut Cx, event: &Event) {
        let Event::Timer(timer) = event else { return };
        let Some(fonts) = cx.get_global_ref::<Rc<RefCell<Fonts>>>().cloned() else { return };
        let Ok(mut fonts) = fonts.try_borrow_mut() else { return };
        if fonts.scale_motion.settle.is_timer(timer).is_some() {
            fonts.scale_motion.settle = Timer::empty();
            fonts.scale_motion.moving = false;
            cx.redraw_all();
        }
    }

    /// The start of a draw. Under the HAL: takes what the font service answered since the last one
    /// (the atlas textures lent to this session, the glyphs that arrived or were taken back).
    #[cfg(not(target_arch = "wasm32"))]
    pub fn prepare_atlases_if_needed(&mut self, cx: &mut Cx, _draw_event: &DrawEvent) {
        use crate::makepad_platform::{hal_font_wire as wire, HalFontEvent};
        let scales = cx.windows.id_iter().map(|id| (id, cx.windows[id].window_geom.dpi_factor));
        if self.scale_motion.follow(scales, Cx::monotonic_now()) {
            cx.stop_timer(self.scale_motion.settle);
            self.scale_motion.settle = cx.start_timeout(SCALE_SETTLE_SECS);
        }
        for event in cx.hal_take_font_events() {
            let mut rasterizer = self.layouter.rasterizer().borrow_mut();
            let client = rasterizer.client_mut();
            match event {
                HalFontEvent::Opened { font, status, len: _, hash: _, path } => {
                    if status != wire::font_status::OPENED {
                        crate::error!("the font service could not open a font ({}): {path}", if status == wire::font_status::MISSING { "missing" } else { "not a font" });
                    }
                    client.on_opened(font, status);
                }
                HalFontEvent::Atlas { kind, texture, height, generation, .. } => {
                    client.on_atlas(kind, generation, height);
                    if kind == wire::atlas::RASTER {
                        self.atlas_texture.set_hal_lent(cx, texture);
                    } else {
                        self.slug_curve_texture.set_hal_lent(cx, texture);
                    }
                }
                HalFontEvent::Ready { font, entries } => client.on_ready(font, &entries),
                HalFontEvent::Evicted { generation: _, slots, .. } => client.on_evicted(&slots),
            }
        }
        // A glyph keeps its texels until its entry is taken away, which bumps the epoch.
        let epoch = self.layouter.rasterizer().borrow().epoch();
        self.atlas_texture.set_content_epoch(cx, epoch);
        self.slug_curve_texture.set_content_epoch(cx, epoch);
    }

    #[cfg(target_arch = "wasm32")]
    pub fn prepare_atlases_if_needed(&mut self, cx: &mut Cx, draw_event: &DrawEvent) {
        if self.needs_prepare_atlases {
            self.prepare_atlas(cx);
            self.needs_prepare_atlases = false;
        }
        self.layouter.rasterizer().borrow_mut().refilling = cx.drawing_id() == self.atlas_refill_drawing;
        // a full redraw can use finished SDFs right away, any other draw leaves them for `prepare_textures`
        if draw_event.redraw_all {
            self.apply_completed_outline_jobs();
        }
    }

    #[cfg(target_arch = "wasm32")]
    fn prepare_atlas(&mut self, cx: &mut Cx) {
        let mut rasterizer = self.layouter.rasterizer().borrow_mut();
        let pixels = self.atlas_texture.take_vec_u32(cx);
        let pixels = u32_vec_into_bgra(pixels);
        rasterizer.color_atlas_mut().replace_pixels(pixels);
        // At most twice the base size, since each change uploads the whole atlas, and the wasm
        // heap, the upload's scratch and the texture each hold a copy of it.
        let max_bytes = cx.memory_budget() / 48;
        rasterizer.max_atlas_height = (max_bytes / (self.atlas_base_size.width * 4))
            .min(cx.gpu_info().max_texture_size)
            .min(2 * self.atlas_base_size.height)
            .max(self.atlas_base_size.height);
    }

    #[cfg(target_arch = "wasm32")]
    fn dispatch_outline_jobs(&mut self) -> usize {
        let jobs = {
            let mut rasterizer = self.layouter.rasterizer().borrow_mut();
            let mut jobs = rasterizer.take_queued_msdf_jobs();
            jobs.extend(rasterizer.take_queued_sdf_jobs());
            jobs
        };
        let mut fallback: Option<(Msdfer, Sdfer)> = None;
        let mut completed = 0;
        for job in jobs {
            let job = if let Some(sender) = &self.msdf_job_sender {
                match sender.send(job) {
                    Ok(()) => { self.msdf_jobs_in_flight += 1; continue; }
                    Err(error) => { self.msdf_job_sender = None; error.0 }
                }
            } else { job };
            // Without threads, finish the same raster work here. A failed worker
            // send returns ownership of the job, so it can use this path too.
            let (msdfer, sdfer) = fallback.get_or_insert_with(|| {
                let rasterizer = self.layouter.rasterizer().borrow();
                (Msdfer::new(rasterizer.msdfer().settings()), Sdfer::new(rasterizer.sdfer().settings()))
            });
            let result = render_outline_job(msdfer, sdfer, job);
            self.layouter.rasterizer().borrow_mut().apply_completed_outline_job(result);
            completed += 1;
        }
        completed
    }

    #[cfg(target_arch = "wasm32")]
    fn apply_completed_outline_jobs(&mut self) -> usize {
        let mut completed = 0usize;
        while let Ok(job) = self.msdf_result_receiver.try_recv() {
            self.layouter
                .rasterizer()
                .borrow_mut()
                .apply_completed_outline_job(job);
            completed += 1;
            self.msdf_jobs_in_flight = self.msdf_jobs_in_flight.saturating_sub(1);
        }
        self.msdf_applied += completed;
        completed
    }

    /// Glyph upgrades finished on the MSDF worker and not applied yet (they are applied at
    /// the next draw, which the signal hook requests).
    pub fn msdf_results_waiting(&self) -> bool {
        #[cfg(not(target_arch = "wasm32"))]
        return false;
        #[cfg(target_arch = "wasm32")]
        (self.msdf_sent.load(std::sync::atomic::Ordering::Acquire) > self.msdf_applied)
    }
}

#[cfg(target_arch = "wasm32")]
fn render_outline_job(msdfer: &mut Msdfer, sdfer: &mut Sdfer, job: QueuedOutlineJob) -> CompletedOutlineJob {
    if job.key.kind == GlyphImageKind::OutlineSdf {
        let sdf_image = render_sdf(sdfer, &job.outline, job.dpxs_per_em, job.key.size);
        return CompletedOutlineJob::Sdf(CompletedSdfJob { key: job.key, sdf_image, epoch: job.epoch });
    }
    let mut msdf = Image::<Bgra>::new(job.key.size);
    msdfer.outline_to_msdf(&job.outline, job.dpxs_per_em, &mut msdf.subimage_mut(super::geom::Rect::from(job.key.size)));
    CompletedOutlineJob::Msdf(CompletedMsdfJob { key: job.key, pixels: msdf.into_pixels(), epoch: job.epoch })
}

#[cfg(target_arch = "wasm32")]
fn bgra_vec_into_u32(vec: Vec<Bgra>) -> Vec<u32> {
    debug_assert_eq!(std::mem::size_of::<Bgra>(), std::mem::size_of::<u32>());
    debug_assert_eq!(std::mem::align_of::<Bgra>(), std::mem::align_of::<u32>());
    let mut vec = ManuallyDrop::new(vec);
    // SAFETY:
    // `Bgra` is `#[repr(transparent)]` over `u32`, so element layout matches exactly.
    // We preserve the same pointer/len/cap and only reinterpret the element type.
    unsafe { Vec::from_raw_parts(vec.as_mut_ptr().cast::<u32>(), vec.len(), vec.capacity()) }
}

#[cfg(target_arch = "wasm32")]
fn u32_vec_into_bgra(vec: Vec<u32>) -> Vec<Bgra> {
    debug_assert_eq!(std::mem::size_of::<Bgra>(), std::mem::size_of::<u32>());
    debug_assert_eq!(std::mem::align_of::<Bgra>(), std::mem::align_of::<u32>());
    let mut vec = ManuallyDrop::new(vec);
    // SAFETY:
    // `Bgra` is `#[repr(transparent)]` over `u32`, so element layout matches exactly.
    // We preserve the same pointer/len/cap and only reinterpret the element type.
    unsafe { Vec::from_raw_parts(vec.as_mut_ptr().cast::<Bgra>(), vec.len(), vec.capacity()) }
}

#[cfg(test)]
mod tests {
    use super::LazyFontRequests;
    use crate::{
        makepad_platform::LazyFontFamily,
        text::font_family::FontFamilyId,
    };

    #[test]
    fn glyph_miss_requests_each_lazy_family_once() {
        let family_id: FontFamilyId = 0xFA17_u64.into();
        let mut requests = LazyFontRequests::default();
        assert!(!requests.take_for_glyph_miss(
            family_id,
            LazyFontFamily::Cjk,
            "abc",
        ));
        assert!(requests.take_for_glyph_miss(
            family_id,
            LazyFontFamily::Cjk,
            "\u{4f60}",
        ));
        assert!(!requests.take_for_glyph_miss(
            family_id,
            LazyFontFamily::Cjk,
            "\u{597d}",
        ));
        assert!(requests.take_for_glyph_miss(
            family_id,
            LazyFontFamily::Emoji,
            "\u{1f600}",
        ));
        assert!(!requests.take_for_glyph_miss(
            family_id,
            LazyFontFamily::Emoji,
            "\u{1f680}",
        ));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn platform_default_glyph_threshold_follows_backend_sdf_preference() {
        use crate::makepad_platform::makepad_hal::{backend_id, info_flags, HalInfo};

        let mut slug_cx = crate::makepad_platform::Cx::new(Box::new(|_, _| {}));
        slug_cx.hal_attach_session(HalInfo {
            backend: backend_id::HEADLESS,
            flags: info_flags::SHADER_CONST_TABLE,
            ..Default::default()
        });
        assert!(!slug_cx.prefers_sdf_text());
        let slug_fonts = super::Fonts::new(&mut slug_cx, super::layouter::Settings::default());
        assert_eq!(slug_fonts.slug_min_dpxs_per_em, 0.0);
        assert_eq!(slug_fonts.outline_rasterization_mode(), super::OutlineRasterizationMode::Msdf);
        assert_eq!(slug_fonts.coverage_size(1.0, 32.0_f32.next_up()), Some(32.0));
        assert_eq!(slug_fonts.coverage_size(1.0, 32.001), None);
        assert_eq!(slug_fonts.coverage_size(2.0, 24.0), None);

        let mut sdf_cx = crate::makepad_platform::Cx::new(Box::new(|_, _| {}));
        sdf_cx.hal_attach_session(HalInfo {
            backend: backend_id::HEADLESS,
            flags: info_flags::PREFER_SDF_TEXT,
            ..Default::default()
        });
        assert!(sdf_cx.prefers_sdf_text());
        let mut sdf_fonts = super::Fonts::new(&mut sdf_cx, super::layouter::Settings::default());
        assert!(sdf_fonts.slug_min_dpxs_per_em.is_infinite());
        assert_eq!(sdf_fonts.outline_rasterization_mode(), super::OutlineRasterizationMode::Sdf);
        assert_eq!(sdf_fonts.coverage_size(1.25, 24.0), Some(24.0));
        assert_eq!(sdf_fonts.coverage_size(2.0, 20.0), Some(20.0));
        assert_eq!(sdf_fonts.coverage_size(2.0, 24.0), None);

        for mode in [super::GlyphRendering::Atlas, super::GlyphRendering::Hybrid] {
            sdf_fonts.apply_glyph_rendering(mode);
            assert_eq!(sdf_fonts.coverage_size(1.0, 16.0), None);
        }
        sdf_fonts.apply_glyph_rendering(super::GlyphRendering::Slug);
        assert_eq!(sdf_fonts.slug_min_dpxs_per_em, 0.0);
        assert_eq!(sdf_fonts.coverage_size(1.0, 16.0), None);
        sdf_fonts.apply_glyph_rendering(super::GlyphRendering::PlatformDefault);
        assert!(sdf_fonts.slug_min_dpxs_per_em.is_infinite());
        assert_eq!(sdf_fonts.outline_rasterization_mode(), super::OutlineRasterizationMode::Sdf);
        assert_eq!(sdf_fonts.coverage_size(1.0, 16.0), Some(16.0));
    }

    /// A scale dragged there and back between 1x and 3x draws every step from the same images: once
    /// it moves, one curve or shared field a glyph, and never another strike.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_moving_scale_asks_the_host_for_no_new_sizes() {
        use super::super::{font::{Font, FontId}, font_face::FontFace};
        use crate::makepad_platform::{hal_font_wire::kind, makepad_hal::{info_flags, HalInfo}, HostBuf, WindowId};
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../widgets/resources/IBMPlexSans-Text.ttf");
        for flags in [0, info_flags::PREFER_SDF_TEXT] {
            let mut cx = crate::makepad_platform::Cx::new(Box::new(|_, _| {}));
            cx.hal_attach_session(HalInfo { flags, ..Default::default() });
            let mut fonts = super::Fonts::new(&mut cx, super::layouter::Settings::default());
            let face = FontFace::from_data_and_index(HostBuf::from_file_mmap_or_read(&path).unwrap(), 0).unwrap();
            let font = Font::new(FontId::from(0xF0_u64), fonts.rasterizer().clone(), face, 0.0, 0.0);
            // The images one frame at `scale` asks the host for, as (kind, glyph, size).
            let draw = |fonts: &mut super::Fonts, scale: f64, now: f64| {
                fonts.scale_motion.follow([(WindowId(0, 1), scale)].into_iter(), now);
                for points in [9.0f32, 12.0, 13.5, 20.0] {
                    let px = points * 4.0 / 3.0 * scale as f32;
                    for glyph in [36, 44, 50] {
                        if let Some(size) = fonts.coverage_size(scale, px) {
                            fonts.rasterizer().borrow_mut().rasterize_coverage(&font, glyph, size);
                        } else if fonts.should_use_slug_glyph(px) {
                            fonts.get_or_cache_slug_glyph(&font, glyph);
                        } else {
                            fonts.rasterizer().borrow_mut().rasterize_glyph(&font, glyph, px);
                        }
                    }
                }
                let outbox = fonts.rasterizer().borrow_mut().client_mut().take_outbox();
                outbox.requests.into_iter().flat_map(|(_, kind, glyphs)| glyphs.into_iter().map(move |g| (kind, g.0))).collect::<Vec<_>>()
            };
            let strikes = draw(&mut fonts, 1.0, 0.0);
            assert_eq!(strikes.len(), 12, "a strike a glyph and size");
            assert!(strikes.iter().all(|(k, _)| *k == kind::COVERAGE));
            let mut asked = Vec::new();
            for step in 1..=400i32 {
                let scale = f64::from(300 - (step - 200).abs()) / 100.0;
                let news = draw(&mut fonts, scale, f64::from(step) / 60.0);
                assert_eq!(fonts.scale_motion.moving, step > 1, "one change is no motion");
                if step > 1 { asked.extend(news); }
            }
            asked.sort();
            let kinds: &[u32] = if flags == 0 { &[kind::SLUG] } else { &[kind::SDF, kind::SLUG] };
            let mut once: Vec<_> = kinds.iter().flat_map(|k| [36, 44, 50].map(|g| (*k, g))).collect();
            once.sort();
            assert_eq!(asked, once, "each glyph once for the whole drag");
            fonts.scale_motion.moving = false;
            assert_eq!(fonts.coverage_size(1.0, 16.0), Some(16.0), "at rest the strikes are back");
        }
    }
}
