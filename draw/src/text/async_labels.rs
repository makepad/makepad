//! Worker-owned label layout and raster preparation. The UI only admits immutable
//! runs and places their resident glyphs. Under the HAL, runs are admitted after layout and
//! resolve host atlas slots when drawn, retaining unresolved glyph rectangles. All channels are
//! bounded; UI sends and receives never block. A caller must request frames while `pending()` is true.
use super::{
    font::FontId,
    font_family::{FontDiagnostics, FontFamily, FontFamilyId},
    fonts::Fonts,
    geom::Point,
    layouter::{BorrowedLayoutParams, LayoutOptions, Layouter, Settings, Style},
    loader::{FontData, FontDefinition, FontFamilyDefinition},
    rasterizer::RasterizedGlyph,
};
#[cfg(target_arch = "wasm32")]
use super::rasterizer::PublishedGlyph;
use crate::makepad_platform::recording_buffer::RecordingBuffer;
use crate::{makepad_platform::*, Cx2d, DrawText};
use crate::makepad_platform::makepad_network::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::{cell::RefCell, collections::VecDeque, rc::{Rc, Weak}, sync::Arc};

use crate::makepad_platform::thread::ui_hang::hashing::{HashMap, HashSet};

pub(super) struct FontSnapshot {
    pub id: FontId,
    /// The UI's bytes, shared: a file-mapped face is never copied.
    pub data: FontData,
    pub index: u32,
    pub variations: Vec<(u32, f32)>,
    pub ascender_fudge: f32,
    pub descender_fudge: f32,
}
struct FamilySnapshot {
    id: FontFamilyId,
    font_ids: Vec<FontId>,
    fonts: Vec<FontSnapshot>,
    diagnostics: FontDiagnostics,
    /// How many of the last `font_ids` are lazy bundled faces ([`FontFamily::bundled_fonts`]).
    bundled: usize,
}
#[derive(Clone, Debug, PartialEq, Eq)]
struct Key {
    text: LabelText,
    family: FontFamilyId,
    size: u32,
    dpi: u32,
    scale: u32,
    spacing: u32,
}
impl std::hash::Hash for Key {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        // A label has only a few font/size variants. Bucket by its unique
        // text id; complete equality still distinguishes every metric variant.
        state.write_u64(self.text.id);
    }
}
/// The cache owns every interned string for its lifetime. Hashing a run key
/// therefore needs only this stable id, including when a resident table grows.
#[derive(Clone, Debug)]
struct LabelText {
    id: u64,
    value: Arc<str>,
}
impl PartialEq for LabelText {
    fn eq(&self, other: &Self) -> bool { self.id == other.id }
}
impl Eq for LabelText {}
impl std::hash::Hash for LabelText {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) { state.write_u64(self.id); }
}
impl std::ops::Deref for LabelText {
    type Target = str;
    fn deref(&self) -> &str { &self.value }
}
struct Request {
    key: Key,
    family: Option<FamilySnapshot>,
    /// [`Fonts::font_family_generation`] when the run was asked for.
    generation: u64,
    /// True when the family still awaited a pending member while shaping this run.
    pending_family: bool,
}
struct Glyph {
    origin: Point<f32>,
    size: f32,
    #[cfg(target_arch = "wasm32")]
    image: Arc<PublishedGlyph>,
    /// Under the HAL the worker publishes no pixels: the UI asks the host for the glyph.
    #[cfg(not(target_arch = "wasm32"))]
    font: FontId,
    #[cfg(not(target_arch = "wasm32"))]
    glyph: super::font::GlyphId,
    #[cfg(not(target_arch = "wasm32"))]
    dpxs: f32,
}
struct Publication {
    #[cfg(all(target_arch = "wasm32", test))]
    shaped_on: std::thread::ThreadId,
    width: f64,
    missing_glyphs: bool,
    /// A lazy bundled face the OS faces go before (a `System` font set) drew a glyph: the OS
    /// may have a face for it that was not asked for yet.
    used_bundled_fallback: bool,
    glyphs: Vec<Glyph>,
}
struct Resident {
    publication: Arc<Publication>,
    /// The request's [`Request::generation`]: the families the run was shaped with.
    generation: u64,
    /// Shaped while [`Fonts::is_font_family_loading`] was true, so an arriving member refreshes it.
    pending_family: bool,
    #[cfg(target_arch = "wasm32")]
    epoch: u64,
    glyphs: Vec<(Point<f32>, f32, RasterizedGlyph)>,
}
struct Worker {
    sender: SyncSender<Request>,
    receiver: Receiver<(Key, Resident)>,
}

#[derive(Default)]
struct InstanceStorage {
    free: Vec<LabelDrawStorage>,
    job: Option<crate::makepad_platform::thread::TaskHandle<Vec<LabelDrawStorage>>>,
    /// When to try the storage again, on `makepad_platform::monotonic_seconds`.
    retry_at: Option<f64>,
}

pub struct LabelDrawStorage {
    pub instances: RecordingBuffer,
    pub recording: DrawListRecordingStorage,
}

