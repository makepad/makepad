#![forbid(unsafe_code)]
//! Two-tier SVG rendering classification and Tier-2 cached software-raster texture pool.
//!
//! - `SvgRenderTier::GpuDirect`: crisp GPU vector rendering via `DrawWebSvg` (shapes, paths,
//!   transforms, `fill-rule`, dashed strokes, full f32 linear/radial gradients with spread/alpha/focal,
//!   `preserveAspectRatio`, `<use>`, `<style>`, `currentColor`, single-leaf opacity).
//! - `SvgRenderTier::RasterCached`: shared `makepad_svg::SvgDocument` rasterized once per
//!   `(handle, generation, px_size)` on the shared task pool into a
//!   cached GPU `Texture` and drawn via `DrawWebTexture` (exact pixel parity with WPT for
//!   `<filter>`, `<mask>`, `<pattern>`, `<clipPath>`, `<text>`/`<foreignObject>`, or overlapping
//!   group opacity).

use crate::image_store::{WebResourceStore, WebSvg, WebTexture};
use crate::wt;
use makepad_svg::document::{SvgDocument, SvgPaint, SvgSceneKind, SvgSceneNode};
use makepad_svg::resolve::{instantiate_use, SvgBudget};
use makepad_widgets::*;
use makepad_widgets::makepad_draw::text::{font::FontId, fonts::Fonts};
use makepad_widgets::makepad_platform::thread::{Class, TaskHandle};
use makepad_web_paint::{rasterize_surface, RgbaFramebuffer, SoftwareResources};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::rc::{Rc, Weak};
use std::sync::Arc;

const INLINE_SVG_HANDLE_BIT: u64 = 1 << 63;
const MAX_RASTER_SIDE: u32 = 4096;
/// The cache holds this much at most, whatever the hardware or the frame asks for.
const MAX_CACHED_TEXELS: u64 = 64 * 1024 * 1024;

/// Rendering tier chosen once when an SVG enters [`WebResourceStore`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SvgRenderTier {
    /// Crisp GPU vector rendering via `DrawWebSvg`.
    GpuDirect,
    /// Shared-IR software rasterization cached as a GPU `Texture` per `(handle, generation, px_size)`.
    RasterCached,
}

/// Classifies `doc` into [`SvgRenderTier::GpuDirect`] vs [`SvgRenderTier::RasterCached`] using
/// cycle-safe [`SvgBudget`] traversal.
pub fn classify_svg_tier(doc: &SvgDocument) -> SvgRenderTier {
    if doc.root_background.is_some() || !doc.root_filter.is_empty() {
        return SvgRenderTier::RasterCached;
    }
    let mut budget = SvgBudget::default();
    let basis = doc.viewbox.map_or_else(|| doc.logical_size(), |v| (v.width, v.height));
    let mut needs_raster = false;
    inspect_nodes(doc, &doc.nodes, basis, &mut budget, &mut needs_raster);
    if needs_raster || budget.is_exhausted() {
        SvgRenderTier::RasterCached
    } else {
        SvgRenderTier::GpuDirect
    }
}

fn is_pattern_paint(doc: &SvgDocument, paint: Option<&SvgPaint>) -> bool {
    matches!(paint, Some(SvgPaint::GradientRef(id)) if doc.defs.patterns.contains_key(id))
}

