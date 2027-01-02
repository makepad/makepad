//! The rasterising workers of the font service: a few long-lived threads that take glyph jobs
//! from a queue and return pixels (or curves) through a mailbox. They never touch the HAL's
//! state; the service applies what they return. A worker keeps the fonts it was given as its
//! own `Font` objects (they are not `Send`), built from the host's bytes on first use.

use makepad_font_core::{
    font::{Font, FontId, GlyphId},
    font_atlas::{GlyphImageKey, GlyphImageKind},
    font_face::FontFace,
    geom::{Point, Rect, Size},
    glyph_outline::GlyphOutline,
    image::{Bgra, Image},
    msdfer::Msdfer,
    raster::{plan_color, plan_outline_msdf, plan_outline_raster, render_msdf, OutlineRasterizationMode, Settings},
    sdfer::Sdfer,
    slug::{slug_curves, SlugCurves},
    MappedBytes, HostBuf,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, RwLock};
use std::time::Instant;

/// A font the host opened: its bytes (one mapping or one heap copy per process, shared by every
/// session and every worker) and how to read them.
pub struct HostFont {
    pub id: u32,
    pub data: HostBuf,
    pub index: u32,
    pub vars: Vec<(u32, f32)>,
}

/// What a request is, for the whole HAL: the same request from two sessions is one job.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ReqKey {
    pub font: u32,
    pub glyph: u16,
    pub dpxs_bits: u32,
    pub kind: u32,
}

/// Distance fields can share a rounded image size. Native coverage is scale-specific.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RasterKey {
    pub image: GlyphImageKey,
    coverage_dpxs: Option<u32>,
}

impl RasterKey {
    pub fn atlas_kind(&self) -> u32 {
        use super::wire::glyph;
        match self.image.kind {
            GlyphImageKind::OutlineSdf if self.coverage_dpxs.is_some() => glyph::COVERAGE,
            GlyphImageKind::OutlineSdf => glyph::GRAY,
            GlyphImageKind::OutlineMsdf => glyph::MSDF,
            GlyphImageKind::Color => glyph::COLOR,
        }
    }
}

/// What names a font for the whole HAL: its file (or its content), its face and its variations.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct HostKey {
    pub source: String,
    pub index: u32,
    pub vars: Vec<(u32, u32)>,
}

/// A font to read for a session that opens it.
pub struct Open {
    /// names the open in its result
    pub ticket: u64,
    pub source: OpenSource,
    pub index: u32,
    pub vars: Vec<(u32, f32)>,
}

pub enum OpenSource {
    Path(String),
    Bytes(HostBuf),
}

pub struct Opened {
    pub open: Open,
    pub key: HostKey,
    /// the file's path without links; empty for bytes
    pub path: String,
    pub font: OpenedFont,
}

pub enum OpenedFont {
    /// the HAL held the font when the worker looked
    Held,
    Read { data: HostBuf, len: u64, hash: u64 },
    Missing,
    /// not a font
    Bad { len: u64 },
}

pub enum JobKind {
    /// Rasterise a requested glyph.
    Glyph { req: ReqKey },
    /// Upgrade a plain distance field to a multi-channel one.
    Msdf { key: RasterKey, outline: GlyphOutline, dpxs: f32, sdf_slot: u32 },
}

pub struct Job {
    pub kind: JobKind,
    pub font: Arc<HostFont>,
    pub glyph: u16,
    pub dpxs: f32,
}

/// What came of a glyph's image: rendered by this worker, already in the atlas when the worker
/// looked, or being rendered by another worker right now (the service waits for that one).
pub enum Work<T> {
    Rendered(T),
    InAtlas,
    Elsewhere,
}

/// The right to render one atlas entry: one worker holds it until the service has placed the
/// result, so two requests that need the same image render it once.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Claim {
    Raster(RasterKey),
    Slug(u32, u16),
}

/// What a worker found out about a glyph.
pub enum Payload {
    Gray {
        key: RasterKey,
        pixels: Work<Vec<u8>>,
        padding: usize,
        origin: Point<f32>,
        dpxs: f32,
        msdf: Option<(RasterKey, GlyphOutline, f32)>,
    },
    Color {
        key: RasterKey,
        pixels: Work<Vec<u32>>,
        padding: usize,
        origin: Point<f32>,
        dpxs: f32,
    },
    Slug(Work<SlugCurves>),
    Msdf {
        key: RasterKey,
        pixels: Vec<u32>,
    },
    /// nothing to draw (no outline, no bitmap, or the font cannot be read)
    Empty,
}