#[derive(Default)]
pub struct LabelCache {
    worker: Option<Worker>,
    texts: HashMap<Arc<str>, LabelText>,
    last_text: Option<LabelText>,
    families: HashMap<FontFamilyId, Weak<FontFamily>>,
    sent_fonts: HashSet<FontId>,
    waiting: HashSet<Key>,
    unsent: VecDeque<Request>,
    admitting: Option<(Key, Resident)>,
    ready: HashMap<Key, Resident>,
    instance_storage: [InstanceStorage; 32],
}

impl LabelCache {
    fn start(&mut self, cx: &mut Cx) {
        if self.worker.is_some() {
            return;
        }
        let (sender, input) = mpsc::sync_channel::<Request>(128);
        let (output, receiver) = mpsc::sync_channel(128);
        match cx.spawn_worker(move || {
            let mut layouter = Layouter::new(Settings::default());
            #[cfg(target_arch = "wasm32")]
            let mut glyphs = HashMap::default();
            while let Ok(request) = input.recv() {
                if let Some(family) = request.family {
                    for f in family.fonts {
                        if !layouter.is_font_known(f.id) {
                            layouter.define_font(
                                f.id,
                                FontDefinition {
                                    data: f.data,
                                    index: f.index,
                                    ascender_fudge_in_ems: f.ascender_fudge,
                                    descender_fudge_in_ems: f.descender_fudge,
                                    weight: None,
                                    variations: f.variations,
                                },
                            );
                        }
                    }
                    // Sent again when its faces change (a lazy or OS face arrived).
                    layouter.set_font_family_definition(
                        family.id,
                        FontFamilyDefinition {
                            expected_member_count: family.font_ids.len(),
                            font_ids: family.font_ids,
                            diagnostics: family.diagnostics,
                            after_system_fallbacks: family.bundled,
                        },
                    );
                }
                #[cfg(target_arch = "wasm32")]
                let result = prepare(&mut layouter, &mut glyphs, &request.key);
                #[cfg(not(target_arch = "wasm32"))]
                let result = prepare(&mut layouter, &request.key);
                // The UI imports into this worker-allocated capacity.
                let glyphs = Vec::with_capacity(result.glyphs.len());
                let run = Resident {
                    publication: Arc::new(result),
                    generation: request.generation,
                    pending_family: request.pending_family,
                    #[cfg(target_arch = "wasm32")]
                    epoch: u64::MAX,
                    glyphs,
                };
                if output.send((request.key, run)).is_err() {
                    break;
                }
            }
        }) {
            Ok(task) => {
                task.detach();
                self.worker = Some(Worker { sender, receiver });
            }
            Err(error) => crate::error!("label worker unavailable: {error}"),
        }
    }

    fn intern_text(&mut self, text: &str) -> LabelText {
        if let Some(last) = &self.last_text {
            if last.value.as_ref() == text {
                return last.clone();
            }
        }
        let value = if let Some(value) = self.texts.get(text) {
            value.clone()
        } else {
            let value = LabelText { id: self.texts.len() as u64, value: text.into() };
            self.texts.insert(value.value.clone(), value.clone());
            value
        };
        self.last_text = Some(value.clone());
        value
    }

    fn key(&mut self, draw: &DrawText, dpi: f64, text: &str) -> Key {
        Key {
            text: self.intern_text(text),
            family: draw.text_style.font_family_id(),
            size: draw.text_style.font_size.to_bits(),
            dpi: (dpi as f32).to_bits(),
            scale: draw.font_scale.to_bits(),
            spacing: draw.text_style.line_spacing.to_bits(),
        }
    }

    pub fn pending(&self) -> bool {
        !self.waiting.is_empty() || self.instance_storage.iter().any(|pool| pool.job.is_some())
    }

    pub fn storage_retry_at(&self) -> Option<f64> {
        self.instance_storage
            .iter()
            .filter_map(|pool| pool.retry_at)
            .reduce(f64::min)
    }
    fn poll_instance_storage(&mut self) {
        for pool in &mut self.instance_storage {
            if let Some(result) = pool.job.as_mut().and_then(|job| job.try_take()) {
                pool.job = None;
                match result {
                    Ok(free) => {
                        pool.retry_at=free.is_empty().then(||makepad_platform::monotonic_seconds()+1.0);
                        pool.free = free;
                    },
                    Err(error) => {
                        pool.retry_at=Some(makepad_platform::monotonic_seconds()+1.0);
                        crate::error!("label instance storage failed: {error:?}");
                    },
                }
            }
        }
    }