/// Inspects `nodes`, setting `*needs_raster = true` if any node requires Tier-2 rasterization.
/// Returns the count of visible leaf shapes rendered in this subtree (capped at 2) so we can
/// detect `<g opacity < 1>` / `<use opacity < 1>` with overlapping children accurately.
fn inspect_nodes(
    doc: &SvgDocument,
    nodes: &[SvgSceneNode],
    basis: (f32, f32),
    budget: &mut SvgBudget,
    needs_raster: &mut bool,
) -> usize {
    let mut leaves = 0usize;
    for node in nodes {
        if *needs_raster || !budget.enter_node() {
            return leaves;
        }
        if node.animation_end() > 0.0 {
            *needs_raster = true;
            return leaves;
        }
        if node.style.display_none || node.style.opacity <= 0.0 {
            continue;
        }
        let st = &node.style;
        if !st.filter_steps.is_empty()
            || !st.backdrop_filter_steps.is_empty()
            || st.mask.is_some()
            || st.clip_path.is_some()
            || st.marker_start.is_some()
            || st.marker_mid.is_some()
            || st.marker_end.is_some()
            || is_pattern_paint(doc, st.fill.as_ref())
            || is_pattern_paint(doc, st.stroke.as_ref())
        {
            *needs_raster = true;
            return leaves;
        }
        let sub_leaves = match &node.kind {
            SvgSceneKind::Text { .. } | SvgSceneKind::ForeignObject { .. } | SvgSceneKind::Image { .. } => {
                *needs_raster = true;
                return leaves;
            }
            SvgSceneKind::Group(children) => inspect_nodes(doc, children, basis, budget, needs_raster),
            SvgSceneKind::NestedSvg { overflow_x_visible, overflow_y_visible, children, viewbox, width, height, .. } => {
                if !overflow_x_visible || !overflow_y_visible {
                    *needs_raster = true;
                    return leaves;
                }
                let sub_basis = viewbox.map_or_else(
                    || (width.map_or(basis.0, |l| l.resolve(basis.0)), height.map_or(basis.1, |l| l.resolve(basis.1))),
                    |v| (v.width, v.height),
                );
                inspect_nodes(doc, children, sub_basis, budget, needs_raster)
            }
            SvgSceneKind::Use { href, .. } => {
                if href.is_empty() {
                    0
                } else if let Some(inst) = instantiate_use(doc, href, st, basis, budget) {
                    if budget.push_ref(href) {
                        let n = inspect_nodes(doc, &inst, basis, budget, needs_raster);
                        budget.pop_ref();
                        n
                    } else {
                        0
                    }
                } else {
                    0
                }
            }
            SvgSceneKind::Rect { .. }
            | SvgSceneKind::Circle { .. }
            | SvgSceneKind::Ellipse { .. }
            | SvgSceneKind::Line { .. }
            | SvgSceneKind::Polyline { .. }
            | SvgSceneKind::Polygon { .. }
            | SvgSceneKind::Path { .. } => usize::from(st.visible),
        };
        if st.opacity < 1.0 && sub_leaves > 1 {
            // Isolated group opacity with multiple shapes requires offscreen compositing.
            *needs_raster = true;
            return leaves;
        }
        leaves = (leaves + sub_leaves).min(2);
    }
    leaves
}

/// Software-rasterizes an SVG source string into `width × height` RGBA8 pixels (for favicons/chrome).
pub fn rasterize_svg_rgba(source: &str, width: u32, height: u32) -> Option<(u32, u32, Vec<u8>)> {
    let doc = makepad_svg::parse_svg_with(source, &makepad_svg::SvgParseOptions::web()).ok()?;
    let fb = makepad_web_paint::rasterize_svg_document(&std::sync::Arc::new(doc), width.clamp(1, 128), height.clamp(1, 128), false);
    Some((fb.width, fb.height, fb.rgba))
}

type RasterKey = (wt::SvgHandle, u64, (u32, u32));

fn texels((_, _, (w, h)): RasterKey) -> u64 { u64::from(w) * u64::from(h) }

/// Reserve the cost of the full texture on admission, including work in flight.
/// The ordered index gives exact LRU even when several draws share one frame.
struct RasterLru<T> {
    entries: HashMap<RasterKey, (T, u64)>,
    order: BTreeMap<u64, RasterKey>,
    clock: u64,
    used: u64,
    /// `clock` as the frame began: the entries used since are on screen.
    frame: u64,
}

impl<T> Default for RasterLru<T> {
    fn default() -> Self {
        Self { entries: HashMap::new(), order: BTreeMap::new(), clock: 0, used: 0, frame: 0 }
    }
}