pub struct Done {
    pub job: JobKind,
    pub payload: Payload,
    /// the claim this job held, to release once its result is placed
    pub claim: Option<Claim>,
    pub ns: u64,
    /// no render was needed or done here
    pub cached: bool,
}

/// The keys the atlases hold, readable by the workers (so a glyph already in the atlas is not
/// rendered again).
#[derive(Default)]
pub struct Known {
    /// the fonts the HAL holds
    pub fonts: HashSet<HostKey>,
    pub raster: HashSet<RasterKey>,
    pub slug: HashSet<(u32, u16)>,
    claimed: HashSet<Claim>,
}

impl Known {
    /// Looks the entry up and, when nobody has it or is making it, takes the right to make it.
    fn claim(&mut self, claim: Claim) -> ClaimResult {
        let present = match &claim {
            Claim::Raster(k) => self.raster.contains(k),
            Claim::Slug(f, g) => self.slug.contains(&(*f, *g)),
        };
        if present {
            ClaimResult::InAtlas
        } else if !self.claimed.insert(claim) {
            ClaimResult::Elsewhere
        } else {
            ClaimResult::Mine
        }
    }

    pub fn release(&mut self, claim: &Claim) {
        self.claimed.remove(claim);
    }

    pub fn is_claimed(&self, claim: &Claim) -> bool {
        self.claimed.contains(claim)
    }
}

enum ClaimResult {
    InAtlas,
    Elsewhere,
    Mine,
}

/// What a worker waits on, under one lock: the pool's end is set under it, so a worker that has
/// just found no job and no end cannot miss the end's wakeup before it waits.
struct Queue {
    /// a session waits for these before it can ask for a glyph: they go first
    opens: VecDeque<Open>,
    /// the glyphs a frame waits for
    glyphs: VecDeque<Job>,
    /// `JobKind::Msdf`, for the upgrade worker alone: its glyphs are on the screen already
    upgrades: VecDeque<Job>,
    shutdown: bool,
}

impl Queue {
    /// Whether the job went to the upgrade worker.
    fn push(&mut self, job: Job) -> bool {
        match job.kind {
            JobKind::Msdf { .. } => {
                self.upgrades.push_back(job);
                return true;
            }
            // slug curves take microseconds and a frame can be waiting on them, so they skip the queued images
            JobKind::Glyph { req } if req.kind == super::wire::kind::SLUG => self.glyphs.push_front(job),
            JobKind::Glyph { .. } => self.glyphs.push_back(job),
        }
        false
    }
}

/// What the workers finished.
#[derive(Default)]
pub struct Results {
    pub done: Vec<Done>,
    pub opened: Vec<Opened>,
}

struct Mailbox {
    results: Mutex<Results>,
    ready: AtomicBool,
    notify: Option<crate::doorbell::Doorbell>,
}

impl Mailbox {
    fn new(notify: Option<crate::doorbell::Doorbell>) -> Self {
        Self { results: Default::default(), ready: AtomicBool::new(false), notify }
    }

    fn publish(&self, put: impl FnOnce(&mut Results)) {
        let mut results = lock(&self.results);
        put(&mut results);
        // One wake reaches every session. Only the first result since the last
        // drain needs it. Change readiness under the same lock as the drain.
        if self.ready.swap(true, Ordering::AcqRel) { return; }
        drop(results);
        if let Some(notify) = &self.notify {
            notify.ring();
        }
    }

    fn take(&self) -> Results {
        let mut results = lock(&self.results);
        self.ready.store(false, Ordering::Release);
        std::mem::take(&mut *results)
    }
}