    /// Drain replies and bind glyph images within 0.5ms. A partially admitted
    /// run remains pending; drawing never pays its first-use raster cost. HAL runs need only
    /// their layout here: drawing resolves atlas slots without waiting for the host's pixels.
    pub fn pump(&mut self, cx: &mut Cx) -> bool {
        self.poll_instance_storage();
        let Some(worker) = self.worker.as_ref() else {
            return false;
        };
        let start = crate::makepad_platform::monotonic_seconds();
        let spent = || crate::makepad_platform::monotonic_seconds() - start;
        let mut changed = false;
        while let Some(request) = self.unsent.pop_front() {
            match worker.sender.try_send(request) {
                Ok(()) => {}
                Err(TrySendError::Full(request)) => {
                    self.unsent.push_front(request);
                    break;
                }
                Err(TrySendError::Disconnected(request)) => {
                    self.unsent.push_front(request);
                    crate::error!("label worker disconnected with pending labels");
                    break;
                }
            }
            if spent() >= 500e-6 {
                break;
            }
        }
        #[cfg(target_arch = "wasm32")]
        let fonts = cx
            .has_global::<Rc<RefCell<Fonts>>>()
            .then(|| cx.get_global::<Rc<RefCell<Fonts>>>().clone());
        #[cfg(not(target_arch = "wasm32"))]
        let _ = cx;
        while spent() < 500e-6 {
            if self.admitting.is_none() {
                let Ok(run) = worker.receiver.try_recv() else {
                    break;
                };
                self.admitting = Some(run);
            }
            #[cfg(target_arch = "wasm32")]
            if let Some(fonts) = &fonts {
                let (_, run) = self.admitting.as_mut().unwrap();
                let fonts = fonts.borrow();
                let mut rasterizer = fonts.rasterizer().borrow_mut();
                if run.epoch != rasterizer.epoch() {
                    run.epoch = rasterizer.epoch();
                    run.glyphs.clear();
                }
                while let Some(glyph) = run.publication.glyphs.get(run.glyphs.len()) {
                    if spent() >= 500e-6 {
                        return changed;
                    }
                    let Some(image) = rasterizer.import_glyph(&glyph.image) else {
                        return changed;
                    };
                    run.glyphs.push((glyph.origin, glyph.size, image));
                }
            }
            let (key, run) = self.admitting.take().unwrap();
            self.waiting.remove(&key);
            self.ready.insert(key, run);
            changed = true;
        }
        changed
    }

    pub fn measure(&mut self, cx: &mut Cx2d, draw: &DrawText, text: &str) -> Option<f64> {
        let key = self.key(draw, cx.current_dpi_factor(), text);
        #[cfg(target_arch = "wasm32")]
        {
            let fonts = cx.get_global::<Rc<RefCell<Fonts>>>().clone();
            let epoch = fonts.borrow().rasterizer().borrow().epoch();
            if self.ready.get(&key).is_some_and(|r| r.epoch != epoch) {
                if self.admitting.is_none() {
                    let run = self.ready.remove(&key).unwrap();
                    self.waiting.insert(key.clone());
                    self.admitting = Some((key.clone(), run));
                }
                return None;
            }
        }
        if let Some(run) = self.ready.get(&key) {
            let width = run.publication.width;
            self.refresh_missing_run(cx, draw, &key, text);
            return Some(width);
        }
        if !self.waiting.contains(&key) {
            self.request_run(cx, draw, key, text);
        }
        None
    }

    /// A ready run shaped with a glyph missing, or drawn in part by a lazy bundled face the OS
    /// goes before: asks the fonts for it, and once a face joined since the run was shaped
    /// (asked for here, by another text, or taken in by the signal hook), shapes it again with
    /// the family's new faces. The run shows until the new one lands.
    fn refresh_missing_run(&mut self, cx: &mut Cx, draw: &DrawText, key: &Key, text: &str) {
        let refresh = |run: &&Resident| {
            run.publication.missing_glyphs || run.publication.used_bundled_fallback || run.pending_family
        };
        let Some((shaped_with, missing, used_bundled, pending_family)) = self.ready.get(key)
            .filter(refresh)
            .map(|run| (run.generation, run.publication.missing_glyphs, run.publication.used_bundled_fallback, run.pending_family))
        else {
            return;
        };
        if self.waiting.contains(key) {
            return;
        }
        if pending_family {
            draw.text_style.ensure_fonts_loaded(cx);
        }
        let fonts = cx.get_global::<Rc<RefCell<Fonts>>>().clone();
        if (missing || used_bundled) && fonts.borrow().font_family_generation() == shaped_with {
            // The OS first under a `System` font set, the bundled lazy
            // faces first otherwise (as `DrawText::layout`).
            let system_first = cx.font_set().prefers_system_fonts();
            let index_wait = system_first && !fonts.borrow_mut().system_fallback.index_ready();
            let joined = system_first && fonts.borrow_mut().request_system_fallback(key.family, text);
            // A run with every glyph (a bundled face drew one) needs no lazy face.
            if missing && !joined && !index_wait {
                let mut lazy = false;
                for family in [LazyFontFamily::Cjk, LazyFontFamily::Emoji] {
                    lazy |= fonts
                        .borrow_mut()
                        .take_lazy_font_request(key.family, family, text);
                }
                if lazy {
                    draw.text_style.ensure_fonts_loaded(cx);
                }
                if !system_first {
                    fonts.borrow_mut().request_system_fallback(key.family, text);
                }
            }
        }
        // The worker shapes with the family it was sent: send it again with its new faces,
        // and this run with it (`pending` until it lands).
        if fonts.borrow().font_family_generation() != shaped_with {
            self.families.remove(&key.family);
            self.request_run(cx, draw, key.clone(), text);
        }
    }