impl<T> RasterLru<T> {
    /// Past `budget` the entries go that this frame has not used, past `max` any.
    fn get_or_insert(&mut self, key: RasterKey, budget: u64, max: u64, new: impl FnOnce() -> T) -> &mut T {
        self.clock += 1;
        if let Some((_, stamp)) = self.entries.get_mut(&key) {
            self.order.remove(stamp);
            *stamp = self.clock;
        } else {
            while self.used + texels(key) > budget {
                let Some((&stamp, &victim)) = self.order.first_key_value() else { break };
                if stamp > self.frame && self.used + texels(key) <= max { break; }
                self.order.remove(&stamp);
                self.used -= texels(victim);
                self.entries.remove(&victim);
            }
            self.used += texels(key);
            self.entries.insert(key, (new(), self.clock));
        }
        self.order.insert(self.clock, key);
        &mut self.entries.get_mut(&key).unwrap().0
    }

    fn retain(&mut self, mut keep: impl FnMut(RasterKey, &mut T) -> bool) {
        self.entries.retain(|&key, (entry, stamp)| {
            if keep(key, entry) { return true; }
            self.order.remove(stamp);
            self.used -= texels(key);
            false
        });
    }
}

/// Scene dependencies, collected only on admission. The store is borrowed
/// during next_frame, while the texture and font registries need a Cx at draw.
#[derive(Default)]
struct Dependencies {
    families: HashMap<String, Vec<FontId>>,
    images: HashMap<wt::ImageHandle, Option<WebTexture>>,
    animation_end: f32,
    animated_defs: bool,
}

impl Dependencies {
    fn image(&mut self, href: &str) {
        if let Some(id) = href.strip_prefix("makepad-image-handle:").and_then(|n| n.parse().ok()) {
            self.images.entry(wt::ImageHandle(id)).or_default();
        }
    }

    fn fonts(&mut self, names: &[String]) {
        if names.is_empty() {
            self.families.entry("sans-serif".into()).or_default();
        }
        for name in names { self.families.entry(name.clone()).or_default(); }
    }

    // Visit only referenced definitions, once per id. An unused animated
    // symbol must not keep a page repainting. Inline effects can refer to
    // another SVG's definitions in the HTML document.
    fn inspect(&mut self, doc: &SvgDocument, page: Option<&SvgDocument>) {
        use makepad_svg::filter::{PrimKind, SvgFilterStep};
        use makepad_svg::values::SvgClipSpec;
        enum Visit<'a> { Node(&'a SvgSceneNode), Id(&'a str) }
        let mut seen = HashSet::new();
        let mut stack: Vec<_> = doc.nodes.iter().map(|n| (doc, Visit::Node(n))).collect();
        for step in &doc.root_filter {
            if let SvgFilterStep::Url(id) = step { stack.push((doc, Visit::Id(id))); }
        }
        while let Some((source, visit)) = stack.pop() {
            let external = !std::ptr::eq(source, doc);
            let node = match visit {
                Visit::Id(id) => {
                    if !seen.insert((external, id)) { continue; }
                    let defs = &source.defs;
                    if let Some(filter) = defs.filter_defs.get(id) {
                        for p in &filter.prims {
                            if let PrimKind::Image { href, .. } = &p.kind {
                                if let Some(id) = href.strip_prefix('#') { stack.push((source, Visit::Id(id))); }
                                else { self.image(href); }
                            }
                        }
                    } else if let Some(sym) = defs.symbols.get(id) {
                        stack.extend(sym.scene_children.iter().map(|n| (source, Visit::Node(n))));
                    } else if let Some(mask) = defs.masks.get(id) {
                        stack.extend(mask.children.iter().map(|n| (source, Visit::Node(n))));
                    } else if let Some(clip) = defs.clip_paths.get(id) {
                        if let Some(id) = &clip.clip_path { stack.push((source, Visit::Id(id))); }
                        stack.extend(clip.children.iter().map(|n| (source, Visit::Node(n))));
                    } else if let Some(pat) = defs.patterns.get(id) {
                        if let Some(id) = &pat.href { stack.push((source, Visit::Id(id))); }
                        stack.extend(pat.children.iter().map(|n| (source, Visit::Node(n))));
                    } else if let Some(def) = defs.nodes_by_id.get(id) {
                        stack.push((source, Visit::Node(&def.scene)));
                    }
                    continue;
                }
                Visit::Node(node) => node,
            };
            let st = &node.style;
            if st.display_none { continue; }
            let end = node.animation_end();
            self.animation_end = self.animation_end.max(end);
            self.animated_defs |= external && end > 0.;
            let effect = page.unwrap_or(source);
            for step in &st.filter_steps {
                if let SvgFilterStep::Url(id) = step { stack.push((effect, Visit::Id(id))); }
            }
            if let Some(id) = st.mask.as_ref().and_then(|mask| mask.url_id.as_deref()) {
                stack.push((effect, Visit::Id(id)));
            }
            if let Some(SvgClipSpec::Url(id)) = &st.clip_path {
                stack.push((if effect.defs.clip_paths.contains_key(id) { effect } else { source }, Visit::Id(id)));
            }
            for paint in [&st.fill, &st.stroke] {
                if let Some(SvgPaint::GradientRef(id)) = paint { stack.push((source, Visit::Id(id))); }
            }
            for id in [&st.marker_start, &st.marker_mid, &st.marker_end].into_iter().flatten() {
                stack.push((source, Visit::Id(id)));
            }
            match &node.kind {
                SvgSceneKind::Group(children) | SvgSceneKind::NestedSvg { children, .. } => {
                    stack.extend(children.iter().map(|n| (source, Visit::Node(n))));
                }
                SvgSceneKind::Use { href, .. } => stack.push((source, Visit::Id(href))),
                SvgSceneKind::Text { spans, .. } => {
                    self.fonts(&node.style.font_families);
                    for span in spans { self.fonts(&span.style.font_families); }
                }
                SvgSceneKind::Image { href, .. } => self.image(href),
                _ => {}
            }
        }
    }