struct Shared {
    queue: Mutex<Queue>,
    cv: Condvar,
    /// wakes the upgrade worker
    upgrade_cv: Condvar,
    mailbox: Mailbox,
    in_flight: AtomicUsize,
    known: Arc<RwLock<Known>>,
    settings: Settings,
    busy_ns: AtomicU64,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub struct Pool {
    shared: Arc<Shared>,
    threads: Vec<std::thread::JoinHandle<()>>,
    /// The first upgrade starts its worker: a host whose sessions ask for plain fields has none.
    upgrader: bool,
}

impl Pool {
    pub fn new(settings: Settings, known: Arc<RwLock<Known>>, notify: Option<crate::doorbell::Doorbell>) -> Pool {
        let shared = Arc::new(Shared {
            queue: Mutex::new(Queue { opens: VecDeque::new(), glyphs: VecDeque::new(), upgrades: VecDeque::new(), shutdown: false }),
            cv: Condvar::new(),
            upgrade_cv: Condvar::new(),
            mailbox: Mailbox::new(notify),
            in_flight: AtomicUsize::new(0),
            known,
            settings,
            busy_ns: AtomicU64::new(0),
        });
        let count = std::thread::available_parallelism().map_or(2, |n| (n.get() / 2).clamp(1, 4));
        let threads = (0..count)
            .filter_map(|i| {
                let shared = shared.clone();
                std::thread::Builder::new().name(format!("hal-font-{i}")).spawn(move || worker(shared)).ok()
            })
            .collect();
        Pool { shared, threads, upgrader: false }
    }

    pub fn submit(&mut self, job: Job) {
        self.shared.in_flight.fetch_add(1, Ordering::AcqRel);
        if !lock(&self.shared.queue).push(job) {
            self.shared.cv.notify_one();
            return;
        }
        if !self.upgrader {
            let shared = self.shared.clone();
            // (a thread that did not start is tried again at the next upgrade)
            if let Ok(thread) = std::thread::Builder::new().name("hal-font-msdf".into()).spawn(move || upgrade_worker(shared)) {
                self.threads.push(thread);
                self.upgrader = true;
            }
        }
        self.shared.upgrade_cv.notify_one();
    }

    pub fn open(&self, open: Open) {
        self.shared.in_flight.fetch_add(1, Ordering::AcqRel);
        lock(&self.shared.queue).opens.push_back(open);
        self.shared.cv.notify_one();
    }

    /// Jobs queued or running (results not taken yet included).
    pub fn in_flight(&self) -> usize {
        self.shared.in_flight.load(Ordering::Acquire)
    }

    /// Whether a worker has finished something not taken yet.
    pub fn has_done(&self) -> bool {
        self.shared.mailbox.ready.load(Ordering::Acquire)
    }

    pub fn take_done(&self) -> Results {
        let taken = self.shared.mailbox.take();
        self.shared.in_flight.fetch_sub(taken.done.len() + taken.opened.len(), Ordering::AcqRel);
        taken
    }

    /// CPU time the workers spent rendering, ns.
    pub fn busy_ns(&self) -> u64 {
        self.shared.busy_ns.load(Ordering::Relaxed)
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        lock(&self.shared.queue).shutdown = true;
        self.shared.cv.notify_all();
        self.shared.upgrade_cv.notify_all();
        crate::may_wait();
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

struct WorkerState {
    settings: Settings,
    sdfer: Sdfer,
    msdfer: Msdfer,
    fonts: HashMap<u32, Option<Font>>,
}

/// The worker's own `Font` for a host font, built from the shared bytes on first use.
fn font_for<'a>(fonts: &'a mut HashMap<u32, Option<Font>>, host: &HostFont) -> Option<&'a Font> {
    fonts
        .entry(host.id)
        .or_insert_with(|| {
            let mut face = FontFace::from_data_and_index(host.data.clone(), host.index)?;
            if !host.vars.is_empty() {
                face.set_variations(&host.vars);
            }
            Some(Font::new(FontId::from(host.id as u64), face, 0.0, 0.0))
        })
        .as_ref()
}

/// Reads the font `open` asks for, unless the HAL holds it.
fn read_font(open: Open, known: &RwLock<Known>) -> Opened {
    let vars = open.vars.iter().map(|(t, v)| (*t, v.to_bits())).collect();
    let (source, path) = match &open.source {
        OpenSource::Path(p) => {
            let canon = std::fs::canonicalize(p).map(|c| c.to_string_lossy().into_owned()).unwrap_or_else(|_| p.clone());
            (canon.clone(), canon)
        }
        OpenSource::Bytes(b) => (format!("bytes:{}:{:016x}", b.len(), table_hash(b, open.index)), String::new()),
    };
    let key = HostKey { source, index: open.index, vars };
    let font = if known.read().unwrap_or_else(|e| e.into_inner()).fonts.contains(&key) {
        OpenedFont::Held
    } else {
        // (a broken file ends its open, not the worker)
        catch_unwind(AssertUnwindSafe(|| read_source(&open.source, &path, open.index))).unwrap_or(OpenedFont::Bad { len: 0 })
    };
    Opened { open, key, path, font }
}

fn read_source(source: &OpenSource, path: &str, index: u32) -> OpenedFont {
    let data = match source {
        OpenSource::Bytes(b) => b.clone(),
        OpenSource::Path(_) => match crate::read_virtual(path) {
            // a file the run serves from a virtual folder: no file on disk to map
            Some(Ok(b)) => HostBuf::from_vec(b),
            Some(Err(_)) => return OpenedFont::Missing,
            None => match open_font_file(path) {
                Ok(m) => HostBuf::from_mapped(m),
                Err(err) => {
                    if err.kind() != std::io::ErrorKind::NotFound {
                        eprintln!("[hal-font] failed to open {path}: {err}");
                    }
                    return OpenedFont::Missing;
                }
            },
        },
    };
    let len = data.len() as u64;
    if makepad_font_core::ttf_parser::RawFace::parse(data.as_slice(), index).is_err() { return OpenedFont::Bad { len }; }
    let hash = table_hash(data.as_slice(), index);
    OpenedFont::Read { data, len, hash }
}

/// Identifies a font's content without reading all of it: the face's table directory (tags,
/// checksums, lengths), which an sfnt keeps in step with every table's bytes.
fn table_hash(data: &[u8], index: u32) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    data.len().hash(&mut h);
    if let Ok(face) = makepad_font_core::ttf_parser::RawFace::parse(data, index) {
        for r in face.table_records {
            (r.tag.to_bytes(), r.check_sum, r.length).hash(&mut h);
        }
    }
    h.finish()
}