    /// Sends the worker `key`'s run to shape, and its family when its faces changed.
    fn request_run(&mut self, cx: &mut Cx, draw: &DrawText, key: Key, text: &str) {
        // Bound the complete producer inventory, including queued replies.
        // Callers retry missing measurements on a later frame. A large scene
        // must not repeatedly grow/copy the UI request queue while drawing.
        if self.waiting.len() >= 256 {
            return;
        }
        self.start(cx);
        let (fonts, pending_emoji) = draw.text_style.font_family.ensure_fonts_for_text(cx, text);
        if pending_emoji {
            return;
        }
        let family = fonts.borrow_mut().get_or_load_font_family(key.family);
        let pending_family = fonts.borrow().is_font_family_loading(key.family);
        if family.fonts().is_empty() && pending_family {
            return;
        }
        let current = Rc::downgrade(&family);
        let family = if self.families.get(&key.family).is_some_and(|sent| sent.ptr_eq(&current)) {
            None
        } else {
            self.families.insert(key.family, current);
            Some(FamilySnapshot {
                id: key.family,
                font_ids: family.fonts().iter().map(|f| f.id()).collect(),
                fonts: family
                    .fonts()
                    .iter()
                    // Requests and their family definitions share one FIFO.
                    // Repeated fallback faces need no second snapshot.
                    .filter(|f| self.sent_fonts.insert(f.id()))
                    .map(|f| f.worker_definition())
                    .collect(),
                diagnostics: family.diagnostics().clone(),
                bundled: family.bundled_fonts().len(),
            })
        };
        let generation = fonts.borrow().font_family_generation();
        self.waiting.insert(key.clone());
        self.unsent.push_back(Request { key, family, generation, pending_family });
    }

    /// Place a ready run. A missing run is deferred, never synchronously shaped.
    pub fn draw(&mut self, cx: &mut Cx2d, draw: &mut DrawText, pos: Vec2d, text: &str) -> bool {
        self.draw_with_storage(cx, draw, pos, text, None)
    }

    pub fn draw_with_storage(
        &mut self,
        cx: &mut Cx2d,
        draw: &mut DrawText,
        pos: Vec2d,
        text: &str,
        storage: Option<&mut RecordingBuffer>,
    ) -> bool {
        let dpi = cx.current_dpi_factor();
        let key = self.key(draw, dpi, text);
        #[cfg(target_arch = "wasm32")]
        {
            let fonts = cx.get_global::<Rc<RefCell<Fonts>>>().clone();
            let epoch = fonts.borrow().rasterizer().borrow().epoch();
            if self.ready.get(&key).is_some_and(|run| run.epoch != epoch) {
                if self.admitting.is_none() {
                    let run = self.ready.remove(&key).unwrap();
                    self.waiting.insert(key.clone());
                    self.admitting = Some((key.clone(), run));
                }
                draw.draw_vars.area = Area::Empty;
                return false;
            }
        }
        self.refresh_missing_run(cx, draw, &key, text);
        let Some(run) = self.ready.get_mut(&key) else {
            self.measure(cx, draw, text);
            draw.draw_vars.area = Area::Empty;
            return false;
        };
        #[cfg(not(target_arch = "wasm32"))]
        {
            // Resolve every drawn glyph, including already-requested ones, so this draw reports
            // its pending keys and keeps used slots alive. Ready answers, MSDF upgrades and
            // evictions take effect immediately; none of them discard the worker's layout.
            let fonts = cx.get_global::<Rc<RefCell<Fonts>>>().clone();
            let mut fonts = fonts.borrow_mut();
            let rasterizer = fonts.rasterizer().clone();
            let mut rasterizer = rasterizer.borrow_mut();
            run.glyphs.clear();
            for glyph in &run.publication.glyphs {
                let Some(font) = fonts.font(glyph.font) else {
                    continue;
                };
                let image = match fonts.coverage_size(dpi, glyph.dpxs) {
                    Some(size) if !font.has_glyph_raster_image(glyph.glyph, glyph.dpxs) =>
                        rasterizer.rasterize_coverage(&font, glyph.glyph, size),
                    _ => rasterizer.rasterize_glyph(&font, glyph.glyph, glyph.dpxs),
                };
                let Some(image) = image else {
                    continue;
                };
                run.glyphs.push((
                    Point::new(
                        glyph.origin.x + pos.x as f32,
                        glyph.origin.y + pos.y as f32,
                    ),
                    glyph.size,
                    image,
                ));
            }
        }
        if run.glyphs.is_empty() {
            draw.draw_vars.area = Area::Empty;
            return true;
        }
        // Reuse the run storage for placement and restore its local coordinates.
        #[cfg(target_arch = "wasm32")]
        for glyph in &mut run.glyphs {
            glyph.0.x += pos.x as f32;
            glyph.0.y += pos.y as f32;
        }
        draw.draw_rasterized_glyphs_abs_with_storage(cx, &run.glyphs, draw.color, storage);
        #[cfg(target_arch = "wasm32")]
        for (glyph, local) in run.glyphs.iter_mut().zip(&run.publication.glyphs) {
            glyph.0 = local.origin;
        }
        true
    }
}