    fn resolve(&mut self, res: &WebResourceStore) -> bool {
        let mut changed = false;
        for (name, ids) in &mut self.families {
            let fonts = res.matching_fonts(&wt::FontSpec {
                families: wt::FontSpec::families_from_strs(&[name]), ..Default::default()
            });
            changed |= *ids != fonts;
            *ids = fonts;
        }
        for (&id, image) in &mut self.images {
            let current = res.image(id);
            changed |= image.as_ref().map(|t| t.generation) != current.map(|t| t.generation);
            *image = current.cloned();
        }
        changed
    }

    fn snapshot(&self, cx: &mut Cx, fonts: &mut Option<crate::WebFonts>) -> RasterAssets {
        let mut assets = RasterAssets::default();
        for (name, ids) in &self.families {
            let spec = wt::FontSpec { families: wt::FontSpec::families_from_strs(&[name]), ..Default::default() };
            let mut style = fonts.get_or_insert_with(|| crate::WebFonts::new(cx)).style_for(cx, &spec);
            style.font_family = style.font_family.with_prepended_fonts(ids);
            style.ensure_fonts_loaded(cx);
            let family = cx.get_global::<Rc<RefCell<Fonts>>>().borrow_mut().get_or_load_font_family(style.font_family_id());
            // SoftwareFonts tries the most recently registered face first.
            for face in family.fonts().iter().rev() {
                assets.faces.push((name.clone(), face.data().clone()));
            }
        }
        for (&id, image) in &self.images {
            let Some(image) = image else { continue };
            let pixels = match image.texture.get_format(cx) {
                TextureFormat::VecMipBGRAu8_32 { data: Some(data), .. } => data.clone(),
                TextureFormat::VecBGRAu8_32 { data: Some(data), .. } => HostBuf::from_vec(data.clone()),
                _ => continue,
            };
            assets.images.push((id, image.width, image.height, pixels));
        }
        assets
    }
}

#[derive(Default)]
struct RasterAssets {
    faces: Vec<(String, HostBuf)>,
    images: Vec<(wt::ImageHandle, u32, u32, HostBuf<u32>)>,
}

impl RasterAssets {
    fn resources(self) -> SoftwareResources {
        let mut res = SoftwareResources::default();
        for (index, (name, face)) in self.faces.into_iter().enumerate() {
            res.fonts.put(index as u64, &name, 400, 400, false, &[], face.as_slice());
        }
        for (id, width, height, pixels) in self.images {
            let Some(level) = pixels.as_slice().get(..width as usize * height as usize) else { continue };
            let mut rgba = Vec::with_capacity(level.len() * 4);
            for &p in level {
                let [a, r, g, b] = p.to_be_bytes();
                rgba.extend_from_slice(&[r, g, b, a]);
            }
            res.images.insert(id, RgbaFramebuffer { width, height, rgba });
        }
        res
    }
}