/// Maps a font file: a path, or on Android an `apk:<asset>` name for a stored APK asset (the app
/// maps the same asset for its own layout; neither holds a heap copy).
fn open_font_file(path: &str) -> std::io::Result<Arc<MappedBytes>> {
    #[cfg(target_os = "android")]
    if let Some(asset) = path.strip_prefix(crate::APK_ASSET_PREFIX) {
        return crate::backend::android::assets::map(asset);
    }
    MappedBytes::open(path).map(Arc::new)
}

impl WorkerState {
    fn new(settings: Settings) -> Self {
        Self { settings, sdfer: Sdfer::new(settings.sdfer), msdfer: Msdfer::new(settings.msdfer), fonts: HashMap::new() }
    }
}

/// Puts the calling thread below the threads someone waits for, for its life: Linux without
/// CAP_SYS_NICE could not raise it again. MakepadOS runs this nice in its background class, on the
/// little cores.
fn run_in_background() {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        unsafe extern "C" { fn setpriority(which: i32, who: u32, priority: i32) -> i32; }
        // SAFETY: PRIO_PROCESS with `who` 0 names the calling thread alone. A refusal leaves it as it was.
        unsafe { setpriority(0, 0, 10) };
    }
    #[cfg(target_vendor = "apple")]
    {
        unsafe extern "C" { fn pthread_set_qos_class_self_np(class: u32, relative: i32) -> i32; }
        const QOS_CLASS_UTILITY: u32 = 0x11;
        // SAFETY: changes the calling thread's class alone. A refusal leaves it as it was.
        unsafe { pthread_set_qos_class_self_np(QOS_CLASS_UTILITY, 0) };
    }
}

/// Renders the multi-channel upgrades, on a thread of its own: a glyph never waits behind one.
fn upgrade_worker(shared: Arc<Shared>) {
    run_in_background();
    let mut state = WorkerState::new(shared.settings);
    loop {
        let job = {
            let mut q = lock(&shared.queue);
            loop {
                if q.shutdown {
                    return;
                }
                if let Some(job) = q.upgrades.pop_front() {
                    break job;
                }
                q = shared.upgrade_cv.wait(q).unwrap_or_else(|e| e.into_inner());
            }
        };
        finish(&shared, &mut state, job);
    }
}

fn worker(shared: Arc<Shared>) {
    let mut state = WorkerState::new(shared.settings);
    loop {
        let job = {
            let mut q = lock(&shared.queue);
            loop {
                if q.shutdown {
                    return;
                }
                if let Some(open) = q.opens.pop_front() {
                    drop(q);
                    let opened = read_font(open, &shared.known);
                    shared.mailbox.publish(|r| r.opened.push(opened));
                    q = lock(&shared.queue);
                    continue;
                }
                if let Some(job) = q.glyphs.pop_front() {
                    break job;
                }
                q = shared.cv.wait(q).unwrap_or_else(|e| e.into_inner());
            }
        };
        finish(&shared, &mut state, job);
    }
}

