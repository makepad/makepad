//! Installed fonts named by family (`FontMember{system: "Menlo"}`).
//!
//! The UI thread never looks a family up itself: the first time a family
//! names a system face, the lookup goes to the task pool
//! ([`makepad_font_core::system_fonts::find_family`]); until it answers, the
//! face is pending, the family draws with its other members and is completed
//! on the redraw the answer brings (the pool raises the UI signal, a signal
//! hook redraws). The index of installed fonts is built in the background
//! ([`super::system_fallback::SystemFallback::start_prewarm`]) only once a glyph
//! needs it, so a text the families cover never pays for the scan. Where the OS has no
//! fonts ([`system_fonts::has_system_fonts`]) a face is missing at once, with no lookup.
//!
//! A bundled fallback file whose opening reads all of it
//! ([`font_files::OPENING_READS_THE_FILE`]) opens the same way ([`open_file`]): its text draws
//! without it until it is there.
//!
//! The lookups, the OS fallback's and the index build a glyph waits for are
//! the `Cx`'s asynchronous loads of kind "font"
//! ([`Cx::pending_async_loads`]): a frame drawn before they land draws the
//! text without them, so a step that waits for loads draws them in the same
//! frame however slowly the pool runs.

use {
    crate::{
        makepad_platform::{
            log,
            thread::{Class, TaskHandle, TaskPool},
            Cx, HostBuf,
        },
        text::fonts::Fonts,
    },
    fxhash::FxHashMap,
    makepad_font_core::{font_files, system_fonts::{self, SystemFont}},
    std::{cell::RefCell, rc::Rc, task::Poll},
};

/// A system face as a font chain member asks for it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct SystemFaceKey {
    /// Lowercased family name, or [`system_fonts::SYSTEM_UI_FAMILY`].
    pub name: String,
    /// CSS weight, 100..=900.
    pub weight: u16,
    pub italic: bool,
}

impl SystemFaceKey {
    pub fn new(name: &str, weight: f32, italic: bool) -> Self {
        let weight = if weight.is_finite() && weight > 0.0 { weight.round().clamp(1.0, 1000.0) as u16 } else { 400 };
        Self { name: name.trim().to_lowercase(), weight, italic }
    }
}

/// Where a lookup stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SystemFaceState {
    Pending,
    Found(SystemFont),
    /// Not installed here (or no font discovery on this platform).
    Missing,
}

enum Entry {
    Pending(TaskHandle<Option<SystemFont>>),
    Done(Option<SystemFont>),
}

/// A font file a worker opens, and what came of it until the family's definition takes it.
enum FileOpen {
    Pending(TaskHandle<Option<HostBuf>>),
    Done(Option<HostBuf>),
}

impl FileOpen {
    /// Takes the worker's answer in: true when it did.
    fn land(&mut self) -> bool {
        let Self::Pending(task) = self else { return false };
        let Some(result) = task.try_take() else { return false };
        *self = Self::Done(result.ok().flatten());
        true
    }
}

/// A `Cx` global: [`lookup`], [`open_file`], [`has_news`].
#[derive(Default)]
pub(crate) struct SystemFaces {
    entries: FxHashMap<SystemFaceKey, Entry>,
    files: FxHashMap<String, FileOpen>,
    /// True when [`Self::state`] landed a lookup during a draw before [`Self::has_news`] ran.
    pending_redraw: bool,
}

impl SystemFaces {
    /// The state of `key`'s lookup, starting it on the task pool the first
    /// time. Never waits.
    pub fn state(&mut self, pool: &TaskPool, key: &SystemFaceKey) -> SystemFaceState {
        let entry = match self.entries.get_mut(key) {
            Some(entry) => entry,
            None => self.entries.entry(key.clone()).or_insert(submit(pool, key)),
        };
        self.pending_redraw |= land(key, entry);
        match entry {
            Entry::Done(Some(font)) => SystemFaceState::Found(font.clone()),
            Entry::Done(None) => SystemFaceState::Missing,
            Entry::Pending(_) => SystemFaceState::Pending,
        }
    }

