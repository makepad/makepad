//! The instrument browser: one panel for every place an instrument is
//! picked (a lens card's chip in the code view, a tracker track, the editor
//! panel), anchored to what opened it, over the window, or popped out into
//! its own small window that stays on top.
//!
//! - Left: where to look: favourites, recent, the instruments this score
//!   uses, then the kinds of sound (bass, lead, pad, keys …) and where they
//!   come from (Synths, Drum kits, General MIDI, Patch library …, and any
//!   engine added later), each with its count. It opens on the kind the
//!   node's name or its host says it wants.
//! - Middle: the presets that match, a row each with its picture (an
//!   envelope over its wave, a wavetable's frame, a kit's voices), drawn
//!   only where they show; character tags (bright, dark, mono …) narrow it.
//! - Right: the one under the selection: what it is, its settings, a kit's
//!   pads to play, and "similar".
//!
//! The arrow keys and resting on a row audition a preset without changing
//! anything. A click makes the node that preset, one undo step per pick, and
//! the browser stays open; Enter does and closes. A/B swaps the last two
//! picks; Revert puts back what the node was when the browser opened. Esc
//! clears the search, then reverts and closes. A click outside an anchored
//! browser keeps what was picked and closes. Typing searches everything.
//!
//! Its data is the preset index (`makepad_score_live::browse`), built once
//! off the UI thread; until it is there the browser says so and waits.
//! It talks to the score through the synth widgets' host ([`crate::host`]).

use crate::host as synth;
use makepad_score_live::browse::{self, Entry, Facets, Index, Thumb};
use makepad_value_pickers::panel::control::{fit_text, DrawPanelShape, R_CONTROL, R_GROUP};
use makepad_widgets::badge::advance;
use makepad_widgets::makepad_platform::{a11y::semantic_rect, a11y_tree};
use makepad_widgets::*;
use std::collections::HashMap;

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*

    mod.widgets.BrowserCore = set_type_default() do #(Browser::script_component(vm)){
        draw_text +: {text_style: theme.font_regular{font_size: 8.5}}
        draw_bold +: {text_style: theme.font_bold{font_size: 9}}
        draw_title +: {text_style: theme.font_bold{font_size: 11}}
        draw_small +: {text_style: theme.font_regular{font_size: 7.5}}
        draw_caps +: {text_style: theme.font_bold{font_size: 6.5}}
    }

    mod.widgets.InstrumentBrowserBase = #(InstrumentBrowser::register_widget(vm))
    /** The instrument browser as a widget (a window's, a panel's). */
    mod.widgets.InstrumentBrowser = set_type_default() do mod.widgets.InstrumentBrowserBase{
        width: Fill height: Fill
        draw_bg +: {color: #x00000000}
    }
}

fn color(value: u32, alpha: f32) -> Vec4f {
    let mut c = Vec4f::from_u32(value);
    c.w *= alpha;
    c
}

const HEAD: f64 = 34.0;
const LEFT_W: f64 = 150.0;
const RIGHT_W: f64 = 230.0;
const ROW: f64 = 26.0;
const SIDE_ROW: f64 = 19.0;
/// Seconds a row is rested on before it is heard.
const REST: f64 = 0.18;
/// How many picks Recent keeps.
const RECENT: usize = 24;

/// Where the list looks.
#[derive(Clone, Debug, PartialEq)]
enum Source {
    Favourites,
    Recent,
    Used,
    /// The presets nearest one (by its key).
    Similar(String),
}

/// What the browser asks of its holder after an event.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BrowserOut {
    pub redraw: bool,
    /// Close it (Enter, Esc, the close button, a click outside).
    pub close: bool,
    /// Pop it out into a window (`Some(true)`) or back into its card.
    pub pop: Option<bool>,
    /// The event was the browser's.
    pub consumed: bool,
}

type Name = &'static str;

/// A control drawn this frame.
#[derive(Clone, Debug)]
enum Hit {
    Row(usize),
    Star(usize),
    Source(Source),
    Engine(Option<Name>),
    Category(Option<Name>),
    Tag(String),
    Pack(Option<String>),
    Ab,
    Revert,
    Pop,
    Close,
    Clear,
    Similar(usize),
    Pad(usize, Name),
    Audition(usize),
    Library(LibraryHit),
}

const PART_KIND: u64 = 0xffff_0000_0000_0000;
const CARD_PART: u64 = 0x6272_0000_0000_0000;
const BUTTON_PART: u64 = 0x6273_0000_0000_0000;

struct LibraryCard {
    engine: String,
    rect: Rect,
    text: String,
}

#[derive(Clone, Debug, PartialEq)]
enum LibraryHit {
    Download(String),
    Accept(String),
    Cancel,
    Stop(String),
}

impl LibraryHit {
    fn part(&self) -> (u64, &'static str) {
        let (engine, tag, name) = match self {
            Self::Download(engine) => (engine, 0, "Download"),
            Self::Accept(engine) => (engine, 1, "Accept licence and download"),
            Self::Stop(engine) => (engine, 2, "Stop"),
            Self::Cancel => return (BUTTON_PART | 3, "Cancel"),
        };
        let hash = (LiveId::from_str(engine).0 << 2) & !PART_KIND;
        (BUTTON_PART | hash | tag, name)
    }

    fn for_card(lib: &browse::Library, status: Option<&synth::LibraryStatus>) -> Option<Self> {
        match status {
            Some(s) if s.stoppable => Some(Self::Stop(lib.engine.clone())),
            Some(s) if s.busy => None,
            None if lib.installed => None,
            _ => Some(Self::Download(lib.engine.clone())),
        }
    }
}

/// The preset index once built (a type of its own for the derive).
type IndexRef = Option<&'static Index>;

#[derive(Script, ScriptHook)]
pub struct Browser {
    #[live]
    draw_shape: DrawPanelShape,
    #[live]
    draw_text: DrawText,
    #[live]
    draw_bold: DrawText,
    #[live]
    draw_title: DrawText,
    #[live]
    draw_small: DrawText,
    #[live]
    draw_caps: DrawText,
    /// The node it picks for.
    #[rust]
    pub node: String,
    /// What the head calls it, when not the node (a track's name).
    #[rust]
    title: Option<String>,
    /// The kit voice that title names (a track called kick): marked on a
    /// kit's pads.
    #[rust]
    voice: Option<u8>,
    #[rust]
    open: bool,
    /// Popped out into its own window.
    #[rust]
    pub popped: bool,
    /// Part of a panel (the editor panel's voice tree): a click outside
    /// leaves it open, and it draws flat.
    #[rust]
    pub inline: bool,
    #[rust]
    index: IndexRef,
    /// The score's own entries (its instruments, SoundFonts, samples),
    /// before the index's.
    #[rust]
    extra: Vec<Entry>,
    /// Entry by key (extra first).
    #[rust]
    by_key: HashMap<String, usize>,
    #[rust]
    current: Option<String>,
    /// The node's constructor when it opened, and before the last pick.
    #[rust]
    opened: Option<String>,
    #[rust]
    before: Option<String>,
    #[rust]
    query: String,
    #[rust]
    source: Option<Source>,
    #[rust]
    facets: Facets,
    /// The entries shown (indices into extra ++ index).
    #[rust]
    view: Vec<usize>,
    #[rust]
    dirty: bool,
    #[rust]
    sel: usize,
    #[rust]
    scroll: f64,
    /// Keep the selection in view on the next draw.
    #[rust]
    reveal: bool,
    #[rust]
    favourites: Vec<String>,
    #[rust]
    recent: Vec<String>,
    #[rust]
    used: Vec<String>,
    /// The row under the pointer and since when; the one heard.
    #[rust]
    hover: Option<(usize, f64)>,
    #[rust]
    heard: Option<usize>,
    #[rust]
    mouse: Option<DVec2>,
    #[rust]
    pressed_pad: Option<(usize, Name)>,
    #[rust]
    hits: Vec<(Rect, Hit)>,
    #[rust]
    rect: Rect,
    #[rust]
    list: Rect,
    /// Counts per engine and category (of what the search and the other
    /// facet leave), made with the view.
    #[rust]
    engines: Vec<(Name, usize)>,
    #[rust]
    categories: Vec<(Name, usize)>,
    #[rust]
    tags: Vec<(String, usize)>,
    #[rust]
    packs: Vec<(String, usize)>,
    /// The left column's scroll, and its rect.
    #[rust]
    left_scroll: f64,
    #[rust]
    left_rect: Rect,
    /// The kind of sound was set by opening, not by a person: typing a
    /// search lifts it.
    #[rust]
    auto_category: bool,
    /// The index's generation it holds (a newer one: refresh).
    #[rust]
    index_gen: u64,
    /// The engines' downloadable libraries, as of the last refresh.
    #[rust]
    libraries: Vec<browse::Library>,
    /// The library whose licence is shown to accept before its download.
    #[rust]
    licence_for: Option<String>,
    /// The drawn library cards, identified by engine in the semantic tree.
    #[rust]
    cards: Vec<LibraryCard>,
    /// Under the search's caret, as last drawn: where the keyboard's text
    /// input is raised.
    #[rust]
    caret: DVec2,
}