fn prepare(
    layouter: &mut Layouter,
    #[cfg(target_arch = "wasm32")] images: &mut HashMap<(FontId, u16, u32), Arc<PublishedGlyph>>,
    key: &Key,
) -> Publication {
    let scale = f32::from_bits(key.scale);
    let dpi = f32::from_bits(key.dpi);
    let laidout = layouter.get_or_layout(BorrowedLayoutParams {
        text: &key.text,
        style: Style {
            font_family_id: key.family,
            font_size_in_pts: f32::from_bits(key.size),
            color: None,
        },
        options: LayoutOptions {
            line_spacing_scale: f32::from_bits(key.spacing),
            ..Default::default()
        },
    });
    let family = layouter.get_or_load_font_family(key.family);
    let bundled = family.bundled_fonts();
    let mut result = Publication {
        #[cfg(all(target_arch = "wasm32", test))]
        shaped_on: std::thread::current().id(),
        width: (laidout.size_in_lpxs.width * scale) as f64,
        missing_glyphs: laidout.has_missing_glyph
            || (family.fonts().is_empty() && key.text.chars().any(|ch| !ch.is_whitespace() && !ch.is_control())),
        used_bundled_fallback: laidout.rows.iter().flat_map(|r| &r.glyphs).any(|g| bundled.iter().any(|f| f.id() == g.font.id())),
        glyphs: Vec::new(),
    };
    for row in &laidout.rows {
        for glyph in &row.glyphs {
            let size = glyph.font_size_in_lpxs * scale;
            #[cfg(not(target_arch = "wasm32"))]
            result.glyphs.push(Glyph {
                origin: Point::new(
                    (row.origin_in_lpxs.x + glyph.origin_in_lpxs.x + glyph.offset_in_lpxs()) * scale,
                    (row.origin_in_lpxs.y + glyph.origin_in_lpxs.y) * scale,
                ),
                size: glyph.font_size_in_lpxs,
                font: glyph.font.id(),
                glyph: glyph.id,
                dpxs: size * dpi,
            });
            #[cfg(target_arch = "wasm32")]
            let id = (glyph.font.id(), glyph.id, (size * dpi).to_bits());
            #[cfg(target_arch = "wasm32")]
            let image = if let Some(image) = images.get(&id) {
                image.clone()
            } else {
                let mut raster = glyph.rasterize(size * dpi);
                if raster.is_none() {
                    let mut rasterizer = layouter.rasterizer().borrow_mut();
                    if std::mem::take(&mut rasterizer.atlas_overflow_hash) != 0 {
                        rasterizer.on_atlas_reset();
                    }
                    drop(rasterizer);
                    raster = glyph.rasterize(size * dpi);
                }
                let Some(raster) = raster else {
                    continue;
                };
                let Some(image) = layouter.rasterizer().borrow().export_glyph(raster) else {
                    continue;
                };
                let image = Arc::new(image);
                images.insert(id, image.clone());
                image
            };
            #[cfg(target_arch = "wasm32")]
            result.glyphs.push(Glyph {
                origin: Point::new(
                    (row.origin_in_lpxs.x + glyph.origin_in_lpxs.x + glyph.offset_in_lpxs())
                        * scale,
                    (row.origin_in_lpxs.y + glyph.origin_in_lpxs.y) * scale,
                ),
                size: glyph.font_size_in_lpxs,
                image,
            });
        }
    }
    result
}