    /// Starts `key`'s lookup on the task pool the first time, as [`Self::state`]
    /// does, and takes no answer in: a draw or the signal hook does, and until
    /// then it is in flight ([`Self::in_flight`]). Taken in here, a lookup the
    /// pool had answered before the family's definition returned was no load
    /// any more, and a step that counted loads saw none in flight (one test
    /// run in 500, 11-26).
    pub fn start(&mut self, pool: &TaskPool, key: &SystemFaceKey) {
        if !self.entries.contains_key(key) {
            self.entries.insert(key.clone(), submit(pool, key));
        }
    }

    /// The file at `path`, opened on the task pool unless somebody holds it open. Ready with
    /// None: it cannot be read. Never waits.
    pub fn open_file(&mut self, pool: &TaskPool, path: &str) -> Poll<Option<HostBuf>> {
        let mut open = match self.files.remove(path) {
            Some(open) => open,
            None => {
                if let Some(data) = font_files::opened(path) { return Poll::Ready(Some(data)); }
                let file = path.to_string();
                match pool.submit(Class::Visible, move || font_files::open(&file).ok()) {
                    Ok(task) => FileOpen::Pending(task),
                    // No pool: nobody else can read it.
                    Err(_) => FileOpen::Done(font_files::open(path).ok()),
                }
            }
        };
        self.pending_redraw |= open.land();
        match open {
            FileOpen::Done(data) => Poll::Ready(data),
            FileOpen::Pending(_) => {
                self.files.insert(path.to_string(), open);
                Poll::Pending
            }
        }
    }

    /// Whether a lookup finished since the last draw took it in: the signal
    /// hook redraws for it.
    /// A finished lookup is taken in here, where its redraw is asked: until
    /// then it is in flight ([`Self::in_flight`]), and a step that waits for
    /// loads would wait for a draw that only the step can give.
    pub fn has_news(&mut self) -> bool {
        let mut lookup_done = std::mem::take(&mut self.pending_redraw);
        for (key, entry) in &mut self.entries {
            lookup_done |= land(key, entry);
        }
        for open in self.files.values_mut() {
            lookup_done |= open.land();
        }
        lookup_done
    }

    /// The lookups and files no draw or signal has taken in yet: what will change the
    /// text once it lands.
    pub fn in_flight(&self) -> usize {
        self.entries.values().filter(|entry| matches!(entry, Entry::Pending(_))).count()
            + self.files.values().filter(|open| matches!(open, FileOpen::Pending(_))).count()
    }
}

/// `key`'s lookup, submitted to the task pool.
fn submit(pool: &TaskPool, key: &SystemFaceKey) -> Entry {
    if !system_fonts::has_system_fonts() { return Entry::Done(None); }
    let name = key.name.clone();
    let (weight, italic) = (key.weight, key.italic);
    match pool.submit(Class::Visible, move || system_fonts::find_family(&name, weight, italic)) {
        Ok(task) => Entry::Pending(task),
        // No pool (a single-threaded web build): no OS fonts to find there either.
        Err(_) => Entry::Done(None),
    }
}

/// Takes a finished lookup's answer into `entry`: true when it did.
fn land(key: &SystemFaceKey, entry: &mut Entry) -> bool {
    let Entry::Pending(task) = entry else { return false };
    let Some(result) = task.try_take() else { return false };
    let found = result.ok().flatten();
    match &found {
        Some(font) => log!("text: system font {:?} is {}#{}", key.name, font.path.display(), font.index),
        None => log!("text: system font {:?} is not installed here; its family draws without it", key.name),
    }
    *entry = Entry::Done(found);
    true
}

/// The `Cx`'s [`SystemFaces`], made the first time with its probe of kind
/// "font" ([`Cx::register_async_load_probe`]).
fn faces(cx: &mut Cx) -> &mut SystemFaces {
    if !cx.has_global::<SystemFaces>() {
        register_probe(cx);
    }
    cx.global::<SystemFaces>()
}

/// Counts the `Cx`'s font lookups as loads of kind "font" from now on.
pub(crate) fn register_probe(cx: &mut Cx) {
    cx.register_async_load_probe("font", pending_font_loads);
}