/// Runs a job and posts what came of it.
fn finish(shared: &Shared, state: &mut WorkerState, job: Job) {
    let started = Instant::now();
    let Job { kind, font, glyph, dpxs } = job;
    let mut claim = None;
    let outcome = catch_unwind(AssertUnwindSafe(|| run(state, &shared.known, &font, glyph, dpxs, &kind, &mut claim)));
    let (payload, cached) = outcome.unwrap_or((Payload::Empty, false));
    let ns = started.elapsed().as_nanos() as u64;
    if !cached {
        shared.busy_ns.fetch_add(ns, Ordering::Relaxed);
    }
    shared.mailbox.publish(|r| r.done.push(Done { job: kind, payload, claim, ns, cached }));
}

/// A glyph worker finds the glyphs alone, whatever was asked before them.
#[test]
fn glyphs_never_queue_behind_upgrades() {
    use makepad_font_core::{glyph_outline::Builder, ttf_parser::OutlineBuilder};
    let font = Arc::new(HostFont { id: 1, data: HostBuf::from_vec(Vec::new()), index: 0, vars: Vec::new() });
    let glyph = |glyph, kind| {
        let req = ReqKey { font: 1, glyph, dpxs_bits: 0, kind };
        Job { kind: JobKind::Glyph { req }, font: font.clone(), glyph, dpxs: 32.0 }
    };
    let upgrade = |glyph_id| {
        let mut outline = Builder::new();
        outline.move_to(0.0, 0.0);
        let image = GlyphImageKey { font_id: FontId::from(1), glyph_id, size: Size::new(9, 9), kind: GlyphImageKind::OutlineMsdf };
        let kind = JobKind::Msdf { key: RasterKey { image, coverage_dpxs: None }, outline: outline.finish(1.0).unwrap(), dpxs: 32.0, sdf_slot: 0 };
        Job { kind, font: font.clone(), glyph: glyph_id, dpxs: 32.0 }
    };
    let mut queue = Queue { opens: VecDeque::new(), glyphs: VecDeque::new(), upgrades: VecDeque::new(), shutdown: false };
    use super::wire::kind::{AUTO, SLUG};
    let upgrades = [upgrade(1), upgrade(2), glyph(3, AUTO), upgrade(4), glyph(5, AUTO), glyph(6, SLUG)].map(|job| queue.push(job));
    assert_eq!(upgrades, [true, true, false, true, false, false]);
    assert_eq!(queue.glyphs.iter().map(|job| job.glyph).collect::<Vec<_>>(), [6, 3, 5]);
    assert_eq!(queue.upgrades.iter().map(|job| job.glyph).collect::<Vec<_>>(), [1, 2, 4]);
}

#[test]
fn finished_glyphs_wake_once_until_drained() {
    let sig = Arc::new(crate::Sig::default());
    let wakes = || crate::lock(&sig.signal).all;
    let mailbox = Mailbox::new(Some(crate::doorbell::Doorbell::all(&sig, false)));
    let glyph = |glyph| {
        let req = ReqKey { font: 1, glyph, dpxs_bits: 0, kind: super::wire::kind::SLUG };
        move |r: &mut Results| r.done.push(Done { job: JobKind::Glyph { req }, payload: Payload::Empty, claim: None, ns: 0, cached: false })
    };
    mailbox.publish(glyph(1));
    assert!(mailbox.ready.load(Ordering::Acquire));
    assert_eq!(wakes(), 1);
    mailbox.publish(glyph(2));
    assert_eq!(wakes(), 1);
    assert_eq!(mailbox.take().done.len(), 2);
    assert!(!mailbox.ready.load(Ordering::Acquire));
    mailbox.publish(glyph(3));
    assert_eq!(wakes(), 2);
    assert_eq!(mailbox.take().done.len(), 1);
    assert!(!mailbox.ready.load(Ordering::Acquire));
}