/// A worker owns every mutable raster buffer. Only the UI owns textures.
struct RasterJob {
    key: RasterKey,
    doc: Arc<SvgDocument>,
    defs: Option<Arc<SvgDocument>>,
    animated_defs: bool,
    sample: Option<f32>,
    assets: RasterAssets,
}

impl RasterJob {
    fn run(self) -> Vec<u32> {
        let (handle, _, (w, h)) = self.key;
        let mut res = self.assets.resources();
        let doc = match self.sample {
            Some(t) => Arc::new(self.doc.sampled_at(t)),
            None => self.doc,
        };
        res.put_svg_doc(handle, doc);
        if let Some(defs) = self.defs {
            let defs = match self.sample {
                Some(t) if self.animated_defs => Arc::new(defs.sampled_at(t)),
                _ => defs,
            };
            res.put_svg_doc(wt::SvgHandle::DOC_DEFS, defs);
        }
        let size = wt::Size::new(w as f32, h as f32);
        let rect = wt::Rect::new(0., 0., size.width, size.height);
        let list = wt::DisplayList {
            viewport: size, content_size: size, background: wt::Color::TRANSPARENT,
            items: vec![wt::DisplayItem::DrawSvg { rect, svg: handle }],
            ..Default::default()
        };
        let fb = rasterize_surface(&list, &res);
        fb.rgba.chunks_exact(4).map(|p| u32::from_be_bytes([p[3], p[0], p[1], p[2]])).collect()
    }
}

struct Upload {
    texture: Texture,
    size: (u32, u32),
    work: Work,
}

#[derive(Default)]
enum Work {
    #[default]
    Idle,
    Queued(Box<RasterJob>),
    Running(TaskHandle<Vec<u32>>),
}

impl Drop for Upload {
    fn drop(&mut self) {
        if let Work::Running(job) = &self.work { job.cancel(); }
    }
}

#[derive(Default)]
struct PendingUploads {
    queued: VecDeque<Weak<RefCell<Upload>>>,
    active: Vec<Weak<RefCell<Upload>>>,
}

impl PendingUploads {
    fn signal(cx: &mut Cx) {
        let mut jobs = std::mem::take(&mut cx.get_global::<Self>().active);
        let mut painted = false;
        jobs.retain(|weak| {
            let Some(slot) = weak.upgrade() else { return false };
            let mut upload = slot.borrow_mut();
            let Work::Running(handle) = &mut upload.work else { return false };
            let Some(result) = handle.try_take() else { return true };
            upload.work = Work::Idle;
            match result {
                Ok(data) => {
                    let (w, h) = upload.size;
                    upload.texture.set_data_u32(cx, w as usize, h as usize, data);
                    painted = true;
                }
                Err(error) => log!("SVG raster task failed: {error:?}"),
            }
            false
        });
        cx.get_global::<Self>().active = jobs;
        Self::dispatch(cx);
        if painted { cx.redraw_all(); }
    }

    // Keep at most one submitted job per general worker. Extra work lives
    // with its LRU entry, so eviction releases its snapshot immediately.
    fn dispatch(cx: &mut Cx) {
        let pool = cx.task_pool();
        let pending = cx.get_global::<Self>();
        while pending.active.len() < pool.worker_count() {
            let Some(weak) = pending.queued.pop_front() else { break };
            let Some(slot) = weak.upgrade() else { continue };
            let Work::Queued(job) = std::mem::take(&mut slot.borrow_mut().work) else { continue };
            match pool.submit_named(Class::Visible, "SVG raster", move || job.run()) {
                Ok(work) => {
                    slot.borrow_mut().work = Work::Running(work);
                    pending.active.push(weak);
                }
                Err(error) => log!("SVG raster queue unavailable: {error}"),
            }
        }
    }