#[cfg(all(target_arch = "wasm32", test))]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn label_cache_worker_shapes_exact_runs_and_ui_only_places_publications() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let family = FontFamilyId::from(0x50414e01_u64);
        let font = FontId::from(0x50414e02_u64);
        let bytes = include_bytes!("../../../widgets/resources/IBMPlexSans-Text.ttf");
        let mut cache = LabelCache::default();
        let key = Key {
            text: cache.intern_text("office · café → libs/"),
            family,
            size: 7.5_f32.to_bits(),
            dpi: 2.0_f32.to_bits(),
            scale: 1.0_f32.to_bits(),
            spacing: 1.0_f32.to_bits(),
        };
        cache.start(&mut cx);
        cache.waiting.insert(key.clone());
        cache.unsent.push_back(Request {
            key: key.clone(),
            family: Some(FamilySnapshot {
                id: family,
                font_ids: vec![font],
                diagnostics: FontDiagnostics::default(),
                fonts: vec![FontSnapshot {
                    id: font,
                    data: HostBuf::from_vec(bytes.to_vec()),
                    index: 0,
                    variations: Vec::new(),
                    ascender_fudge: 0.03,
                    descender_fudge: -0.02,
                }],
                bundled: 0,
            }),
            generation: 0,
            pending_family: false,
        });
        let start = Instant::now();
        while cache.pending() && start.elapsed() < Duration::from_secs(10) {
            cache.pump(&mut cx);
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            !cache.pending(),
            "bounded channel must drain without worker signals"
        );
        let run = &cache.ready[&key].publication;
        assert_ne!(run.shaped_on, std::thread::current().id());
        let mut reference = Layouter::new(Settings::default());
        reference.define_font(
            font,
            FontDefinition {
                data: HostBuf::from_vec(bytes.to_vec()),
                index: 0,
                variations: Vec::new(),
                weight: None,
                ascender_fudge_in_ems: 0.03,
                descender_fudge_in_ems: -0.02,
            },
        );
        reference.define_font_family(
            family,
            FontFamilyDefinition {
                font_ids: vec![font],
                expected_member_count: 1,
                diagnostics: FontDiagnostics::default(),
                after_system_fallbacks: 0,
            },
        );
        let expected = prepare(&mut reference, &mut HashMap::default(), &key);
        assert_eq!(run.width, expected.width);
        assert_eq!(run.glyphs.len(), expected.glyphs.len());
        let mut ui_raster =
            super::super::rasterizer::Rasterizer::new(Settings::default().loader.rasterizer);
        for (a, b) in run.glyphs.iter().zip(&expected.glyphs) {
            assert_eq!(a.origin, b.origin);
            assert_eq!(a.size, b.size);
            let resident = ui_raster.import_glyph(&a.image).unwrap();
            let again = ui_raster.import_glyph(&a.image).unwrap();
            assert_eq!(resident.atlas_image_bounds, again.atlas_image_bounds);
        }
        // DPI and size are distinct publications; camera position is absent from the key.
        let mut next = key.clone();
        next.dpi = 1.0_f32.to_bits();
        assert!(!cache.ready.contains_key(&next));
        next = key.clone();
        next.size = 8.0_f32.to_bits();
        assert!(!cache.ready.contains_key(&next));
    }
}

#[cfg(all(not(target_arch = "wasm32"), test))]
mod native_tests {
    use super::*;
    use crate::cx_draw::CxDraw;
    use std::time::{Duration, Instant};

    fn pump_cache(cache: &mut LabelCache, cx: &mut Cx) {
        let start = Instant::now();
        while cache.pending() && start.elapsed() < Duration::from_secs(10) {
            cache.pump(cx);
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(!cache.pending(), "the run never landed");
    }

    fn bundled_def(file: &str) -> FontDefinition {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../widgets/resources").join(file);
        FontDefinition {
            data: HostBuf::from_file_mmap_or_read(path).expect("a bundled face"),
            index: 0, variations: Vec::new(), weight: None, ascender_fudge_in_ems: 0.0, descender_fudge_in_ems: 0.0,
        }
    }

    fn define_bundled(fonts: &Rc<RefCell<Fonts>>, id: u64, file: &str) -> FontId {
        let id = FontId::from(id);
        assert!(fonts.borrow_mut().try_define_font(id, bundled_def(file)));
        id
    }

    fn new_draw_text(cx: &mut Cx, system: bool) -> DrawText {
        if system { assert!(cx.set_font_set(FontSet::System)); }
        cx.with_vm(|vm| { crate::script_mod(vm); DrawText::script_new_with_default(vm) })
    }

    /// A run shaped with a glyph missing and only ever drawn (never measured) is shaped again
    /// once a face joins its family, and shows until the new run lands.
    #[test]
    fn a_drawn_missing_glyph_run_is_shaped_again_when_a_face_joins() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut draw_text = new_draw_text(&mut cx, false);
        let (parent, event) = (DrawPass::new(&mut cx), DrawEvent::default());
        let mut draw = CxDraw::new(&mut cx, &event);
        draw.begin_pass(&parent, Some(1.0));
        {
            let mut cx = Cx2d::new(&mut draw);
            let fonts = cx.get_global::<Rc<RefCell<Fonts>>>().clone();
            let mut cache = LabelCache::default();
            let text = "label";
            draw_text.text_style.ensure_fonts_loaded(&mut cx);
            let key = cache.key(&draw_text, cx.current_dpi_factor(), text);
            let shaped_with = fonts.borrow().font_family_generation();
            let stale = Arc::new(Publication { width: 7.0, missing_glyphs: true, used_bundled_fallback: false, glyphs: Vec::new() });
            cache.ready.insert(key.clone(), Resident { publication: stale.clone(), generation: shaped_with, pending_family: false, glyphs: Vec::new() });
            define_bundled(&fonts, 0x50414e03, "IBMPlexSans-Text.ttf");
            let generation = fonts.borrow().font_family_generation();
            assert_ne!(generation, shaped_with);
            for _ in 0..2 { cache.draw(&mut cx, &mut draw_text, dvec2(0.0, 0.0), text); }
            // Asked once, with the family's faces now; the stale run shows meanwhile.
            assert!(cache.waiting.contains(&key) && cache.unsent.len() == 1);
            let request = &cache.unsent[0];
            assert!(request.key == key && request.generation == generation && request.family.is_some());
            assert!(Arc::ptr_eq(&cache.ready[&key].publication, &stale));
            pump_cache(&mut cache, &mut cx);
            let run = &cache.ready[&key];
            assert!(run.generation == generation && !run.publication.missing_glyphs);
        }
        draw.end_pass(&parent);
    }