fn to_image_bytes(sdf: &Image<makepad_font_core::image::R>, size: Size<usize>) -> Vec<u8> {
    let mut out = Vec::with_capacity(size.width * size.height);
    for y in 0..size.height {
        for x in 0..size.width {
            out.push(sdf[Point::new(x, y)].r());
        }
    }
    out
}

fn run(state: &mut WorkerState, known: &RwLock<Known>, host: &HostFont, glyph: GlyphId, dpxs: f32, job: &JobKind, claim: &mut Option<Claim>) -> (Payload, bool) {
    let settings = state.settings;
    if let JobKind::Msdf { key, outline, dpxs, .. } = job {
        let msdf = render_msdf(&mut state.msdfer, outline, *dpxs, key.image.size);
        let pixels = msdf.into_pixels().into_iter().map(|p| p.bits).collect();
        return (Payload::Msdf { key: key.clone(), pixels }, false);
    }
    let JobKind::Glyph { req } = job else { unreachable!() };
    let kind = req.kind;
    let mut take = |c: Claim| -> ClaimResult {
        let result = known.write().unwrap_or_else(|e| e.into_inner()).claim(c.clone());
        if matches!(result, ClaimResult::Mine) {
            *claim = Some(c);
        }
        result
    };
    if kind == super::wire::kind::SLUG {
        match take(Claim::Slug(host.id, glyph)) {
            // the service has the box of a glyph it holds
            ClaimResult::InAtlas => return (Payload::Slug(Work::InAtlas), true),
            ClaimResult::Elsewhere => return (Payload::Slug(Work::Elsewhere), true),
            ClaimResult::Mine => {}
        }
        let Some(font) = font_for(&mut state.fonts, host) else { return (Payload::Empty, false) };
        return match slug_curves(font, glyph) {
            Some(c) => (Payload::Slug(Work::Rendered(c)), false),
            None => (Payload::Empty, false),
        };
    }
    let WorkerState { sdfer, fonts, .. } = state;
    let Some(font) = font_for(fonts, host) else { return (Payload::Empty, false) };
    // the embedded bitmap first
    if let Some(plan) = plan_color(font, glyph, dpxs) {
        let padding = makepad_font_core::raster::COLOR_PADDING;
        let key = RasterKey { image: plan.key.clone(), coverage_dpxs: None };
        let (pixels, cached) = match take(Claim::Raster(key.clone())) {
            ClaimResult::InAtlas => (Work::InAtlas, true),
            ClaimResult::Elsewhere => (Work::Elsewhere, true),
            ClaimResult::Mine => {
                let size = plan.key.size;
                let mut image = Image::<Bgra>::new(size);
                plan.render(font, glyph, dpxs, image.subimage_mut(Rect::from(size)));
                (Work::Rendered(image.into_pixels().into_iter().map(|p| p.bits).collect()), false)
            }
        };
        return (Payload::Color { key, pixels, padding, origin: plan.origin_in_dpxs, dpxs: plan.dpxs_per_em }, cached);
    }
    let msdf_plan = (kind == super::wire::kind::AUTO && settings.outline_rasterization_mode == OutlineRasterizationMode::Msdf)
        .then(|| plan_outline_msdf(font, glyph, dpxs, &settings))
        .flatten();
    let coverage = kind == super::wire::kind::COVERAGE;
    let Some(plan) = plan_outline_raster(font, glyph, dpxs, &settings, coverage) else { return (Payload::Empty, false) };
    let key = RasterKey { image: plan.key.clone(), coverage_dpxs: plan.coverage.then_some(plan.dpxs_per_em.to_bits()) };
    let (pixels, cached) = match take(Claim::Raster(key.clone())) {
        ClaimResult::InAtlas => (Work::InAtlas, true),
        ClaimResult::Elsewhere => (Work::Elsewhere, true),
        ClaimResult::Mine => (Work::Rendered(to_image_bytes(&plan.render(sdfer), plan.key.size)), false),
    };
    // the multi-channel upgrade is worth a job when its slot is not there yet
    let msdf = msdf_plan.and_then(|m| {
        let key = RasterKey { image: m.key.clone(), coverage_dpxs: None };
        (!known.read().unwrap_or_else(|e| e.into_inner()).raster.contains(&key)).then(|| (key, m.outline(), m.dpxs_per_em))
    });
    (Payload::Gray { key, pixels, padding: plan.padding, origin: plan.origin_in_dpxs, dpxs: plan.dpxs_per_em, msdf }, cached)
}