/// [`SystemFaces::in_flight`] on the `Cx`'s global and the OS fallback's loads.
fn pending_font_loads(cx: &Cx) -> usize {
    let fallbacks = cx
        .get_global_ref::<Rc<RefCell<Fonts>>>()
        .and_then(|fonts| fonts.try_borrow().ok().map(|fonts| fonts.system_fallback.in_flight()))
        .unwrap_or(0);
    cx.get_global_ref::<SystemFaces>().map_or(0, |faces| faces.in_flight()) + fallbacks
}

/// [`SystemFaces::state`] on the `Cx`'s global.
pub(crate) fn lookup(cx: &mut Cx, key: &SystemFaceKey) -> SystemFaceState {
    let pool = cx.task_pool();
    faces(cx).state(&pool, key)
}

/// [`SystemFaces::open_file`] on the `Cx`'s global.
pub(crate) fn open_file(cx: &mut Cx, path: &str) -> Poll<Option<HostBuf>> {
    let pool = cx.task_pool();
    faces(cx).open_file(&pool, path)
}

/// [`SystemFaces::start`] on the `Cx`'s global.
pub(crate) fn start_lookup(cx: &mut Cx, key: &SystemFaceKey) {
    let pool = cx.task_pool();
    faces(cx).start(&pool, key);
}

/// The faces looked up on this `Cx` so far.
#[cfg(test)]
pub(crate) fn lookups_started(cx: &mut Cx) -> usize {
    faces(cx).entries.len()
}

/// [`SystemFaces::has_news`] on the `Cx`'s global (false before any lookup).
pub(crate) fn has_news(cx: &mut Cx) -> bool {
    cx.has_global::<SystemFaces>() && cx.get_global::<SystemFaces>().has_news()
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// A completion taken in by [`SystemFaces::state`] during another draw must preserve the
    /// redraw flag so [`SystemFaces::has_news`] still notifies the signal hook.
    #[test]
    fn state_landing_preserves_news_for_signal_hook() {
        let mut faces = SystemFaces::default();
        let cx = Cx::new(Box::new(|_, _| {}));
        let pool = cx.task_pool();
        let key = SystemFaceKey::new("MakepadNonExistentTestFace", 400.0, false);
        assert_eq!(faces.state(&pool, &key), SystemFaceState::Pending);
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(5) {
            if faces.state(&pool, &key) != SystemFaceState::Pending {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_ne!(faces.state(&pool, &key), SystemFaceState::Pending);
        assert!(faces.has_news(), "landing via state() must retain news for the signal hook");
        assert!(!faces.has_news(), "news must clear once consumed");
    }

    /// A file opens on the pool while text draws without it, counts as a load until it is
    /// taken in, asks for one redraw, and is at hand at once while somebody holds it.
    #[test]
    fn a_file_opens_beside_the_ui_and_asks_for_one_redraw() {
        let mut faces = SystemFaces::default();
        let cx = Cx::new(Box::new(|_, _| {}));
        let pool = cx.task_pool();
        let file = |name: &str| format!("{}/../widgets/resources/{name}", env!("CARGO_MANIFEST_DIR"));
        let opens = |faces: &mut SystemFaces, path: &str| {
            assert!(faces.open_file(&pool, path).is_pending());
            assert_eq!(faces.in_flight(), 1);
            let start = Instant::now();
            while !faces.has_news() && start.elapsed() < Duration::from_secs(5) {
                std::thread::sleep(Duration::from_millis(1));
            }
            assert!(!faces.has_news(), "one redraw");
            assert_eq!(faces.in_flight(), 0);
            match faces.open_file(&pool, path) {
                Poll::Ready(data) => data,
                Poll::Pending => panic!("{path} did not open"),
            }
        };
        let path = file("jetbrains_mono_variable.ttf");
        let data = opens(&mut faces, &path).expect("a bundled font");
        assert!(matches!(faces.open_file(&pool, &path), Poll::Ready(Some(again)) if again.ptr_eq(&data)));
        assert!(opens(&mut faces, &file("no-such-font.ttf")).is_none());
    }
}