impl Browser {
    /// Draw over what was drawn before it (an anchored browser over the
    /// code and its cards).
    pub fn layer(&mut self, cx: &mut Cx2d) {
        self.draw_shape.new_draw_call(cx);
        self.draw_text.new_draw_call(cx);
        self.draw_bold.new_draw_call(cx);
        self.draw_title.new_draw_call(cx);
        self.draw_small.new_draw_call(cx);
        self.draw_caps.new_draw_call(cx);
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Open it on `node` (what it is now marked, its search empty).
    pub fn open(&mut self, node: &str) {
        self.open_on(node, None, None);
    }

    /// Open it on `node` for a `title` that wants the kind `role`. Without a
    /// role: what the node's name says, else the kind it is now.
    pub fn open_on(&mut self, node: &str, title: Option<&str>, role: Option<&str>) {
        let same = self.node == node && self.open;
        self.node = node.to_string();
        self.title = title.map(str::to_string);
        self.voice = title.map(str::to_lowercase).and_then(|t| t.split(|c: char| !c.is_alphanumeric()).find_map(|w| makepad_score_player::presets::drum(w).map(|(slot, _)| slot as u8)));
        self.open = true;
        if !same {
            self.hits.clear();
            self.cards.clear();
            self.opened = synth::ctor(node);
            self.before = None;
            self.query.clear();
            self.source = None;
            self.facets = Facets::default();
            self.scroll = 0.0;
            self.sel = 0;
        }
        self.favourites = synth::recall("browser.favourites").map(|t| t.lines().map(str::to_string).collect()).unwrap_or_default();
        self.recent = synth::recall("browser.recent").map(|t| t.lines().map(str::to_string).collect()).unwrap_or_default();
        self.refresh();
        if !same {
            let at = self.current.as_ref().and_then(|k| self.by_key.get(k)).copied();
            let kind = role.map(str::to_string).or_else(|| browse::role_of(node).map(str::to_string)).or_else(|| at.and_then(|i| self.entry(i)).map(|e| e.category.to_string()));
            self.facets.category = kind;
            self.auto_category = true;
            self.dirty = true;
            self.rebuild();
            // A kind with nothing in it (yet) says nothing: everything.
            if self.view.is_empty() {
                self.facets.category = None;
                self.dirty = true;
                self.rebuild();
            }
            // Start where it is, when that is in view.
            self.sel = at.and_then(|at| self.view.iter().position(|i| *i == at)).unwrap_or(0);
            self.reveal = true;
        }
    }

    pub fn close(&mut self) {
        if self.open {
            self.stop_preview();
        }
        self.open = false;
        self.pressed_pad = None;
    }

    /// The score changed: what the node is now, the score's own entries.
    pub fn refresh(&mut self) {
        self.index_gen = browse::generation();
        self.index = browse::index();
        self.libraries = browse::libraries();
        self.extra = synth::extras();
        self.current = synth::current(&self.node);
        self.used = synth::used();
        self.by_key.clear();
        let n = self.extra.len();
        for (i, e) in self.extra.iter().enumerate() {
            self.by_key.entry(e.choice.key()).or_insert(i);
        }
        if let Some(index) = self.index {
            for (i, e) in index.entries.iter().enumerate() {
                self.by_key.entry(e.choice.key()).or_insert(n + i);
            }
        }
        self.dirty = true;
    }

    /// A pick gave its track a node of its own: bound to that from here.
    /// Revert asks for `opened` (none: the empty text) on that node, which
    /// its host takes as giving the node back.
    pub fn rebind_own(&mut self, node: &str) {
        self.opened.get_or_insert_with(String::new);
        self.rebind(node);
    }

    /// What Revert puts back.
    pub fn opened(&self) -> Option<&str> {
        self.opened.as_deref()
    }

    /// The node it is bound to was renamed.
    pub fn rebind(&mut self, node: &str) {
        self.node = node.to_string();
        self.current = synth::current(node);
    }

    fn entry(&self, i: usize) -> Option<&Entry> {
        let n = self.extra.len();
        if i < n {
            self.extra.get(i)
        } else {
            self.index.and_then(|x| x.entries.get(i - n))
        }
    }

    fn total(&self) -> usize {
        self.extra.len() + self.index.map_or(0, |x| x.entries.len())
    }

    /// The view again (after the search, a facet or the source changed).
    fn rebuild(&mut self) {
        if !self.dirty {
            return;
        }
        self.dirty = false;
        let all: Vec<usize> = match &self.source {
            None => (0..self.total()).collect(),
            Some(Source::Favourites) => self.favourites.iter().filter_map(|k| self.by_key.get(k).copied()).collect(),
            Some(Source::Recent) => self.recent.iter().filter_map(|k| self.by_key.get(k).copied()).collect(),
            Some(Source::Used) => self.used.iter().filter_map(|k| self.by_key.get(k).copied()).collect(),
            Some(Source::Similar(key)) => match self.by_key.get(key).copied() {
                Some(of) => {
                    let n = self.extra.len();
                    match self.index {
                        Some(index) if of >= n => std::iter::once(of).chain(index.similar(of - n, 40).into_iter().map(|i| n + i)).collect(),
                        _ => vec![of],
                    }
                }
                None => Vec::new(),
            },
        };
        let words: Vec<String> = self.query.to_lowercase().replace('_', " ").split_whitespace().map(str::to_string).collect();
        let mut engines: Vec<(&'static str, usize)> = Vec::new();
        let mut categories: Vec<(&'static str, usize)> = Vec::new();
        let mut tags: HashMap<String, usize> = HashMap::new();
        let mut packs: Vec<(String, usize)> = Vec::new();
        let mut view = Vec::new();
        for i in all {
            let Some(e) = self.entry(i) else { continue };
            if !e.matches(&words) || !self.facets.tags.iter().all(|t| e.tags.iter().any(|x| x == t)) {
                continue;
            }
            let pack_ok = self.facets.pack.as_deref().is_none_or(|p| e.pack == p);
            match packs.iter_mut().find(|(n, _)| *n == e.pack) {
                Some((_, c)) => *c += 1,
                None => packs.push((e.pack.clone(), 1)),
            }
            if !pack_ok {
                continue;
            }
            let engine_ok = self.facets.engine.as_deref().is_none_or(|x| e.engine == x);
            let cat_ok = self.facets.category.as_deref().is_none_or(|x| e.category == x);
            if cat_ok {
                match engines.iter_mut().find(|(n, _)| *n == e.engine) {
                    Some((_, c)) => *c += 1,
                    None => engines.push((e.engine, 1)),
                }
            }
            if engine_ok {
                match categories.iter_mut().find(|(n, _)| *n == e.category) {
                    Some((_, c)) => *c += 1,
                    None => categories.push((e.category, 1)),
                }
            }
            if engine_ok && cat_ok {
                for t in &e.tags {
                    *tags.entry(t.clone()).or_default() += 1;
                }
                view.push(i);
            }
        }
        categories.sort_by_key(|(c, _)| browse::CATEGORIES.iter().position(|x| x == c).unwrap_or(99));
        let mut tags: Vec<(String, usize)> = tags.into_iter().filter(|(_, n)| *n > 1 && *n < view.len()).collect();
        // Character first, then the commonest.
        let character = ["bright", "dark", "warm", "mono", "poly"];
        tags.sort_by(|a, b| {
            let ca = character.iter().position(|c| *c == a.0).unwrap_or(9);
            let cb = character.iter().position(|c| *c == b.0).unwrap_or(9);
            ca.cmp(&cb).then(b.1.cmp(&a.1)).then(a.0.cmp(&b.0))
        });
        tags.truncate(10);
        for t in &self.facets.tags {
            if !tags.iter().any(|(x, _)| x == t) {
                tags.insert(0, (t.clone(), 0));
            }
        }
        // A search ranks what it names first: the name itself, then names
        // that start with it or hold it, then the rest (in index order).
        if !words.is_empty() {
            let rank = |e: &Entry| {
                let name = e.choice.label.to_lowercase();
                let q = words.join(" ");
                if name == q {
                    0
                } else if name.starts_with(&q) {
                    1
                } else if words.iter().all(|w| name.contains(w.as_str())) {
                    2
                } else if words.iter().all(|w| e.tags.iter().any(|t| t.contains(w.as_str())) || e.category.contains(w.as_str())) {
                    3
                } else {
                    4
                }
            };
            let mut ranked: Vec<(u8, usize)> = view.iter().map(|i| (self.entry(*i).map_or(9, |e| rank(e)), *i)).collect();
            ranked.sort_by_key(|(r, _)| *r);
            view = ranked.into_iter().map(|(_, i)| i).collect();
        }
        self.engines = engines;
        self.categories = categories;
        self.packs = packs;
        self.tags = tags;
        self.view = view;
        self.sel = self.sel.min(self.view.len().saturating_sub(1));
    }

    fn set_dirty(&mut self) {
        self.dirty = true;
        self.sel = 0;
        self.scroll = 0.0;
    }

    /// Make the node the entry `i` (one undo step), remembered as recent.
    fn pick(&mut self, i: usize) {
        let Some(e) = self.entry(i).cloned() else { return };
        let key = e.choice.key();
        if self.current.as_deref() == Some(key.as_str()) {
            return;
        }
        self.stop_preview();
        self.before = synth::ctor(&self.node);
        synth::switch(&self.node, &e.choice);
        self.current = Some(key.clone());
        self.recent.retain(|k| *k != key);
        self.recent.insert(0, key);
        self.recent.truncate(RECENT);
        synth::remember("browser.recent", &self.recent.join("\n"));
    }

    /// A/B: the pick before the last, and back.
    fn swap(&mut self) {
        let Some(before) = self.before.take() else { return };
        self.stop_preview();
        self.before = synth::ctor(&self.node);
        synth::set_ctor(&self.node, &before);
        self.current = None;
    }

    /// Put back what the node was when the browser opened.
    fn revert(&mut self) {
        let Some(opened) = self.opened.clone() else { return };
        if synth::ctor(&self.node).as_deref() == Some(opened.as_str()) {
            return;
        }
        self.stop_preview();
        self.before = synth::ctor(&self.node);
        synth::set_ctor(&self.node, &opened);
        self.current = None;
    }

    fn star(&mut self, i: usize) {
        let Some(key) = self.entry(i).map(|e| e.choice.key()) else { return };
        if let Some(at) = self.favourites.iter().position(|k| *k == key) {
            self.favourites.remove(at);
        } else {
            self.favourites.insert(0, key);
        }
        synth::remember("browser.favourites", &self.favourites.join("\n"));
        if self.source == Some(Source::Favourites) {
            self.dirty = true;
        }
    }

    fn stop_preview(&mut self) {
        if self.heard.take().is_some() {
            synth::preview(&self.node, None);
        }
        self.hover = None;
    }

    fn move_sel(&mut self, to: usize) {
        if self.view.is_empty() {
            return;
        }
        self.sel = to.min(self.view.len() - 1);
        self.reveal = true;
        let i = self.view[self.sel];
        self.hover = None;
        if let Some(e) = self.entry(i).cloned() {
            synth::preview(&self.node, Some(&e.choice));
            self.heard = Some(i);
        }
    }

    /// Resting on a row for a moment auditions it; true while it waits.
    pub fn tick(&mut self) -> bool {
        if self.index_gen != browse::generation() && browse::index().is_some() {
            self.refresh();
            return false;
        }
        if self.index.is_none() {
            if browse::index().is_some() {
                self.refresh();
                return false;
            }
            return true;
        }
        if let Some((i, since)) = self.hover {
            if self.heard != Some(i) {
                if Cx::time_now() - since >= REST {
                    if let Some(e) = self.entry(i).cloned() {
                        if self.current.as_deref() != Some(e.choice.key().as_str()) {
                            synth::preview(&self.node, Some(&e.choice));
                            self.heard = Some(i);
                        }
                    }
                    return false;
                }
                return true;
            }
        }
        false
    }

    /// The browser's events (only while open). `inside` tells a click
    /// outside an anchored browser apart from one on it.
    pub fn handle_event(&mut self, cx: &mut Cx, event: &Event) -> BrowserOut {
        let mut out = BrowserOut::default();
        if !self.open {
            return out;
        }
        match event {
            Event::KeyDown(k) => {
                out.consumed = true;
                out.redraw = true;
                let n = self.view.len();
                match k.key_code {
                    KeyCode::Escape if !self.query.is_empty() => {
                        self.query.clear();
                        self.set_dirty();
                    }
                    KeyCode::Escape => {
                        self.revert();
                        self.close();
                        out.close = true;
                    }
                    KeyCode::ReturnKey => {
                        if let Some(i) = self.view.get(self.sel).copied() {
                            self.pick(i);
                        }
                        self.close();
                        out.close = true;
                    }
                    KeyCode::ArrowDown => self.move_sel(self.sel + 1),
                    KeyCode::ArrowUp => self.move_sel(self.sel.saturating_sub(1)),
                    KeyCode::PageDown => self.move_sel(self.sel + 10),
                    KeyCode::PageUp => self.move_sel(self.sel.saturating_sub(10)),
                    KeyCode::Home if n > 0 => self.move_sel(0),
                    KeyCode::End if n > 0 => self.move_sel(n - 1),
                    KeyCode::Backspace => {
                        self.query.pop();
                        self.set_dirty();
                    }
                    _ => {}
                }
            }
            Event::TextInput(t) => {
                out.consumed = true;
                out.redraw = true;
                if std::mem::take(&mut self.auto_category) {
                    self.facets.category = None;
                }
                self.query.push_str(&t.input);
                self.set_dirty();
            }
            Event::KeyUp(_) => out.consumed = true,
            Event::MouseDown(e) => {
                if !self.rect.contains(e.abs) {
                    if !self.popped && !self.inline {
                        self.close();
                        out.close = true;
                        out.redraw = true;
                    }
                    return out;
                }
                out.consumed = true;
                out.redraw = true;
                let hit = self.hits.iter().rev().find(|(r, _)| r.contains(e.abs)).map(|(_, h)| h.clone());
                match hit {
                    Some(Hit::Row(at)) => {
                        self.sel = at;
                        if let Some(i) = self.view.get(at).copied() {
                            self.pick(i);
                        }
                    }
                    Some(Hit::Star(i)) => self.star(i),
                    Some(Hit::Source(s)) => {
                        self.source = if self.source.as_ref() == Some(&s) { None } else { Some(s) };
                        self.set_dirty();
                    }
                    Some(Hit::Engine(e)) => {
                        self.auto_category = false;
                        self.facets.engine = if self.facets.engine.as_deref() == e { None } else { e.map(str::to_string) };
                        self.facets.category = None;
                        self.set_dirty();
                    }
                    Some(Hit::Category(c)) => {
                        self.auto_category = false;
                        self.facets.category = if self.facets.category.as_deref() == c { None } else { c.map(str::to_string) };
                        self.set_dirty();
                    }
                    Some(Hit::Pack(pk)) => {
                        self.facets.pack = if self.facets.pack == pk { None } else { pk };
                        self.set_dirty();
                    }
                    Some(Hit::Tag(t)) => {
                        if let Some(at) = self.facets.tags.iter().position(|x| *x == t) {
                            self.facets.tags.remove(at);
                        } else {
                            self.facets.tags.push(t);
                        }
                        self.set_dirty();
                    }
                    Some(Hit::Ab) => self.swap(),
                    Some(Hit::Revert) => self.revert(),
                    Some(Hit::Pop) if self.inline => {
                        synth::pop_out(&self.node);
                        self.close();
                        out.close = true;
                    }
                    Some(Hit::Pop) => out.pop = Some(!self.popped),
                    Some(Hit::Close) => {
                        self.close();
                        out.close = true;
                    }
                    Some(Hit::Clear) => {
                        self.query.clear();
                        self.facets = Facets::default();
                        self.source = None;
                        self.set_dirty();
                    }
                    Some(Hit::Similar(i)) => {
                        if let Some(key) = self.entry(i).map(|e| e.choice.key()) {
                            self.source = Some(Source::Similar(key));
                            self.facets = Facets::default();
                            self.query.clear();
                            self.set_dirty();
                        }
                    }
                    Some(Hit::Pad(i, drum)) => {
                        if let Some(e) = self.entry(i).cloned() {
                            let current = self.current.as_deref() == Some(e.choice.key().as_str());
                            self.pressed_pad = Some((i, drum));
                            synth::pad(&self.node, if current { None } else { Some(&e.choice) }, drum);
                        }
                    }
                    Some(Hit::Library(hit)) => { self.run_library(hit); }
                    Some(Hit::Audition(i)) => {
                        if let Some(e) = self.entry(i).cloned() {
                            synth::preview(&self.node, Some(&e.choice));
                            self.heard = Some(i);
                        }
                    }
                    None => {}
                }
            }
            Event::MouseMove(e) => {
                if self.rect.contains(e.abs) {
                    self.mouse = Some(e.abs);
                    out.consumed = true;
                    let over = self.hits.iter().rev().find(|(r, _)| r.contains(e.abs) && self.list.contains(e.abs)).and_then(|(_, h)| match h {
                        Hit::Row(at) => self.view.get(*at).copied(),
                        _ => None,
                    });
                    if over != self.hover.map(|(i, _)| i) {
                        if over.is_none() {
                            self.stop_preview();
                        } else {
                            self.hover = over.map(|i| (i, Cx::time_now()));
                        }
                    }
                    if self.hits.iter().any(|(r, _)| r.contains(e.abs)) {
                        cx.set_cursor(MouseCursor::Hand);
                    }
                    out.redraw = true;
                } else if self.mouse.take().is_some() {
                    if self.hover.is_some() { self.stop_preview(); }
                    out.redraw = true;
                }
            }
            Event::Scroll(e) if self.list.contains(e.abs) => {
                self.scroll += e.scroll.y;
                out.consumed = true;
                out.redraw = true;
            }
            Event::Scroll(e) if self.left_rect.contains(e.abs) => {
                self.left_scroll = (self.left_scroll + e.scroll.y).max(0.0);
                out.consumed = true;
                out.redraw = true;
            }
            Event::MouseUp(e) => {
                out.redraw = self.pressed_pad.take().is_some();
                out.consumed = out.redraw || self.rect.contains(e.abs);
            }
            _ => {}
        }
        out
    }

    /// A prompt or install can change between the draw and the press.
    fn run_library(&mut self, hit: LibraryHit) -> bool {
        match &hit {
            LibraryHit::Download(engine) | LibraryHit::Stop(engine) => {
                let current = self.libraries.iter().find(|lib| lib.engine == *engine)
                    .and_then(|lib| LibraryHit::for_card(lib, synth::library_status(engine).as_ref()));
                if !synth::installs_libraries() || current.as_ref() != Some(&hit) {
                    return false;
                }
            }
            LibraryHit::Accept(engine) if self.licence_for.as_ref() != Some(engine) => return false,
            LibraryHit::Cancel if self.licence_for.is_none() => return false,
            _ => {}
        }
        match hit {
            LibraryHit::Download(engine) => self.licence_for = Some(engine),
            LibraryHit::Accept(engine) => {
                self.licence_for = None;
                synth::get_library(&engine);
            }
            LibraryHit::Cancel => self.licence_for = None,
            LibraryHit::Stop(engine) => synth::stop_library(&engine),
        }
        true
    }

    /// The library cards and their buttons as semantic parts of the host.
    pub fn semantics_parts(&self, out: &mut Vec<(u64, Option<u64>, a11y_tree::Node)>) {
        if !self.open {
            return;
        }
        for card in &self.cards {
            let key = CARD_PART | (LiveId::from_str(&card.engine).0 & !PART_KIND);
            out.push((key, None, a11y_tree::Node { role: a11y_tree::Role::StaticText, class: "BrowserLibrary".into(), bounds: semantic_rect(card.rect), name: card.text.clone(), ..Default::default() }));
        }
        for (rect, hit) in &self.hits {
            let Hit::Library(hit) = hit else { continue };
            let (key, name) = hit.part();
            out.push((key, None, a11y_tree::Node { role: a11y_tree::Role::Button, class: "BrowserLibraryButton".into(), bounds: semantic_rect(*rect), name: name.into(), actions: a11y_tree::Actions::PRESS, ..Default::default() }));
        }
    }

    /// Resolve a host's part against the controls this browser last drew.
    pub fn a11y_action(&mut self, cx: &mut Cx, request: &a11y_tree::ActionRequest) -> Option<a11y_tree::ActionResult> {
        use a11y_tree::{ActionResult, Actions};
        let key = cx.a11y.action_part_key(request.node)?;
        match key & PART_KIND {
            CARD_PART => return Some(ActionResult::Unsupported),
            BUTTON_PART => {}
            _ => return None,
        }
        if self.open && request.action == Actions::PRESS {
            let hit = self.hits.iter().find_map(|(_, hit)| match hit {
                Hit::Library(hit) if hit.part().0 == key => Some(hit.clone()),
                _ => None,
            });
            if hit.is_some_and(|hit| self.run_library(hit)) {
                return Some(ActionResult::Handled);
            }
        }
        Some(ActionResult::Unsupported)
    }

    /// Raise the keyboard's text input (the IME) at the search's caret, while
    /// the browser is open and `keys`, the holder's area its keys go through,
    /// has the key focus. The holder calls it each draw, once `keys` and the
    /// browser are drawn, and drops it ([`Cx::hide_text_ime`]) when the
    /// browser closes or `keys` loses the focus. A key brings typed text
    /// only while a field has raised it (on macOS a press is a bare key
    /// until then): without it no letter reaches the search.
    pub fn raise_text_input(&self, cx: &mut Cx2d, keys: Area) {
        if self.open && !keys.is_empty() && cx.has_key_focus(keys) {
            let origin = keys.clipped_rect(cx).pos;
            cx.show_text_ime(keys, self.caret - origin);
        }
    }

    /// Where an anchored browser goes for an anchor at `at` within `clip`.
    pub fn place(at: DVec2, clip: Rect) -> Rect {
        let w = (clip.size.x - 16.0).clamp(0.0, 900.0);
        let h = (clip.size.y - 12.0).clamp(0.0, 480.0);
        let x = at.x.min(clip.pos.x + clip.size.x - w - 8.0).max(clip.pos.x + 8.0);
        let below = at.y + h <= clip.pos.y + clip.size.y - 6.0;
        let y = (if below { at.y } else { at.y - h - 24.0 }).max(clip.pos.y + 6.0);
        Rect { pos: dvec2(x, y), size: dvec2(w, h) }
    }

    fn hit(&mut self, r: Rect, h: Hit) {
        self.hits.push((r, h));
    }

    /// A small button with a label; lit while `on`.
    fn button(&mut self, cx: &mut Cx2d, p: &makepad_look::palette::Palette, at: DVec2, text: &str, on: bool, enabled: bool, hit: Hit) -> Rect {
        let w = advance(&self.draw_small, cx, text) + 14.0;
        let r = Rect { pos: at, size: dvec2(w, 20.0) };
        let under = self.mouse.is_some_and(|m| r.contains(m));
        let (fill, ink) = if on {
            (color(p.accent_wash, 1.0), color(p.accent, 1.0))
        } else if under && enabled {
            (color(p.control_hover, 1.0), color(p.text_hi, 1.0))
        } else {
            (color(p.control, 1.0), color(if enabled { p.label } else { p.dim }, 1.0))
        };
        self.draw_shape.edged_round(cx, r, fill, color(p.line, 1.0), 1.0, R_CONTROL);
        self.draw_small.color = ink;
        self.draw_small.draw_abs(cx, dvec2(r.pos.x + 7.0, r.pos.y + 4.0), text);
        if enabled {
            self.hit(r, hit);
        }
        r
    }

    /// Draw it into `rect`; true while something on it moves.
    pub fn draw(&mut self, cx: &mut Cx2d, rect: Rect) -> bool {
        if !self.open {
            return false;
        }
        if self.index_gen != browse::generation() && browse::index().is_some() {
            // A newer index (the first, or a library installed since).
            self.refresh();
        }
        self.rebuild();
        let p = makepad_look::palette::get(cx);
        self.rect = rect;
        self.hits.clear();
        self.cards.clear();
        self.left_rect = Rect::default();
        self.list = Rect::default();
        if !self.popped && !self.inline {
            // A shadow, then the panel.
            self.draw_shape.fill_round(cx, Rect { pos: rect.pos + dvec2(0.0, 3.0), size: rect.size }, color(0, 0.35), R_GROUP + 2.0);
        }
        self.draw_shape.edged_round(cx, rect, color(p.menu, 1.0), color(p.border_hi, 1.0), 1.0, if self.popped { 0.0 } else { R_GROUP + 1.0 });
        // The head: the node and what it is, the search, the session's
        // tools.
        let x0 = rect.pos.x + 12.0;
        let hy = rect.pos.y + 8.0;
        // The tools at the right.
        let mut rx = rect.pos.x + rect.size.x - 10.0;
        let pop = if self.popped { "Dock" } else { "Pop out" };
        let can_pop = self.popped || synth::can_pop_out();
        let tools: [(&str, bool, bool, Hit); 4] = [
            ("✕", false, true, Hit::Close),
            (if can_pop { pop } else { "" }, false, can_pop, Hit::Pop),
            ("Revert", false, self.opened.is_some(), Hit::Revert),
            ("A/B", false, self.before.is_some(), Hit::Ab),
        ];
        for (text, on, enabled, hit) in tools {
            if text.is_empty() {
                continue;
            }
            let w = advance(&self.draw_small, cx, text) + 14.0;
            rx -= w;
            self.button(cx, &p, dvec2(rx, hy), text, on, enabled, hit);
            rx -= 4.0;
        }
        // Reserve the tools before fitting even a long node name. Move
        // search down a row when there is too little space beside them.
        let room = rx - x0 - 4.0;
        let narrow = room < 300.0;
        let title_room = if narrow { room } else { (room - 140.0) * 0.5 };
        let mut x = x0;
        if title_room >= 12.0 {
            self.draw_bold.color = color(p.text_bright, 1.0);
            let (title, _) = fit_text(&self.draw_bold, cx, self.title.as_deref().unwrap_or(&self.node), title_room);
            self.draw_bold.draw_abs(cx, dvec2(x0, hy + 3.5), &title);
            x += advance(&self.draw_bold, cx, &title) + 12.0;
        }
        let preset_room = rx - x - 160.0;
        if !narrow && preset_room >= 50.0 {
            let current = self.current.as_ref().and_then(|k| self.by_key.get(k)).and_then(|i| self.entry(*i));
            if let Some(e) = current {
                let now = format!("{} · {}", e.choice.label, engine_name(e.engine));
                self.draw_small.color = color(p.secondary, 1.0);
                let (now, _) = fit_text(&self.draw_small, cx, &now, preset_room.min(160.0));
                self.draw_small.draw_abs(cx, dvec2(x, hy + 4.0), &now);
                x += advance(&self.draw_small, cx, &now) + 12.0;
            }
        }
        // The search field: beside the name, or its own row when narrow.
        let search = if narrow {
            Rect { pos: dvec2(x0, hy + 26.0), size: dvec2(rect.size.x - 24.0, 20.0) }
        } else {
            Rect { pos: dvec2(x, hy), size: dvec2(rx - 8.0 - x, 20.0) }
        };
        let head = if narrow { HEAD + 26.0 } else { HEAD };
        self.draw_shape.edged_round(cx, search, color(p.well, 1.0), color(if self.query.is_empty() { p.line } else { p.accent }, 1.0), 1.0, R_CONTROL);
        let hint = if search.size.x < 208.0 { "Search presets" } else { "Search  ·  ↑↓ listen  ·  Enter to use" };
        let (text, ink) = if self.query.is_empty() { (hint, p.secondary) } else { (self.query.as_str(), p.text_bright) };
        self.draw_text.color = color(ink, 1.0);
        let (shown, _) = fit_text(&self.draw_text, cx, text, search.size.x - 18.0);
        self.draw_text.draw_abs(cx, dvec2(search.pos.x + 8.0, search.pos.y + 3.5), &shown);
        self.caret = dvec2(search.pos.x + 8.0, search.pos.y + 16.0);
        if !self.query.is_empty() {
            let tw = advance(&self.draw_text, cx, &shown);
            self.draw_shape.fill_round(cx, Rect { pos: dvec2(search.pos.x + 9.0 + tw, search.pos.y + 4.0), size: dvec2(1.0, 12.0) }, color(p.accent, 1.0), 0.0);
            self.caret.x += 1.0 + tw;
        }
        let body_y = rect.pos.y + head;
        self.draw_shape.fill_round(cx, Rect { pos: dvec2(rect.pos.x + 1.0, body_y - 1.0), size: dvec2(rect.size.x - 2.0, 1.0) }, color(p.line, 1.0), 0.0);
        let body_h = rect.pos.y + rect.size.y - body_y;
        if self.index.is_none() {
            self.draw_text.color = color(p.muted, 1.0);
            self.draw_text.draw_abs(cx, dvec2(x0, body_y + 14.0), "Gathering every engine's presets…");
            return true;
        }
        // Compact (a small window): the details go first, then the left
        // column (the search and the tags still narrow it).
        let show_right = rect.size.x >= 720.0;
        let left_w = if rect.size.x >= 400.0 { LEFT_W } else { 0.0 };
        let left = Rect { pos: dvec2(rect.pos.x, body_y), size: dvec2(left_w, body_h) };
        let right = Rect { pos: dvec2(rect.pos.x + rect.size.x - if show_right { RIGHT_W } else { 0.0 }, body_y), size: dvec2(if show_right { RIGHT_W } else { 0.0 }, body_h) };
        let mid = Rect { pos: dvec2(left.pos.x + left.size.x, body_y), size: dvec2(right.pos.x - left.pos.x - left.size.x, body_h) };
        if left_w > 0.0 {
            self.draw_left(cx, &p, left);
        }
        let waiting = self.draw_mid(cx, &p, mid, left_w == 0.0);
        if show_right {
            self.draw_right(cx, &p, right);
        }
        waiting || self.hover.is_some_and(|(i, _)| self.heard != Some(i))
    }

    fn draw_left(&mut self, cx: &mut Cx2d, p: &makepad_look::palette::Palette, r: Rect) {
        self.draw_shape.fill_round(cx, r, color(p.panel, 0.55), 0.0);
        self.draw_shape.fill_round(cx, Rect { pos: dvec2(r.pos.x + r.size.x - 1.0, r.pos.y), size: dvec2(1.0, r.size.y) }, color(p.line_faint, 1.0), 0.0);
        cx.begin_turtle(Walk::abs_rect(r), Layout::default().with_clip(true, true));
        self.left_rect = r;
        let first_hit = self.hits.len();
        let mut y = r.pos.y + 8.0 - self.left_scroll;
        let y0 = y;
        let x = r.pos.x + 8.0;
        let w = r.size.x - 16.0;
        let row = |this: &mut Self, cx: &mut Cx2d, y: f64, text: &str, count: Option<usize>, on: bool, hit: Hit| {
            let rr = Rect { pos: dvec2(x - 2.0, y), size: dvec2(w + 4.0, SIDE_ROW - 1.0) };
            let under = this.mouse.is_some_and(|m| rr.contains(m));
            if on || under {
                this.draw_shape.fill_round(cx, rr, color(if on { p.accent_wash } else { p.control_hover }, 1.0), R_CONTROL);
            }
            let mut room = w - 8.0;
            if let Some(n) = count {
                let t = n.to_string();
                this.draw_small.color = color(p.muted, 1.0);
                let tw = advance(&this.draw_small, cx, &t);
                this.draw_small.draw_abs(cx, dvec2(x + w - tw - 2.0, y + 4.0), &t);
                room -= tw + 6.0;
            }
            let (text, _) = fit_text(&this.draw_text, cx, text, room);
            this.draw_text.color = color(if on { p.accent_soft } else { p.text }, 1.0);
            this.draw_text.draw_abs(cx, dvec2(x + 4.0, y + 3.0), &text);
            this.hit(rr, hit);
        };
        // A library not installed yet, plainly, before anything else.
        y = self.draw_libraries(cx, p, x, y, w);
        let sources: [(&str, Source, usize); 3] = [
            ("★ Favourites", Source::Favourites, self.favourites.len()),
            ("Recent", Source::Recent, self.recent.len()),
            ("Used in this score", Source::Used, self.used.len()),
        ];
        for (text, s, n) in sources {
            let on = self.source.as_ref() == Some(&s);
            row(self, cx, y, text, Some(n), on, Hit::Source(s));
            y += SIDE_ROW;
        }
        if let Some(Source::Similar(key)) = self.source.clone() {
            let label = self.by_key.get(&key).and_then(|i| self.entry(*i)).map_or_else(String::new, |e| format!("≈ {}", e.choice.label));
            row(self, cx, y, &label, None, true, Hit::Source(Source::Similar(key)));
            y += SIDE_ROW;
        }
        y += 8.0;
        self.draw_caps.color = color(p.muted, 1.0);
        self.draw_caps.draw_abs(cx, dvec2(x + 4.0, y), "KIND OF SOUND");
        y += 14.0;
        let all: usize = self.categories.iter().map(|(_, n)| n).sum();
        row(self, cx, y, "All sounds", Some(all), self.facets.category.is_none(), Hit::Category(None));
        y += SIDE_ROW;
        for (cat, n) in self.categories.clone() {
            let on = self.facets.category.as_deref() == Some(cat);
            row(self, cx, y, category_name(cat), Some(n), on, Hit::Category(Some(cat)));
            y += SIDE_ROW;
        }
        y += 8.0;
        self.draw_caps.color = color(p.muted, 1.0);
        self.draw_caps.draw_abs(cx, dvec2(x + 4.0, y), "COMES FROM");
        y += 14.0;
        let all: usize = self.engines.iter().map(|(_, n)| n).sum();
        row(self, cx, y, "Everywhere", Some(all), self.facets.engine.is_none(), Hit::Engine(None));
        y += SIDE_ROW;
        for (engine, n) in self.engines.clone() {
            let on = self.facets.engine.as_deref() == Some(engine);
            let label = engine_name(engine);
            row(self, cx, y, label, Some(n), on, Hit::Engine(Some(engine)));
            y += SIDE_ROW;
        }
        // Packs, when there is more than one.
        if self.packs.len() > 1 {
            y += 8.0;
            self.draw_caps.color = color(p.muted, 1.0);
            self.draw_caps.draw_abs(cx, dvec2(x + 4.0, y), "PACKS");
            y += 14.0;
            let packs = std::mem::take(&mut self.packs);
            for (pack, n) in &packs {
                let on = self.facets.pack.as_deref() == Some(pack.as_str());
                row(self, cx, y, pack, Some(*n), on, Hit::Pack(Some(pack.clone())));
                y += SIDE_ROW;
            }
            self.packs = packs;
        }
        // As far as it scrolls: its end at the bottom.
        let content = y - y0 + 8.0;
        self.left_scroll = self.left_scroll.min((content - r.size.y).max(0.0));
        // A scrolled row must never intercept the header above its clip.
        for (hit, _) in &mut self.hits[first_hit..] {
            hit.clip_y_between(r.pos.y, r.pos.y + r.size.y);
        }
        cx.end_turtle();
    }

    /// The list: the tag chips, then a row per entry in view. True while
    /// a rested row waits to be heard.
    fn draw_mid(&mut self, cx: &mut Cx2d, p: &makepad_look::palette::Palette, r: Rect, cards: bool) -> bool {
        if let Some(engine) = self.licence_for.clone() {
            self.draw_licence(cx, p, r, &engine);
            return false;
        }
        // No left column (a narrow panel): the libraries to get on top.
        let r = if cards {
            let y = self.draw_libraries(cx, p, r.pos.x + 10.0, r.pos.y + 8.0, r.size.x - 20.0);
            Rect { pos: dvec2(r.pos.x, y), size: dvec2(r.size.x, (r.pos.y + r.size.y - y).max(0.0)) }
        } else {
            r
        };
        let x0 = r.pos.x + 10.0;
        // The character tags that narrow what shows; with no left column,
        // where to look and the kinds of sound, wrapped.
        let chips: Vec<(String, bool, Hit)> = if cards {
            let mut chips = vec![
                ("★".to_string(), self.source == Some(Source::Favourites), Hit::Source(Source::Favourites)),
                ("Recent".to_string(), self.source == Some(Source::Recent), Hit::Source(Source::Recent)),
            ];
            chips.extend(self.categories.iter().map(|(c, _)| (category_name(c).to_string(), self.facets.category.as_deref() == Some(*c), Hit::Category(Some(*c)))));
            chips
        } else {
            self.tags.iter().map(|(t, _)| (t.replace('_', " "), self.facets.tags.contains(t), Hit::Tag(t.clone()))).collect()
        };
        let count = self.view.len().to_string();
        let cw = advance(&self.draw_small, cx, &count);
        let filtered = !self.query.is_empty() || self.facets != Facets::default() || self.source.is_some();
        let tools = cw + if filtered { 56.0 } else { 14.0 };
        let mut x = x0;
        let ty = r.pos.y + 7.0;
        let mut cy = ty;
        for (label, on, hit) in chips {
            let w = advance(&self.draw_small, cx, &label) + 12.0;
            let right = r.pos.x + r.size.x - if cy == ty { tools } else { 10.0 };
            if x + w > right {
                if !cards {
                    break;
                }
                x = x0;
                cy += 20.0;
            }
            let rr = Rect { pos: dvec2(x, cy), size: dvec2(w, 17.0) };
            let under = self.mouse.is_some_and(|m| rr.contains(m));
            self.draw_shape.edged_round(cx, rr, color(if on { p.accent_wash } else if under { p.control_hover } else { p.control }, 1.0), color(if on { p.accent } else { p.line }, 1.0), 1.0, R_CONTROL);
            self.draw_small.color = color(if on { p.accent } else { p.label }, 1.0);
            self.draw_small.draw_abs(cx, dvec2(x + 6.0, cy + 3.0), &label);
            self.hit(rr, hit);
            x += w + 4.0;
        }
        self.draw_small.color = color(p.secondary, 1.0);
        self.draw_small.draw_abs(cx, dvec2(r.pos.x + r.size.x - cw - 10.0, ty + 3.0), &count);
        if filtered {
            let cr = Rect { pos: dvec2(r.pos.x + r.size.x - cw - 56.0, ty), size: dvec2(40.0, 17.0) };
            self.draw_small.color = color(p.link, 1.0);
            self.draw_small.draw_abs(cx, dvec2(cr.pos.x + 4.0, cr.pos.y + 3.0), "clear");
            self.hit(cr, Hit::Clear);
        }
        let top = cy - r.pos.y + 23.0;
        let list = Rect { pos: dvec2(r.pos.x, r.pos.y + top), size: dvec2(r.size.x, (r.size.y - top - 1.0).max(0.0)) };
        self.list = list;
        let total = self.view.len() as f64 * ROW;
        if self.reveal {
            let y = self.sel as f64 * ROW;
            if y < self.scroll {
                self.scroll = y;
            } else if y + ROW > self.scroll + list.size.y {
                self.scroll = y + ROW - list.size.y;
            }
            self.reveal = false;
        }
        self.scroll = self.scroll.clamp(0.0, (total - list.size.y).max(0.0));
        if self.view.is_empty() {
            self.draw_text.color = color(p.muted, 1.0);
            let msg = match self.source {
                Some(Source::Favourites) => "No favourites yet: the star on a row keeps one here.",
                Some(Source::Recent) => "Nothing picked yet.",
                _ => "Nothing matches.",
            };
            self.draw_text.draw_abs(cx, dvec2(x0, list.pos.y + 10.0), msg);
            return false;
        }
        cx.begin_turtle(Walk::abs_rect(list), Layout::default().with_clip(true, true));
        let first = (self.scroll / ROW).floor() as usize;
        let shown = (list.size.y / ROW).ceil() as usize + 1;
        let w = list.size.x;
        for at in first..(first + shown).min(self.view.len()) {
            let i = self.view[at];
            let Some(e) = self.entry(i).cloned() else { continue };
            let y = list.pos.y + at as f64 * ROW - self.scroll;
            let row = Rect { pos: dvec2(list.pos.x + 4.0, y), size: dvec2(w - 8.0, ROW - 2.0) };
            let key = e.choice.key();
            let current = self.current.as_deref() == Some(key.as_str());
            let selected = at == self.sel;
            let under = self.mouse.is_some_and(|m| row.contains(m) && list.contains(m));
            if selected || under {
                self.draw_shape.fill_round(cx, row, color(if selected { p.accent_wash } else { p.control_hover }, 1.0), R_CONTROL);
            }
            if current {
                self.draw_shape.fill_round(cx, Rect { pos: dvec2(row.pos.x + 2.0, y + 5.0), size: dvec2(2.0, ROW - 12.0) }, color(p.accent, 1.0), 1.0);
            }
            let thumb = Rect { pos: dvec2(row.pos.x + 10.0, y + 4.0), size: dvec2(40.0, ROW - 10.0) };
            self.draw_thumb(cx, p, &e, thumb);
            self.draw_text.color = color(if current { p.accent } else if selected { p.text_bright } else { p.text }, 1.0);
            let name_x = thumb.pos.x + thumb.size.x + 10.0;
            let room = row.pos.x + row.size.x - 28.0 - name_x;
            let name_w = (w * 0.42).max(120.0);
            let show_meta = room - name_w >= 80.0;
            let (name, _) = fit_text(&self.draw_text, cx, &e.choice.label, if show_meta { name_w } else { room });
            self.draw_text.draw_abs(cx, dvec2(name_x, y + 5.5), &name);
            if show_meta {
                let meta = format!("{} · {}", category_name(e.category), engine_name(e.engine));
                let (meta, _) = fit_text(&self.draw_small, cx, &meta, room - name_w - 10.0);
                self.draw_small.color = color(p.secondary, 1.0);
                self.draw_small.draw_abs(cx, dvec2(name_x + name_w + 10.0, y + 7.0), &meta);
            }
            // The star.
            let fav = self.favourites.contains(&key);
            let sr = Rect { pos: dvec2(row.pos.x + row.size.x - 22.0, y + 3.0), size: dvec2(18.0, ROW - 8.0) };
            if fav || under || selected {
                self.draw_small.color = color(if fav { p.amber } else { p.dim }, 1.0);
                self.draw_small.draw_abs(cx, dvec2(sr.pos.x + 4.0, y + 6.0), if fav { "★" } else { "☆" });
            }
            let clip = (list.pos, list.pos + list.size);
            self.hit(row.clip(clip), Hit::Row(at));
            self.hit(sr.clip(clip), Hit::Star(i));
        }
        cx.end_turtle();
        // The scroll's place.
        if total > list.size.y {
            let h = (list.size.y * list.size.y / total).max(16.0);
            let t = self.scroll / (total - list.size.y);
            self.draw_shape.fill_round(cx, Rect { pos: dvec2(list.pos.x + list.size.x - 4.0, list.pos.y + t * (list.size.y - h)), size: dvec2(3.0, h) }, color(p.line_soft, 1.0), 1.5);
        }
        false
    }

    /// The selected entry: what it is, its settings, a kit's pads.
    fn draw_right(&mut self, cx: &mut Cx2d, p: &makepad_look::palette::Palette, r: Rect) {
        self.draw_shape.fill_round(cx, r, color(p.panel, 0.55), 0.0);
        self.draw_shape.fill_round(cx, Rect { pos: r.pos, size: dvec2(1.0, r.size.y) }, color(p.line_faint, 1.0), 0.0);
        let Some(i) = self.view.get(self.sel).copied() else { return };
        let Some(e) = self.entry(i).cloned() else { return };
        cx.begin_turtle(Walk::abs_rect(r), Layout::default().with_clip(true, true));
        let x = r.pos.x + 12.0;
        let w = r.size.x - 24.0;
        let mut y = r.pos.y + 10.0;
        let big = Rect { pos: dvec2(x, y), size: dvec2(w, 54.0) };
        self.draw_shape.edged_round(cx, big, color(p.well, 1.0), color(p.line_faint, 1.0), 1.0, R_CONTROL);
        self.draw_thumb(cx, p, &e, Rect { pos: big.pos + dvec2(6.0, 6.0), size: big.size - dvec2(12.0, 12.0) });
        y += 62.0;
        self.draw_title.color = color(p.text_bright, 1.0);
        let (name, _) = fit_text(&self.draw_title, cx, &e.choice.label, w);
        self.draw_title.draw_abs(cx, dvec2(x, y), &name);
        y += 18.0;
        self.draw_small.color = color(p.secondary, 1.0);
        let meta = format!("{} · {} · {}", category_name(e.category), engine_name(e.engine), e.pack);
        let (meta, _) = fit_text(&self.draw_small, cx, &meta, w);
        self.draw_small.draw_abs(cx, dvec2(x, y), &meta);
        y += 16.0;
        // What it is, wrapped.
        self.draw_text.color = color(p.text, 1.0);
        for line in wrap(&self.draw_text, cx, &e.about, w).into_iter().take(4) {
            self.draw_text.draw_abs(cx, dvec2(x, y), &line);
            y += 13.0;
        }
        y += 4.0;
        if !e.tags.is_empty() {
            self.draw_small.color = color(p.muted, 1.0);
            let tags: Vec<String> = e.tags.iter().take(8).map(|t| t.replace('_', " ")).collect();
            for line in wrap(&self.draw_small, cx, &tags.join(" · "), w).into_iter().take(2) {
                self.draw_small.draw_abs(cx, dvec2(x, y), &line);
                y += 12.0;
            }
            y += 4.0;
        }
        // A kit's voices: a pad each, played on a click.
        if let Thumb::Kit { slots } = e.thumb {
            self.draw_caps.color = color(p.muted, 1.0);
            self.draw_caps.draw_abs(cx, dvec2(x, y), "PADS  ·  CLICK TO PLAY");
            y += 12.0;
            let cols = 4.0;
            let pw = (w - 3.0 * (cols - 1.0)) / cols;
            for (s, name) in makepad_score_player::presets::DRUM_SLOTS.iter().enumerate() {
                let (c, rr) = ((s % 4) as f64, (s / 4) as f64);
                let pad = Rect { pos: dvec2(x + c * (pw + 3.0), y + rr * 21.0), size: dvec2(pw, 18.0) };
                let filled = slots & (1 << s) != 0;
                let under = self.mouse.is_some_and(|m| pad.contains(m));
                let on = self.voice == Some(s as u8) && filled;
                let down = self.pressed_pad == Some((i, *name));
                let face = p.pick(on, under && filled, if filled { p.control } else { p.well });
                let fill = if down { p.live_fill } else { face.fill };
                let edge = if under && filled { p.teal } else { face.edge };
                self.draw_shape.edged_round(cx, pad, color(fill, 1.0), color(edge, 1.0), 1.0, R_CONTROL);
                self.draw_caps.color = color(if down { p.on_live } else if filled { face.ink } else { p.dim }, 1.0);
                let (label, _) = fit_text(&self.draw_caps, cx, &name.replace('_', " ").to_uppercase(), pw - 3.0);
                let tw = advance(&self.draw_caps, cx, &label);
                self.draw_caps.draw_abs(cx, dvec2(pad.pos.x + (pad.size.x - tw) * 0.5, pad.pos.y + 5.0), &label);
                if filled {
                    self.hit(pad, Hit::Pad(i, name));
                }
            }
            y += 4.0 * 21.0 + 6.0;
        } else {
            // Its settings, as it will be written.
            self.draw_caps.color = color(p.muted, 1.0);
            self.draw_caps.draw_abs(cx, dvec2(x, y), "WRITES");
            y += 12.0;
            let fields: Vec<String> = e.choice.fields.iter().map(|(k, v)| format!("{k}: {v}")).collect();
            let code = format!("{}{{{}}}", e.choice.type_name, fields.join(" "));
            self.draw_small.color = color(p.text_soft, 1.0);
            for line in wrap(&self.draw_small, cx, &code, w).into_iter().take(3) {
                self.draw_small.draw_abs(cx, dvec2(x, y), &line);
                y += 12.0;
            }
            y += 6.0;
        }
        let bx = x;
        let a = self.button(cx, p, dvec2(bx, y), "▶ Audition", self.heard == Some(i), true, Hit::Audition(i));
        let s = self.button(cx, p, dvec2(a.pos.x + a.size.x + 4.0, y), "≈ Similar", matches!(self.source, Some(Source::Similar(_))), true, Hit::Similar(i));
        let fav = self.favourites.contains(&e.choice.key());
        self.button(cx, p, dvec2(s.pos.x + s.size.x + 4.0, y), if fav { "★" } else { "☆" }, fav, true, Hit::Star(i));
        cx.end_turtle();
    }

    /// The libraries not installed: a card each (what, its size and
    /// licence, Download; while it installs, where it stands and Stop).
    /// Returns where the next row goes.
    fn draw_libraries(&mut self, cx: &mut Cx2d, p: &makepad_look::palette::Palette, x: f64, mut y: f64, w: f64) -> f64 {
        if !synth::installs_libraries() {
            return y;
        }
        // Until each is installed, asked again as drawn (an install that
        // just ended shows at once; a few file checks).
        if self.libraries.iter().any(|l| !l.installed) {
            self.libraries = browse::libraries();
        }
        for lib in self.libraries.clone() {
            let status = synth::library_status(&lib.engine);
            if lib.installed && status.is_none() {
                continue;
            }
            // Short of height: a line, so the kinds of sound stay in view.
            if self.rect.size.y < 480.0 && status.is_none() {
                let on = self.licence_for.as_deref() == Some(lib.engine.as_str());
                let r = self.button(cx, p, dvec2(x, y), "Get", on, true, Hit::Library(LibraryHit::Download(lib.engine.clone())));
                self.draw_small.color = color(p.secondary, 1.0);
                let (title, _) = fit_text(&self.draw_small, cx, &lib.title, w - r.size.x - 6.0);
                self.draw_small.draw_abs(cx, dvec2(x + r.size.x + 6.0, y + 4.0), &title);
                self.cards.push(LibraryCard {
                    engine: lib.engine,
                    rect: Rect { pos: dvec2(x, y), size: dvec2(w, r.size.y) },
                    text: format!("{} not installed", lib.title),
                });
                y += r.size.y + 8.0;
                continue;
            }
            let title = wrap(&self.draw_text, cx, &format!("{} not installed", lib.title), w - 12.0);
            let size = wrap(&self.draw_small, cx, &format!("{:.0} MB · {}", lib.bytes as f64 / 1_000_000.0, lib.licence), w - 12.0);
            let note: Vec<String> = status.as_ref().filter(|s| !s.text.is_empty()).map(|s| wrap(&self.draw_small, cx, &s.text, w - 12.0).into_iter().take(3).collect()).unwrap_or_default();
            let h = 6.0 + 13.0 + title.len() as f64 * 13.0 + size.len() as f64 * 12.0 + 4.0 + if note.is_empty() { 0.0 } else { note.len() as f64 * 12.0 + 4.0 } + 28.0;
            let card = Rect { pos: dvec2(x - 2.0, y), size: dvec2(w + 4.0, h) };
            self.draw_shape.edged_round(cx, card, color(p.accent_wash, 0.6), color(p.accent, 0.6), 1.0, R_CONTROL);
            let said = [title.join(" "), size.join(" "), note.join(" ")].into_iter().filter(|t| !t.is_empty()).collect::<Vec<_>>().join(" · ");
            y += 6.0;
            self.draw_caps.color = color(p.muted, 1.0);
            self.draw_caps.draw_abs(cx, dvec2(x + 6.0, y), &lib.title.to_uppercase());
            y += 13.0;
            self.draw_text.color = color(p.text_bright, 1.0);
            for line in title {
                self.draw_text.draw_abs(cx, dvec2(x + 6.0, y), &line);
                y += 13.0;
            }
            self.draw_small.color = color(p.secondary, 1.0);
            for line in size {
                self.draw_small.draw_abs(cx, dvec2(x + 6.0, y + 1.0), &line);
                y += 12.0;
            }
            y += 4.0;
            if !note.is_empty() {
                self.draw_small.color = color(if status.as_ref().is_some_and(|s| s.busy) { p.info } else { p.amber }, 1.0);
                for line in note {
                    self.draw_small.draw_abs(cx, dvec2(x + 6.0, y), &line);
                    y += 12.0;
                }
                y += 4.0;
            }
            if let Some(hit) = LibraryHit::for_card(&lib, status.as_ref()) {
                let on = matches!(&hit, LibraryHit::Download(engine) if self.licence_for.as_ref() == Some(engine));
                self.button(cx, p, dvec2(x + 6.0, y), hit.part().1, on, true, Hit::Library(hit));
            } else {
                self.draw_small.color = color(p.muted, 1.0);
                self.draw_small.draw_abs(cx, dvec2(x + 6.0, y + 4.0), "it fills in here when done");
            }
            self.cards.push(LibraryCard { engine: lib.engine, rect: card, text: said });
            y += 28.0 + 8.0;
        }
        y
    }

    /// A library's licence before its download: what it is, its size, what
    /// the licence means, and Accept (the download starts) or Cancel.
    fn draw_licence(&mut self, cx: &mut Cx2d, p: &makepad_look::palette::Palette, r: Rect, engine: &str) {
        let Some(lib) = self.libraries.iter().find(|l| l.engine == engine).cloned() else {
            self.licence_for = None;
            return;
        };
        cx.begin_turtle(Walk::abs_rect(r), Layout::default().with_clip(true, true));
        let x = r.pos.x + 14.0;
        let w = r.size.x - 28.0;
        let mut y = r.pos.y + 12.0;
        self.draw_title.color = color(p.text_bright, 1.0);
        self.draw_title.draw_abs(cx, dvec2(x, y), &format!("Download the {}", lib.title.to_lowercase()));
        y += 20.0;
        self.draw_small.color = color(p.secondary, 1.0);
        self.draw_small.draw_abs(cx, dvec2(x, y), &format!("{} · {:.0} MB · licence {}", engine_name(&lib.engine), lib.bytes as f64 / 1_000_000.0, lib.licence));
        y += 18.0;
        self.draw_text.color = color(p.text, 1.0);
        let lines = wrap(&self.draw_text, cx, &lib.notice, w);
        let room = ((r.pos.y + r.size.y - y - 40.0) / 13.0).max(1.0) as usize;
        for line in lines.into_iter().take(room) {
            self.draw_text.draw_abs(cx, dvec2(x, y), &line);
            y += 13.0;
        }
        y += 10.0;
        let a = self.button(cx, p, dvec2(x, y), "Accept licence and download", true, true, Hit::Library(LibraryHit::Accept(lib.engine.clone())));
        self.button(cx, p, dvec2(a.pos.x + a.size.x + 6.0, y), "Cancel", false, true, Hit::Library(LibraryHit::Cancel));
        cx.end_turtle();
    }

    /// An entry's small picture in `r`.
    fn draw_thumb(&mut self, cx: &mut Cx2d, p: &makepad_look::palette::Palette, e: &Entry, r: Rect) {
        let ink = color(p.info, 0.95);
        let dot = |this: &mut Self, cx: &mut Cx2d, at: DVec2, c: Vec4f| this.draw_shape.fill_round(cx, Rect { pos: at - dvec2(0.75, 0.75), size: dvec2(1.5, 1.5) }, c, 0.0);
        let n = r.size.x.max(2.0) as usize;
        match &e.thumb {
            Thumb::Env { adsr, wave } => {
                let [a, d, s, rel] = *adsr;
                let total = (a + d + 0.3 + rel).max(1e-3);
                for i in 0..n {
                    let t = i as f32 / n as f32 * total;
                    let v = if t < a {
                        t / a.max(1e-4)
                    } else if t < a + d {
                        1.0 - (1.0 - s) * ((t - a) / d.max(1e-4))
                    } else if t < a + d + 0.3 {
                        s
                    } else {
                        s * (1.0 - ((t - a - d - 0.3) / rel.max(1e-4)).min(1.0))
                    };
                    // The wave inside the envelope.
                    let ph = i as f64 / n as f64 * 6.0;
                    let f = ph.fract();
                    let w = match wave {
                        0 => (ph * std::f64::consts::TAU).sin(),
                        1 => 1.0 - 4.0 * (f - 0.5).abs(),
                        3 | 4 => if f < 0.5 { 0.8 } else { -0.8 },
                        5 => (((ph * 37.0).sin() * 4375.85).fract() * 2.0 - 1.0) * 0.8,
                        _ => 1.0 - 2.0 * f,
                    };
                    let mid = r.pos.y + r.size.y * 0.5;
                    let amp = v as f64 * r.size.y * 0.48;
                    dot(self, cx, dvec2(r.pos.x + i as f64, mid - w * amp), color(p.info, 0.55));
                    dot(self, cx, dvec2(r.pos.x + i as f64, mid - amp), ink);
                }
            }
            Thumb::Table { partials } => {
                let mid = r.pos.y + r.size.y * 0.5;
                let norm: f32 = partials.iter().sum::<f32>().max(1e-3);
                for i in 0..n {
                    let ph = i as f32 / n as f32 * 2.0 * std::f32::consts::TAU;
                    let v: f32 = partials.iter().enumerate().map(|(h, a)| a * (ph * (h + 1) as f32).sin()).sum::<f32>() / norm * 1.6;
                    dot(self, cx, dvec2(r.pos.x + i as f64, mid - v.clamp(-1.0, 1.0) as f64 * r.size.y * 0.45), color(p.teal, 0.95));
                }
            }
            Thumb::Kit { slots } => {
                let (cols, rows) = (8.0, 2.0);
                let cw = r.size.x / cols;
                let ch = r.size.y / rows;
                for s in 0..16 {
                    let c = (s % 8) as f64;
                    let rr = (s / 8) as f64;
                    let on = slots & (1 << s) != 0;
                    self.draw_shape.fill_round(cx, Rect { pos: dvec2(r.pos.x + c * cw + 0.5, r.pos.y + rr * ch + 0.5), size: dvec2(cw - 1.0, ch - 1.0) }, color(if on { p.warm } else { p.edge_lo }, if on { 0.85 } else { 1.0 }), 1.0);
                }
            }
            Thumb::Mark => {
                // The category's initial in a quiet tile.
                self.draw_shape.edged_round(cx, r, color(p.raised, 1.0), color(p.line_faint, 1.0), 1.0, 3.0);
                let t: String = e.category.chars().take(4).collect::<String>().to_uppercase();
                self.draw_caps.color = color(p.muted, 1.0);
                let tw = advance(&self.draw_caps, cx, &t);
                self.draw_caps.draw_abs(cx, dvec2(r.pos.x + (r.size.x - tw) * 0.5, r.pos.y + (r.size.y - 8.0) * 0.5), &t);
            }
        }
    }
}

/// An engine as people call it.
fn engine_name(engine: &str) -> &str {
    match engine {
        "GM" => "General MIDI",
        "Mine" => "My instruments",
        "Drums" => "Drum kits",
        "Synth" => "Synths",
        "Morph" => "Wavetable synths",
        "Tandem" => "Patch library",
        "Shader" => "Shaders",
        "Voice" => "Voices",
        "Sampler" => "Samples",
        "Instrument" => "Instruments",
        e => e,
    }
}

/// A category as a person reads it.
fn category_name(category: &str) -> &str {
    match category {
        "bass" => "Bass",
        "lead" => "Leads",
        "pad" => "Pads",
        "keys" => "Keys",
        "pluck" => "Plucks",
        "bell" => "Bells",
        "strings" => "Strings",
        "brass" => "Brass",
        "woodwind" => "Woodwinds",
        "guitar" => "Guitars",
        "organ" => "Organs",
        "vocal" => "Voices and choirs",
        "drums" => "Drums",
        "perc" => "Percussion",
        "fx" => "Effects",
        "world" => "World",
        "sample" => "Samples",
        "other" => "Other",
        c => c,
    }
}

/// `text` broken into lines `width` wide.
fn wrap(draw: &DrawText, cx: &mut Cx2d, text: &str, width: f64) -> Vec<String> {
    let mut lines = Vec::new();
    let mut line = String::new();
    for word in text.split_whitespace() {
        let next = if line.is_empty() { word.to_string() } else { format!("{line} {word}") };
        if advance(draw, cx, &next) > width && !line.is_empty() {
            lines.push(std::mem::take(&mut line));
            line = word.to_string();
        } else {
            line = next;
        }
    }
    if !line.is_empty() {
        lines.push(line);
    }
    lines
}

/// What an [`InstrumentBrowser`] did, for its holder.
#[derive(Clone, Debug, Default)]
pub enum InstrumentBrowserAction {
    #[default]
    None,
    Close,
    /// Pop out (`true`) or dock back.
    Pop(bool),
}

/// The browser as a widget: a window's whole content, or a panel's.
#[derive(Script, ScriptHook, Widget)]
pub struct InstrumentBrowser {
    #[uid]
    uid: WidgetUid,
    #[walk]
    walk: Walk,
    #[redraw]
    #[live]
    draw_bg: DrawColor,
    #[live]
    pub browser: Browser,
    #[rust]
    next_frame: NextFrame,
    /// Held by a modal over the window: it has the keys while open, a press
    /// outside closes it, and it keeps a size to browse at.
    #[live(false)]
    modal: bool,
}

/// The most of a window a modal browser takes.
const MODAL_MAX: DVec2 = DVec2 { x: 1040.0, y: 680.0 };

impl InstrumentBrowser {
    /// Take the keys (its window came to the front).
    pub fn focus(&self, cx: &mut Cx) {
        cx.set_key_focus(self.draw_bg.area());
    }

    /// Bind it to `node` and open it.
    pub fn open(&mut self, cx: &mut Cx, node: &str, popped: bool) {
        self.browser.popped = popped;
        self.browser.open(node);
        self.redraw(cx);
    }
}

impl Widget for InstrumentBrowser {
    fn semantics_parts(&self, _cx: &Cx, out: &mut Vec<(u64, Option<u64>, a11y_tree::Node)>) {
        self.browser.semantics_parts(out);
    }

    fn handle_action(&mut self, cx: &mut Cx, request: &a11y_tree::ActionRequest, _scope: &mut Scope) -> a11y_tree::ActionResult {
        use a11y_tree::{ActionResult, Actions, NodeId};
        if request.node == NodeId::widget(self.uid.0)
            || !matches!(request.action, Actions::PRESS | Actions::SELECT | Actions::TOGGLE)
        {
            return ActionResult::Unhandled;
        }
        self.browser.a11y_action(cx, request).unwrap_or_else(|| {
            log!("InstrumentBrowser: no browser part for {:?}", request.node);
            ActionResult::Unsupported
        })
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, _scope: &mut Scope) {
        if self.next_frame.is_event(event).is_some() {
            if self.browser.tick() {
                self.next_frame = cx.new_next_frame();
            }
            self.redraw(cx);
        }
        // Keys only while it has the keys (its window's, a click on it).
        let keys = matches!(event, Event::KeyDown(_) | Event::KeyUp(_) | Event::TextInput(_));
        if keys && !self.modal && !cx.has_key_focus(self.draw_bg.area()) {
            return;
        }
        if let Event::MouseDown(e) = event {
            if self.browser.rect.contains(e.abs) {
                // The press is the browser's: held here, so the window
                // around it does not take the keys away with it.
                let _ = event.hits(cx, self.draw_bg.area());
                cx.set_key_focus_from_user(self.draw_bg.area());
            } else if !self.modal {
                return;
            }
        }
        let out = self.browser.handle_event(cx, event);
        if out.redraw {
            self.redraw(cx);
            self.next_frame = cx.new_next_frame();
        }
        // Closed or popping: its text input goes with it.
        if (out.close || out.pop.is_some()) && cx.has_key_focus(self.draw_bg.area()) {
            cx.hide_text_ime();
        }
        if out.close {
            cx.widget_action(self.uid, InstrumentBrowserAction::Close);
        }
        if let Some(pop) = out.pop {
            cx.widget_action(self.uid, InstrumentBrowserAction::Pop(pop));
        }
    }

    fn draw_walk(&mut self, cx: &mut Cx2d, _scope: &mut Scope, walk: Walk) -> DrawStep {
        let rect = cx.walk_turtle(walk);
        self.draw_bg.draw_abs(cx, rect);
        let rect = if self.modal {
            let size = dvec2(rect.size.x.min(MODAL_MAX.x), rect.size.y.min(MODAL_MAX.y));
            Rect { pos: rect.pos + (rect.size - size) * 0.5, size }
        } else {
            rect
        };
        if self.browser.draw(cx, rect) {
            self.next_frame = cx.new_next_frame();
        }
        // A modal takes the keys from its modal (which gives them to its
        // content as it opens), so typing reaches the search; until it has
        // them it looks again next frame.
        let keys = self.draw_bg.area();
        if self.modal && self.browser.is_open() && !cx.has_key_focus(keys) {
            cx.set_key_focus(keys);
            self.next_frame = cx.new_next_frame();
        }
        self.browser.raise_text_input(cx, keys);
        DrawStep::done()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_widgets::makepad_draw::cx_draw::CxDraw;
    use makepad_widgets::makepad_script::script;
    use makepad_widgets::test_cx;

    const SIZE: Vec2d = Vec2d { x: 1000.0, y: 560.0 };
    // A new index generation refreshes every browser's library list on its next draw.
    static INDEX_UPDATE: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// The widgets, the palette and the panel controls the browser draws with.
    fn register(vm: &mut ScriptVm) {
        makepad_widgets::script_mod(vm);
        makepad_look::palette::script_mod(vm);
        makepad_value_pickers::script_mod(vm);
        crate::script_mod(vm);
    }

    fn draw(cx: &mut Cx, pass: &DrawPass, list: &mut DrawList2d, root: &WidgetRef) {
        let event = DrawEvent::default();
        let mut draw = CxDraw::new(cx, &event);
        let mut cx2d = Cx2d::new(&mut draw);
        cx2d.begin_pass(pass, None);
        list.begin_always(&mut cx2d);
        cx2d.begin_root_turtle(SIZE, Layout::flow_down());
        root.draw_all(&mut cx2d, &mut Scope::empty());
        cx2d.end_pass_sized_turtle();
        list.end(&mut cx2d);
        cx2d.end_pass(pass);
    }

    /// The key focus asked for changes hands, as the platform does once an
    /// event's actions drain.
    fn settle(cx: &mut Cx, root: &WidgetRef) {
        let prev = cx.key_focus();
        cx.action(());
        cx.handle_actions();
        let focus = cx.key_focus();
        if focus != prev {
            root.handle_event(cx, &Event::KeyFocus(KeyFocusEvent { prev, focus }), &mut Scope::empty());
        }
    }

    /// Keys as a keyboard gives them: the press, its character as typed
    /// text only while the widget with the key focus has raised the text
    /// input (macOS: until then a press is a bare key), the release.
    fn type_keys(cx: &mut Cx, root: &WidgetRef, text: &str) {
        for c in text.chars() {
            let name = if c == ' ' { "Space".to_string() } else { format!("Key{}", c.to_ascii_uppercase()) };
            let key = KeyEvent { key_code: KeyCode::from_name(&name).unwrap(), ..Default::default() };
            root.handle_event(cx, &Event::KeyDown(key.clone()), &mut Scope::empty());
            if cx.text_input_has_focus() {
                let typed = TextInputEvent { input: c.to_string(), ..Default::default() };
                root.handle_event(cx, &Event::TextInput(typed), &mut Scope::empty());
            }
            root.handle_event(cx, &Event::KeyUp(key), &mut Scope::empty());
        }
    }

    #[test]
    fn instrument_browser_library_press_follows_its_key() {
        use a11y_tree::{mirror::Tree, ActionArg, ActionRequest, ActionResult, Actions, Node, NodeId, Role};
        use makepad_widgets::makepad_platform::a11y::snapshot_rect;

        let mut cx = Cx::new(Box::new(|cx, event| {
            if let Some(root) = cx.get_global_ref::<WidgetRef>().cloned() {
                root.handle_event(cx, event, &mut Scope::empty());
            }
        }));
        cx.init_cx_os();
        cx.with_vm(register);
        let root = cx.with_vm(|vm| {
            let value = vm.eval(script! { use mod.widgets.* InstrumentBrowser{} });
            WidgetRef::script_from_value(vm, value)
        });
        cx.set_global(root.clone());
        let owner = NodeId::widget(root.widget_uid().0);
        let window = WindowHandle::new(&mut cx);
        let window_id = window.window_id();
        let window_uid = WidgetUid::new();
        let pass = DrawPass::new(&mut cx);
        pass.set_size(&mut cx, SIZE);
        let mut list = DrawList2d::new(&mut cx);
        let mut tree = Tree::new();
        cx.a11y.set_consumers(a11y_tree::consumer::TEST);
        let mut publish = |cx: &mut Cx| {
            cx.a11y.begin_frame();
            let token = cx.a11y.begin_node(window_uid.0, None);
            cx.a11y.begin_window(window_id);
            draw(cx, &pass, &mut list, &root);
            cx.a11y.end_window();
            cx.a11y.end_node(token, Node { role: Role::Window, ..Default::default() }, Area::Empty);
            let mut a11y = std::mem::take(&mut cx.a11y);
            a11y.finish_frame(Area::Empty, |_| None, |area| snapshot_rect(&area, cx).map(semantic_rect),
                |_| None, |_, bytes| { tree.apply(a11y_tree::wire::decode_update(&bytes).unwrap()); });
            cx.a11y = a11y;
            // The mirror reparents parts when their host has no semantic role.
            tree.nodes.values().filter(|n| n.id != owner && cx.a11y.action_owner(n.id) == owner).map(|node| {
                let actions = if node.role == Role::Button { Actions::PRESS } else { Actions::empty() };
                assert_eq!(node.actions, actions, "only a library button offers PRESS: {}", node.name);
                (node.name.clone(), node.id)
            }).collect::<HashMap<_, _>>()
        };
        let act = |cx: &mut Cx, node, action| {
            cx.dispatch_a11y_action(window_id, ActionRequest { req: 1, node, action, arg: ActionArg::None });
            cx.take_platform_ops().into_iter().find_map(|op| match op {
                CxOsOp::A11yActionDone { req: 1, result, .. } => Some(ActionResult::from_u8(result)),
                _ => None,
            }).expect("the browser part request completed")
        };
        let prompt = || root.borrow::<InstrumentBrowser>().unwrap().browser.licence_for.clone();

        // Installed fixtures stay in the browser until their last status is cleared.
        let _index = INDEX_UPDATE.lock().unwrap_or_else(|error| error.into_inner());
        synth::set_installs_libraries(true);
        synth::set_library_status("Tandem", Some(Default::default()));
        synth::set_library_status("Sampler", Some(synth::LibraryStatus { busy: true, ..Default::default() }));
        let patch_title = {
            static EMPTY: Index = Index { entries: Vec::new() };
            let mut widget = root.borrow_mut::<InstrumentBrowser>().unwrap();
            widget.browser.open("lead");
            widget.browser.index = Some(&EMPTY);
            let mut patches = widget.browser.libraries.iter().find(|lib| lib.engine == "Tandem").unwrap().clone();
            patches.installed = true;
            let title = patches.title.clone();
            let kits = browse::Library { engine: "Sampler".into(), title: "Kits".into(), ..patches.clone() };
            widget.browser.libraries = vec![patches, kits];
            title
        };
        let card_id = |parts: &HashMap<String, NodeId>, title: &str| {
            parts.iter().find(|(name, _)| name.starts_with(title) && name.contains("not installed"))
                .map(|(_, id)| *id).unwrap_or_else(|| panic!("missing library card for {title}"))
        };
        let parts = publish(&mut cx);
        let download = *parts.get("Download").expect("the idle library publishes Download");
        let patches = card_id(&parts, &patch_title);
        let kits = card_id(&parts, "Kits");
        assert_ne!(patches, kits, "different engines publish distinct card IDs");
        assert_eq!(act(&mut cx, patches, Actions::PRESS), ActionResult::Unsupported, "a card refuses PRESS");

        root.borrow_mut::<InstrumentBrowser>().unwrap().browser.libraries.reverse();
        let parts = publish(&mut cx);
        assert_eq!(card_id(&parts, &patch_title), patches, "the patch card keeps its ID when moved second");
        assert_eq!(card_id(&parts, "Kits"), kits, "the kit card keeps its ID when moved first");

        synth::set_library_status("Sampler", None);
        let parts = publish(&mut cx);
        assert_eq!(card_id(&parts, &patch_title), patches, "filtering the first library preserves its neighbour's ID");
        assert!(!parts.values().any(|id| *id == kits), "the installed library's card leaves the tree");
        assert_eq!(act(&mut cx, kits, Actions::PRESS), ActionResult::NoSuchNode, "the removed card cannot be pressed");
        for verb in [Actions::SELECT, Actions::TOGGLE] {
            assert_eq!(act(&mut cx, download, verb), ActionResult::Unsupported, "Download refuses {verb:?}");
        }
        assert!(prompt().is_none(), "a card press and unsupported verbs leave the licence closed");
        root.borrow_mut::<InstrumentBrowser>().unwrap().browser.hits.reverse();
        assert_eq!(act(&mut cx, download, Actions::PRESS), ActionResult::Handled, "Download follows its key after hits move");
        assert_eq!(prompt().as_deref(), Some("Tandem"), "Download opens the licence for the keyed engine");

        let parts = publish(&mut cx);
        let cancel = *parts.get("Cancel").expect("the prompt publishes Cancel");
        assert!(parts.contains_key("Accept licence and download"), "the open prompt publishes Accept");
        assert_eq!(act(&mut cx, cancel, Actions::PRESS), ActionResult::Handled, "Cancel handles PRESS");
        assert!(prompt().is_none(), "Cancel closes the licence");
        assert_eq!(act(&mut cx, cancel, Actions::PRESS), ActionResult::Unsupported, "the dismissed prompt refuses its old Cancel before redraw");

        synth::set_library_status("Tandem", Some(synth::LibraryStatus { busy: true, stoppable: true, ..Default::default() }));
        assert_eq!(act(&mut cx, download, Actions::PRESS), ActionResult::Unsupported, "an old Download cannot act on a busy library before redraw");
        assert!(prompt().is_none(), "a stale Download leaves the licence closed");
        let parts = publish(&mut cx);
        let stop = parts.get("Stop").expect("a stoppable install publishes Stop");
        assert_ne!(*stop, download, "different operations on the same engine have different identities");
        assert!(!parts.contains_key("Download"), "a busy library withdraws Download");
        synth::set_library_status("Tandem", None);
        synth::set_installs_libraries(false);
    }

    /// Typing in the open browser (a track's, over the window) searches as
    /// it is typed: it takes the keys and raises the text input, so the
    /// letters arrive, and the list narrows to what they name, the name
    /// itself first.
    #[test]
    fn typing_searches_the_instruments() {
        test_cx::on_test_cx(|| {
            let mut pool = test_cx::checkout_test_cx(register);
            let cx: &mut Cx = &mut pool;
            {
                let _index = INDEX_UPDATE.lock().unwrap_or_else(|error| error.into_inner());
                browse::index_or_build();
            }
            let root = cx.with_vm(|vm| {
                let value = vm.eval(script! {
                    use mod.widgets.*
                    InstrumentBrowser{modal: true}
                });
                WidgetRef::script_from_value(vm, value)
            });
            let pass = DrawPass::new(cx);
            pass.set_size(cx, SIZE);
            let mut list = DrawList2d::new(cx);
            root.borrow_mut::<InstrumentBrowser>().unwrap().browser.open_on("", Some("keys"), None);
            draw(cx, &pass, &mut list, &root);
            settle(cx, &root);
            draw(cx, &pass, &mut list, &root);
            assert!(cx.text_input_has_focus(), "the open browser holds the keys and raised the text input");
            let all = root.borrow::<InstrumentBrowser>().unwrap().browser.view.len();
            type_keys(cx, &root, "fm bass");
            draw(cx, &pass, &mut list, &root);
            let w = root.borrow::<InstrumentBrowser>().unwrap();
            let b = &w.browser;
            assert_eq!(b.query, "fm bass", "the typed text is the search");
            assert!(!b.view.is_empty() && b.view.len() < all, "the list narrowed: {} of {all}", b.view.len());
            let words = ["fm".to_string(), "bass".to_string()];
            assert!(b.view.iter().all(|i| b.entry(*i).is_some_and(|e| e.matches(&words))), "every row names both words");
            assert_eq!(b.entry(b.view[0]).map(|e| e.choice.label.as_str()), Some("fm bass"), "the name typed comes first");
        });
    }
}