    fn submit(cx: &mut Cx, slot: &Rc<RefCell<Upload>>, job: RasterJob, animate: bool) {
        if cx.task_pool().worker_count() == 0 {
            // Targets without worker threads still paint the document.
            let upload = slot.borrow();
            upload.texture.set_data_u32(cx, upload.size.0 as usize, upload.size.1 as usize, job.run());
            if animate { cx.redraw_all(); }
            return;
        }
        if !cx.has_global::<Self>() {
            cx.set_global(Self::default());
            cx.signal_hooks.push(Self::signal);
            cx.register_async_load_probe("svg", |cx| cx.get_global_ref::<Self>().map_or(0, |p| p.active.len() + p.queued.len()));
        }
        slot.borrow_mut().work = Work::Queued(Box::new(job));
        cx.get_global::<Self>().queued.push_back(Rc::downgrade(slot));
        Self::dispatch(cx);
    }
}

struct Entry {
    slot: Rc<RefCell<Upload>>,
    deps: Dependencies,
    dirty: bool,
    waiting: bool,
    font_gen: u64,
    finished: bool,
}

impl Entry {
    fn new(cx: &mut Cx, doc: &SvgDocument, page: Option<&SvgDocument>, size: (u32, u32), has_fonts: bool) -> Self {
        let texture = Texture::new_with_format(cx, TextureFormat::VecBGRAu8_32 {
            width: 1, height: 1, data: Some(vec![0]), updated: TextureUpdated::Full,
        });
        let mut deps = Dependencies::default();
        deps.inspect(doc, page);
        let waiting = !deps.images.is_empty() || has_fonts && !deps.families.is_empty();
        let slot = Rc::new(RefCell::new(Upload { texture, size, work: Work::Idle }));
        Self { slot, deps, waiting, font_gen: 0, dirty: true, finished: false }
    }
}

/// Each document generation shares a timeline across its requested sizes.
#[derive(Default)]
pub(crate) struct SvgRasterCache {
    lru: RasterLru<Entry>,
    started: HashMap<(wt::SvgHandle, u64), f64>,
    fonts: Option<crate::WebFonts>,
    has_fonts: bool,
    defs: Option<(u64, Arc<SvgDocument>)>,
    picture_gen: u64,
    resolving: bool,
}

impl SvgRasterCache {
    pub(crate) fn next_frame(&mut self, res: &WebResourceStore) {
        self.lru.frame = self.lru.clock;
        if self.picture_gen == res.picture_gen && !self.resolving { return; }
        self.picture_gen = res.picture_gen;
        self.resolving = false;
        self.has_fonts = res.has_fonts();
        let defs = res.svg(wt::SvgHandle::DOC_DEFS);
        let defs_changed = self.defs.as_ref().map(|d| d.0) != defs.map(|d| d.generation);
        self.defs = defs.map(|d| (d.generation, d.doc.clone()));
        let current = |h, g| res.svg(h).is_some_and(|s| s.generation == g);
        self.started.retain(|&(h, g), _| current(h, g));
        self.lru.retain(|(h, g, _), entry| {
            let Some(source) = res.svg(h).filter(|s| s.generation == g) else { return false };
            if defs_changed && h.0 & INLINE_SVG_HANDLE_BIT != 0 {
                entry.deps = Dependencies::default();
                entry.deps.inspect(&source.doc, defs.map(|d| d.doc.as_ref()));
                entry.dirty = true;
            }
            entry.dirty |= entry.deps.resolve(res);
            entry.waiting = false;
            true
        });
    }

    pub(crate) fn remove_svg(&mut self, handle: wt::SvgHandle) {
        self.lru.retain(|(h, _, _), _| h != handle);
        self.started.retain(|&(h, _), _| h != handle);
    }

    pub(crate) fn clear(&mut self) { *self = Self::default(); }

    pub(crate) fn len(&self) -> usize { self.lru.entries.len() }