    /// Under a `System` font set a run a lazy bundled face drew in part (the face came in for
    /// another text) asks the OS for that glyph, as a run missing one does, and is shaped again
    /// with the OS face once it joins.
    #[test]
    fn a_run_a_bundled_face_drew_asks_the_os_first() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let draw_text = new_draw_text(&mut cx, true);
        CxDraw::lazy_construct_fonts(&mut cx);
        let fonts = cx.get_global::<Rc<RefCell<Fonts>>>().clone();
        // IBM Plex, then LXGW WenKai as the lazy bundled face the OS faces go before.
        let font_ids = vec![define_bundled(&fonts, 0x5052_0001, "IBMPlexSans-Text.ttf"), define_bundled(&fonts, 0x5052_0002, "LXGWWenKaiRegular.ttf")];
        let family = FontFamilyId::from(0x5052_0003_u64);
        fonts.borrow_mut().define_font_family(family, FontFamilyDefinition {
            font_ids, expected_member_count: 2, diagnostics: FontDiagnostics::default(), after_system_fallbacks: 1,
        });
        let mut cache = LabelCache::default();
        let text = "\u{4E2D}";
        let mut key = cache.key(&draw_text, 1.0, text);
        key.family = family;
        cache.request_run(&mut cx, &draw_text, key.clone(), text);
        pump_cache(&mut cache, &mut cx);
        let run = cache.ready[&key].publication.clone();
        assert!(run.used_bundled_fallback && !run.missing_glyphs);
        assert_eq!(fonts.borrow().system_fallback.in_flight(), 0);
        cache.refresh_missing_run(&mut cx, &draw_text, &key, text);
        assert!(fonts.borrow().system_fallback.in_flight() > 0, "the OS was not asked (or its index awaited)");
        let start = Instant::now();
        while fonts.borrow().system_fallback.in_flight() > 0 && start.elapsed() < Duration::from_secs(10) {
            fonts.borrow_mut().land_system_fallbacks();
            std::thread::sleep(Duration::from_millis(1));
        }
        // A Mac has its own Chinese face: the run is shaped again with it.
        if cfg!(target_vendor = "apple") {
            cache.refresh_missing_run(&mut cx, &draw_text, &key, text);
            assert!(cache.waiting.contains(&key), "the OS face joined, the run was not shaped again");
            pump_cache(&mut cache, &mut cx);
            assert!(!cache.ready[&key].publication.used_bundled_fallback);
        }
    }

    /// Under a `System` font set the lazy bundled emoji face a family holds alone stays behind
    /// the OS faces once `#⃣` loads it (no workers: the OS refuses at once), so the OS is still
    /// asked first for the next emoji, which Noto would draw too.
    #[test]
    fn a_bundled_emoji_face_a_family_holds_alone_stays_behind_the_os_faces() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        assert!(cx.set_font_set(FontSet::System));
        cx.use_closed_task_pool();
        let draw_text = cx.with_vm(|vm| {
            crate::makepad_platform::script::script_mod(vm);
            crate::script_mod(vm);
            let source = script! {
                use mod.draw.*
                use mod.text.*
                use mod.res.*
                DrawText{text_style: TextStyle{font_size: 12 font_family: FontFamily{
                    emoji := FontMember{res: crate_resource("self:../widgets/resources/NotoColorEmoji.ttf") lazy: 2}
                }}}
            };
            let value = vm.eval(source);
            DrawText::script_from_value(vm, value)
        });
        let keycap = draw_text.layout(&mut cx, 0.0, 0.0, None, false, Default::default(), "#\u{20E3}");
        let fonts = cx.get_global::<Rc<RefCell<Fonts>>>().clone();
        let id = draw_text.text_style.font_family_id();
        let family = fonts.borrow_mut().get_or_load_font_family(id);
        assert_eq!((family.fonts().len(), family.bundled_fonts().len(), family.is_bold()), (1, 1, false));
        let glyphs = &keycap.rows[0].glyphs;
        assert!(glyphs.len() == 1 && glyphs[0].id != 0 && glyphs[0].font.id() == family.fonts()[0].id(), "{glyphs:?}");
        let smile = "\u{1F600}";
        assert_eq!(fonts.borrow_mut().request_system_emoji(id, smile), (Some(smile), false));
    }

    /// A family whose first named face is still loading must not cache an empty blank run even
    /// when `😀` was already resolved by an earlier family; once its face arrives it shapes it.
    #[test]
    fn a_family_waiting_for_its_first_face_caches_no_blank_run_for_an_os_emoji() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let draw_text = new_draw_text(&mut cx, true);
        let (parent, event) = (DrawPass::new(&mut cx), DrawEvent::default());
        let mut draw = CxDraw::new(&mut cx, &event);
        draw.begin_pass(&parent, Some(1.0));
        {
            let mut cx = Cx2d::new(&mut draw);
            let fonts = cx.get_global::<Rc<RefCell<Fonts>>>().clone();
            let pending_family = FontFamilyId::from(0x5052_9000_u64);
            let (emoji_id, primary_id) = (FontId::from(0x5052_9001_u64), FontId::from(0x5052_9002_u64));
            {
                let mut f = fonts.borrow_mut();
                f.layouter_mut().add_system_fallback(emoji_id, bundled_def("NotoColorEmoji.ttf"), false);
                f.system_fallback.record_resolved_emoji_for_test("\u{1F600}");
                f.define_font_family(pending_family, FontFamilyDefinition {
                    font_ids: Vec::new(), expected_member_count: 1, diagnostics: Default::default(), after_system_fallbacks: 0,
                });
            }
            let mut cache = LabelCache::default();
            let text = "\u{1F600}";
            let mut key = cache.key(&draw_text, cx.current_dpi_factor(), text);
            key.family = pending_family;
            cache.request_run(&mut cx, &draw_text, key.clone(), text);
            assert!(cache.ready.get(&key).is_none() && !cache.waiting.contains(&key));
            {
                let mut f = fonts.borrow_mut();
                assert!(f.try_define_font(primary_id, bundled_def("IBMPlexSans-Text.ttf")));
                f.set_font_family_definition(pending_family, FontFamilyDefinition {
                    font_ids: vec![primary_id], expected_member_count: 1, diagnostics: Default::default(), after_system_fallbacks: 0,
                });
            }
            assert!(!fonts.borrow().is_font_family_loading(pending_family));
            cache.request_run(&mut cx, &draw_text, key.clone(), text);
            pump_cache(&mut cache, &mut cx);
            let pub_run = &cache.ready[&key].publication;
            assert!(!pub_run.glyphs.is_empty() && !pub_run.missing_glyphs);
        }
        draw.end_pass(&parent);
    }

    /// A cold CJK label on a lazy-only `System` family shapes empty with `missing_glyphs`, so an
    /// OS fallback landing later triggers a refresh; a partially loaded family refreshes once its
    /// preferred member arrives even when its fallback already covered every glyph.
    #[test]
    fn cold_cjk_and_partially_loaded_families_refresh_when_faces_arrive() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let draw_text = new_draw_text(&mut cx, true);
        CxDraw::lazy_construct_fonts(&mut cx);
        let fonts = cx.get_global::<Rc<RefCell<Fonts>>>().clone();
        let (cold_id, partial_id) = (FontFamilyId::from(0x5052_9100_u64), FontFamilyId::from(0x5052_9101_u64));
        let (plex, jetbrains, wenkai) = (
            define_bundled(&fonts, 0x5052_9102, "IBMPlexSans-Text.ttf"),
            define_bundled(&fonts, 0x5052_9103, "jetbrains_mono_variable.ttf"),
            FontId::from(0x5052_9104_u64),
        );
        fonts.borrow_mut().define_font_family(cold_id, FontFamilyDefinition {
            font_ids: Vec::new(), expected_member_count: 0, diagnostics: Default::default(), after_system_fallbacks: 0,
        });
        fonts.borrow_mut().define_font_family(partial_id, FontFamilyDefinition {
            font_ids: vec![plex], expected_member_count: 2, diagnostics: Default::default(), after_system_fallbacks: 0,
        });
        let mut cache = LabelCache::default();
        let mut cold_key = cache.key(&draw_text, 1.0, "\u{4E2D}");
        cold_key.family = cold_id;
        cache.request_run(&mut cx, &draw_text, cold_key.clone(), "\u{4E2D}");
        pump_cache(&mut cache, &mut cx);
        assert!(cache.ready[&cold_key].publication.missing_glyphs);
        fonts.borrow_mut().layouter_mut().add_system_fallback(wenkai, bundled_def("LXGWWenKaiRegular.ttf"), false);
        cache.refresh_missing_run(&mut cx, &draw_text, &cold_key, "\u{4E2D}");
        pump_cache(&mut cache, &mut cx);
        assert!(!cache.ready[&cold_key].publication.glyphs.is_empty() && !cache.ready[&cold_key].publication.missing_glyphs);

        let mut pkey = cache.key(&draw_text, 1.0, "iiii");
        pkey.family = partial_id;
        cache.request_run(&mut cx, &draw_text, pkey.clone(), "iiii");
        pump_cache(&mut cache, &mut cx);
        let fallback_w = cache.ready[&pkey].publication.width;
        assert!(cache.ready[&pkey].pending_family && !cache.ready[&pkey].publication.missing_glyphs);
        fonts.borrow_mut().set_font_family_definition(partial_id, FontFamilyDefinition {
            font_ids: vec![jetbrains, plex], expected_member_count: 2, diagnostics: Default::default(), after_system_fallbacks: 0,
        });
        cache.refresh_missing_run(&mut cx, &draw_text, &pkey, "iiii");
        pump_cache(&mut cache, &mut cx);
        assert!(!cache.ready[&pkey].pending_family && cache.ready[&pkey].publication.width != fallback_w);
    }
}