    pub(crate) fn get_or_rasterize(
        &mut self,
        cx: &mut Cx,
        handle: wt::SvgHandle,
        source: &WebSvg,
        requested: (u32, u32),
        max_texels: u64,
    ) -> Option<(Texture, (u32, u32))> {
        let mut pw = requested.0.clamp(1, MAX_RASTER_SIDE);
        let mut ph = requested.1.clamp(1, MAX_RASTER_SIDE);
        let budget = max_texels.clamp(1, MAX_CACHED_TEXELS);
        let area = u64::from(pw) * u64::from(ph);
        if area > budget {
            let scale = (budget as f64 / area as f64).sqrt();
            pw = (f64::from(pw) * scale).floor().clamp(1.0, budget as f64) as u32;
            ph = (f64::from(ph) * scale).floor().clamp(1.0, (budget / u64::from(pw)).max(1) as f64) as u32;
        }
        let px = (pw, ph);
        let key = (handle, source.generation, px);
        let defs = self.defs.as_ref().filter(|_| handle.0 & INLINE_SVG_HANDLE_BIT != 0).map(|d| &d.1);
        // A raster is a texture of four bytes a texel.
        let keep = (cx.hardware_budgets().texture_cache_bytes as u64 / 4).min(MAX_CACHED_TEXELS);
        let entry = self.lru.get_or_insert(key, keep, MAX_CACHED_TEXELS, || {
            Entry::new(cx, &source.doc, defs.map(Arc::as_ref), px, self.has_fonts)
        });
        if entry.waiting {
            // The painter supplies the store only at frame start. Ask for the
            // next frame once to resolve newly discovered resource handles.
            if !self.resolving { cx.redraw_all(); }
            self.resolving = true;
        } else if matches!(entry.slot.borrow().work, Work::Idle) {
            if !entry.deps.families.is_empty() {
                entry.dirty |= entry.font_gen != crate::WebFonts::generation(cx);
            }
            if entry.dirty || !entry.finished {
                let sample = (entry.deps.animation_end > 0.).then(|| {
                    let now = Cx::time_now();
                    let start = self.started.entry((handle, source.generation)).or_insert(now);
                    (now - *start).max(0.) as f32
                });
                let assets = entry.deps.snapshot(cx, &mut self.fonts);
                let job = RasterJob {
                    key, doc: source.doc.clone(), defs: defs.cloned(), animated_defs: entry.deps.animated_defs, sample, assets,
                };
                entry.finished = sample.is_none_or(|t| t >= entry.deps.animation_end);
                entry.dirty = false;
                entry.font_gen = crate::WebFonts::generation(cx);
                PendingUploads::submit(cx, &entry.slot, job, !entry.finished);
            }
        }
        let texture = entry.slot.borrow().texture.clone();
        Some((texture, px))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raster_lru_charges_texels_and_evicts_in_exact_draw_order() {
        let mut lru = RasterLru::default();
        let key = |n, side| (wt::SvgHandle(n), 1, (side, side));
        for n in 0..100 { lru.get_or_insert(key(n, 1), 100, 100, || ()); }
        assert_eq!((lru.entries.len(), lru.used), (100, 100));
        lru.get_or_insert(key(0, 1), 100, 100, || panic!("hit must not allocate"));
        lru.get_or_insert(key(100, 9), 100, 100, || ());
        assert_eq!((lru.entries.len(), lru.used), (20, 100));
        assert!(lru.entries.contains_key(&key(0, 1)));
        assert!((1..=81).all(|n| !lru.entries.contains_key(&key(n, 1))));
        lru.retain(|(h, _, _), _| h.0 != 100);
        assert_eq!((lru.entries.len(), lru.order.len(), lru.used), (19, 19, 19));
    }

    #[test]
    fn a_small_raster_budget_never_evicts_what_the_frame_draws() {
        let mut lru = RasterLru::default();
        let key = |n| (wt::SvgHandle(n), 1, (10, 10));
        let mut frame = |pictures: std::ops::Range<u64>| {
            lru.frame = lru.clock;
            let mut drawn = 0;
            for n in pictures { lru.get_or_insert(key(n), 300, 1000, || drawn += 1); }
            (drawn, lru.entries.len(), lru.used)
        };
        assert_eq!(frame(0..8), (8, 8, 800), "a frame over the budget keeps all it shows");
        assert_eq!(frame(0..8), (0, 8, 800), "and the next draws none of them again");
        assert_eq!(frame(8..10), (2, 3, 300), "scrolled away, they make room");
        assert_eq!(frame(10..22), (12, 10, 1000), "up to the most the cache ever holds");
    }

    #[test]
    fn dependencies_follow_use_cycles_and_page_effects_but_skip_unused_animations() {
        let doc = crate::image_store::parse_svg_document(r##"<svg><defs>
            <g id="a"><use href="#b"/></g>
            <g id="b"><use href="#a"/><image href="makepad-image-handle:2" width="1" height="1"/></g>
            <symbol id="unused"><rect width="1" height="1">
                <animate attributeName="x" from="0" to="1" dur="1s" repeatCount="indefinite"/>
            </rect></symbol>
        </defs><use href="#a" filter="url(#effect)"/></svg>"##).unwrap();
        let page = crate::image_store::parse_svg_document(r##"<svg><defs>
            <filter id="effect"><feImage href="makepad-image-handle:4"/></filter>
            <filter id="unused"><feImage href="makepad-image-handle:5"/></filter>
        </defs></svg>"##).unwrap();
        let mut deps = Dependencies::default();
        deps.inspect(&doc, Some(&page));
        assert_eq!(deps.animation_end, 0.);
        assert_eq!(deps.images.len(), 2);
        for id in [2, 4] { assert!(deps.images.contains_key(&wt::ImageHandle(id))); }
    }

    #[test]
    fn raster_snapshot_resolves_uploaded_web_font_and_picture() {
        use makepad_widgets::test_cx::{checkout_test_cx, on_test_cx};
        on_test_cx(|| {
            let mut cx = checkout_test_cx(|vm| {
                makepad_widgets::script_mod(vm);
                crate::script_mod(vm);
            });
            let mut store = WebResourceStore::new();
            let bytes = std::fs::read(std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../../widgets/sheets/resources/Anton-Regular.ttf")).unwrap();
            store.put_font(&mut cx, 1, "PageFace", 400, 400, false, vec![], &bytes).unwrap();
            store.put_image_rgba(&mut cx, wt::ImageHandle(3), 1, 1, &[19, 40, 60, 255]).unwrap();
            let doc = Arc::new(crate::image_store::parse_svg_document(r#"<svg width="64" height="32">
                <text x="1" y="24" font-size="24" font-family="PageFace">W</text>
                <image x="60" width="4" height="4" href="makepad-image-handle:3"/>
            </svg>"#).unwrap());
            let mut deps = Dependencies::default();
            deps.inspect(&doc, None);
            assert!(deps.resolve(&store));
            let assets = deps.snapshot(&mut cx, &mut None);
            assert!(assets.faces.iter().any(|(_, face)| face.as_slice() == bytes.as_slice()));
            let run = |assets| RasterJob {
                key: (wt::SvgHandle(1), 1, (64, 32)), doc: doc.clone(), defs: None,
                animated_defs: false, sample: None, assets,
            }.run();
            let pixels = run(assets);
            assert_eq!(pixels[62], 0xff13283c);
            let fallback = run(RasterAssets::default());
            assert!(pixels[256..].iter().any(|&p| p != 0));
            assert!(pixels[256..] != fallback[256..], "expected the uploaded face's outlines");
        });
    }

    #[test]
    fn raster_job_uses_image_pixels_and_samples_the_document_clock() {
        let source = r#"<svg width="4" height="2">
            <image href="makepad-image-handle:9" width="2" height="2">
                <animate attributeName="x" from="0" to="4" dur="2s"/>
            </image></svg>"#;
        let doc = Arc::new(crate::image_store::parse_svg_document(source).unwrap());
        assert_eq!(classify_svg_tier(&doc), SvgRenderTier::RasterCached);
        let mut deps = Dependencies::default();
        deps.inspect(&doc, None);
        assert_eq!(deps.animation_end, 2.);
        assert!(deps.images.contains_key(&wt::ImageHandle(9)));
        let pixels = |time| RasterJob {
            key: (wt::SvgHandle(1), 1, (4, 2)), doc: doc.clone(), defs: None, animated_defs: false, sample: Some(time),
            assets: RasterAssets { faces: Vec::new(), images: vec![(wt::ImageHandle(9), 1, 1, HostBuf::from_vec(vec![0xffaabbcc]))] },
        }.run();
        assert_eq!(&pixels(0.)[..4], &[0xffaabbcc, 0xffaabbcc, 0, 0]);
        assert_eq!(&pixels(1.)[..4], &[0, 0, 0xffaabbcc, 0xffaabbcc]);
    }
}
