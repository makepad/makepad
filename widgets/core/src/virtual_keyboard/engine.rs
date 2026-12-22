//! The virtual keyboard's state machine: a port of the Town phone keyboard's engine. It knows
//! no `Cx`: pointers and a clock go in, `VirtualKeyboardOutput`s come out, so every gesture is
//! tested with a virtual clock.
//!
//! The engine keeps an optimistic mirror of the field's `ImeTextState`, edited at once with each
//! output it emits, so rollover typing within one frame still sees the right auto-shift,
//! gravity, double space and correction undo. When the field syncs a new revision the mirror
//! takes it; only a state that differs from the mirror (the person moved the caret, pasted, or
//! the app set the text) counts as an outside change.
//!
//! Pointer coordinates are panel-local, like the `KeyRect`s (see `layout`).

use super::emoji::EMOJI_CATEGORIES;
use super::layout::{
    compute_docked_metrics, compute_metrics, default_layer, flick_direction, key_at, layout_emoji_panel, layout_layer,
    EmojiPanelLayout, FlickAction, FlickDir, KeyKind, KeyRect, KeyboardDock, KeyboardMetrics, Layer,
};
use super::predict::{InlineOffer, Predictor};
use crate::makepad_platform::event::{ImeAction, SafeAreaInsets};
use crate::makepad_platform::ime::{
    AutoCapitalize, AutoCorrect, ImeTextState, ImeVocabulary, InputMode, ReturnKeyType, TextInputConfig,
};
use unicode_segmentation::UnicodeSegmentation;

/// Holding a letter this long types its other character.
pub const LONG_MS: f64 = 350.0;
/// Holding the space bar still this long starts moving the caret.
pub const SPACE_HOLD_MS: f64 = 260.0;
/// Two presses of shift (or space) this close are a double tap.
pub const TWICE_MS: f64 = 350.0;
/// Backspace repeats after this long, every `REPEAT_MS`, and whole words every `WORD_MS`
/// once held `WORDS_AFTER_MS`.
pub const REPEAT_AFTER_MS: f64 = 400.0;
pub const REPEAT_MS: f64 = 80.0;
pub const WORDS_AFTER_MS: f64 = 700.0;
pub const WORD_MS: f64 = 120.0;
/// Finger travel for one step of the caret while the space bar is held.
pub const SCRUB_X: f64 = 9.0;
pub const SCRUB_Y: f64 = 20.0;
/// Travel that makes a flick of a press: up a letter, and along the space bar.
pub const FLICK_UP: f64 = 18.0;
pub const FLICK_SPACE: f64 = 16.0;
/// Further than this, a finger on the space bar no longer starts moving the caret.
pub const SPACE_STILL: f64 = 8.0;
/// Left off backspace: a word after this travel, then another each further step.
pub const SWIPE_AFTER: f64 = 16.0;
pub const SWIPE_WORD: f64 = 28.0;
/// Travel on the emoji grid that makes a press a scroll.
pub const EMOJI_SCROLL_AFTER: f64 = 8.0;
/// Key labels dim to this while the space bar moves the caret.
pub const TRACKING_LABEL_ALPHA: f32 = 0.25;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShiftState {
    Off,
    Once,
    Caps,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PanelMode {
    Keys,
    Emoji { category: usize, scroll_y: i32 },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VirtualKeyboardOutput {
    /// Typed text; replaces the selection.
    InsertText(String),
    /// Replace the characters `start_chars..end_chars` (char offsets). `replaced_text`: what the
    /// engine's mirror held there, so the host can check the range still holds it.
    ReplaceRange { start_chars: usize, end_chars: usize, text: String, replaced_text: Option<String> },
    /// A backspace, of a word when `word`; deletes the selection when there is one.
    Backspace { word: bool },
    /// Move the caret by characters and lines.
    MoveCaret { dx: i32, dy: i32 },
    Newline,
    Submit(ImeAction),
    Dismiss,
    Dictate,
    /// Paste the clipboard into the field (the host reads it).
    Paste,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Timer {
    Alt,
    SpaceHold,
    Repeat,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EmojiTarget {
    Abc,
    Backspace,
    Tab(usize),
    Grid { start_scroll: i32, scrolled: bool },
}

#[derive(Clone, Debug)]
struct Press {
    id: u64,
    origin: KeyRect,
    at: Option<KeyRect>,
    emoji: Option<EmojiTarget>,
    x: f64,
    y: f64,
    x0: f64,
    y0: f64,
    dir: FlickDir,
    words: u32,
    since: f64,
    alt: bool,
    flicked: bool,
    tracking: bool,
    timer: Option<(f64, Timer)>,
}

/// What a finger is doing, for drawing the key preview and the flick wheel.
#[derive(Clone, Copy, Debug)]
pub struct PressView {
    pub origin: KeyRect,
    pub at: Option<KeyRect>,
    pub dir: FlickDir,
    pub alt: bool,
    pub flicked: bool,
    pub tracking: bool,
}

/// The engine's copy of the field: its text and its selection in char offsets.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Mirror {
    text: String,
    start: usize,
    end: usize,
}

impl Mirror {
    fn byte(&self, chars: usize) -> usize {
        self.text.char_indices().nth(chars).map_or(self.text.len(), |(i, _)| i)
    }

    fn before(&self) -> &str {
        &self.text[..self.byte(self.start)]
    }

    fn collapsed(&self) -> bool {
        self.start == self.end
    }

    fn len(&self) -> usize {
        self.text.chars().count()
    }

    fn slice(&self, start: usize, end: usize) -> &str {
        &self.text[self.byte(start)..self.byte(end)]
    }
}

/// The correction a backspace takes back.
#[derive(Clone, Debug)]
struct Undo {
    original: String,
    replaced: String,
    end: usize,
}

/// A word a backspace put back, which the next space leaves alone.
#[derive(Clone, Debug)]
struct Kept {
    at: usize,
    word: String,
}

/// How an edit reaches the host.
#[derive(Clone, Copy)]
enum Emit {
    Insert,
    Range,
    Backspace(bool),
    Newline,
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '\''
}

/// A sentence starts here: at the start, after a new line, or after `.`, `!` or `?` and space.
fn sentence_start(before: &str) -> bool {
    if before.is_empty() || before.trim_end_matches([' ', '\t']).ends_with('\n') {
        return true;
    }
    let trimmed = before.trim_end_matches([' ', '\t', '\n']);
    trimmed.len() < before.len() && trimmed.ends_with(['.', '!', '?'])
}

/// A word, a space, and no sentence mark: a second space here ends the sentence.
fn double_space_ok(before: &str) -> bool {
    let mut rev = before.chars().rev();
    rev.next() == Some(' ') && rev.next().is_some_and(|c| !c.is_whitespace() && !".!?,;:".contains(c))
}

fn ends_nonspace_space(before: &str) -> bool {
    let mut rev = before.chars().rev();
    rev.next() == Some(' ') && rev.next().is_some_and(|c| !c.is_whitespace())
}

/// The word that ends `before`, when it follows the start, a space or an opening mark.
fn trailing_word(before: &str) -> Option<&str> {
    let start = before.char_indices().rev().take_while(|(_, c)| c.is_alphabetic() || *c == '\'').last()?.0;
    match before[..start].chars().next_back() {
        None => Some(&before[start..]),
        Some(c) if c.is_whitespace() || "([{\"".contains(c) => Some(&before[start..]),
        _ => None,
    }
}

/// What comes before a word that starts a sentence.
fn head_starts_sentence(head: &str) -> bool {
    let plain = |h: &str| {
        let trimmed = h.trim_end();
        h.is_empty() || h.ends_with('\n') || (trimmed.len() < h.len() && trimmed.ends_with(['.', '!', '?']))
    };
    plain(head)
        || head
            .chars()
            .next_back()
            .is_some_and(|c| "\"'([".contains(c) && plain(&head[..head.len() - c.len_utf8()]))
}

/// The characters a word backspace takes: the last word and the spaces after it, a new line,
/// or the spaces after a new line.
fn word_erase_chars(before: &str) -> usize {
    let spaces = before.chars().rev().take_while(|c| c.is_whitespace() && *c != '\n').count();
    let mut rest = before.chars().rev().skip(spaces).peekable();
    match rest.peek() {
        None => spaces,
        Some('\n') => spaces.max(1),
        Some(_) => spaces + rest.take_while(|c| !c.is_whitespace()).count(),
    }
}

/// The last character as a person sees it (an emoji is one), in chars.
fn last_grapheme_chars(before: &str) -> usize {
    before.graphemes(true).next_back().map_or(0, |g| g.chars().count())
}

/// The byte where the token before the caret starts: a word, perhaps after `@` or `#`.
fn token_start(before: &str) -> usize {
    let start = before.char_indices().rev().take_while(|(_, c)| is_word_char(*c)).last().map_or(before.len(), |(i, _)| i);
    match before[..start].chars().next_back() {
        Some(c @ ('@' | '#')) => start - c.len_utf8(),
        _ => start,
    }
}

/// The logical lines of a text as char ranges, broken at new lines.
fn lines(text: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut at = 0;
    for c in text.chars() {
        if c == '\n' {
            out.push((start, at));
            start = at + 1;
        }
        at += 1;
    }
    out.push((start, at));
    out
}

pub struct KeyboardEngine {
    layer: Layer,
    shift: ShiftState,
    by_hand: bool,
    last_shift_ms: f64,
    last_space_ms: f64,
    presses: Vec<Press>,
    undo: Option<Undo>,
    kept: Option<Kept>,
    predictor: Predictor,
    panel: PanelMode,
    metrics: KeyboardMetrics,
    keys: Vec<KeyRect>,
    config: TextInputConfig,
    text_snapshot: Option<Mirror>,
    text_revision: Option<u64>,
    viewport: (f64, f64, SafeAreaInsets, KeyboardDock),
    has_dictate: bool,
    now: f64,
    gravity_token: String,
    gravity: Option<[f32; 26]>,
    out: Vec<VirtualKeyboardOutput>,
}

impl Default for KeyboardEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl KeyboardEngine {
    pub fn new() -> Self {
        let viewport = (390.0, 844.0, SafeAreaInsets::default(), KeyboardDock::Bottom);
        let config = TextInputConfig::default();
        let metrics = compute_metrics(viewport.0, viewport.1, viewport.2, false);
        let keys = layout_layer(&metrics, Layer::Abc, config.soft_keyboard.input_mode, false);
        Self {
            layer: Layer::Abc,
            shift: ShiftState::Off,
            by_hand: false,
            last_shift_ms: f64::NEG_INFINITY,
            last_space_ms: f64::NEG_INFINITY,
            presses: Vec::new(),
            undo: None,
            kept: None,
            predictor: Predictor::new(),
            panel: PanelMode::Keys,
            metrics,
            keys,
            config,
            text_snapshot: None,
            text_revision: None,
            viewport,
            has_dictate: false,
            now: 0.0,
            gravity_token: String::new(),
            gravity: None,
            out: Vec::new(),
        }
    }

    // ---- what the renderer and the host read ----

    pub fn layer(&self) -> Layer {
        self.layer
    }

    pub fn shift(&self) -> ShiftState {
        self.shift
    }

    pub fn panel(&self) -> PanelMode {
        self.panel
    }

    pub fn keys(&self) -> &[KeyRect] {
        &self.keys
    }

    pub fn metrics(&self) -> &KeyboardMetrics {
        &self.metrics
    }

    pub fn config(&self) -> &TextInputConfig {
        &self.config
    }

    pub fn emoji_layout(&self) -> EmojiPanelLayout {
        layout_emoji_panel(&self.metrics, EMOJI_CATEGORIES.len())
    }

    /// The engine's copy of the field's text, when the field syncs it.
    pub fn text(&self) -> Option<&str> {
        self.text_snapshot.as_ref().map(|m| m.text.as_str())
    }

    /// The engine's copy of the field's selection, in char offsets.
    pub fn selection(&self) -> Option<(usize, usize)> {
        self.text_snapshot.as_ref().map(|m| (m.start, m.end))
    }

    /// True while a held space bar moves the caret.
    pub fn is_tracking(&self) -> bool {
        self.presses.iter().any(|p| p.tracking)
    }

    /// The opacity of key labels: dimmed while the space bar moves the caret.
    pub fn label_alpha(&self) -> f32 {
        if self.is_tracking() { TRACKING_LABEL_ALPHA } else { 1.0 }
    }

    pub fn press_views(&self) -> impl Iterator<Item = PressView> + '_ {
        self.presses.iter().filter(|p| p.emoji.is_none()).map(|p| PressView {
            origin: p.origin,
            at: p.at,
            dir: p.dir,
            alt: p.alt,
            flicked: p.flicked,
            tracking: p.tracking,
        })
    }

    pub fn set_has_dictate(&mut self, has_dictate: bool) {
        if self.has_dictate != has_dictate {
            self.has_dictate = has_dictate;
            self.relayout();
        }
    }

    pub fn set_layer(&mut self, layer: Layer) {
        self.to_layer(layer);
    }

    /// The keyboard was put away: fingers are forgotten and it opens on its keys next time.
    pub fn close(&mut self) {
        self.presses.clear();
        self.panel = PanelMode::Keys;
    }

    // ---- the field ----

    fn prose(&self) -> bool {
        !self.config.is_secure
            && !self.config.taints_autofill()
            && matches!(self.config.soft_keyboard.input_mode, InputMode::Text | InputMode::Search | InputMode::Ascii | InputMode::None)
    }

    /// Suggestions, corrections and gravity are on for this field.
    fn predicts(&self) -> bool {
        self.prose() && self.config.soft_keyboard.autocorrect != AutoCorrect::Disabled && !self.config.is_read_only
    }

    fn predictions_on(&self) -> bool {
        self.text_snapshot.is_some() && self.predicts()
    }

    fn capitalize_here(&self) -> bool {
        let Some(m) = &self.text_snapshot else { return false };
        if !self.prose() {
            return false;
        }
        let before = m.before();
        match self.config.soft_keyboard.autocapitalize {
            AutoCapitalize::None => false,
            AutoCapitalize::AllCharacters => true,
            AutoCapitalize::Words => before.chars().next_back().is_none_or(|c| c.is_whitespace()) || sentence_start(before),
            AutoCapitalize::Sentences => sentence_start(before),
        }
    }

    /// Takes the focused field's configuration, its synced text (when it syncs one) and the
    /// app's vocabulary.
    pub fn sync_context(&mut self, config: TextInputConfig, text: Option<&ImeTextState>, vocab: (&ImeVocabulary, u64)) {
        let mut relayout = false;
        if config != self.config {
            let to = default_layer(config.soft_keyboard.input_mode);
            if to != default_layer(self.config.soft_keyboard.input_mode) {
                self.layer = to;
            }
            self.config = config;
            self.close();
            relayout = true;
        }
        self.predictor.set_vocabulary(vocab.0, vocab.1);
        match text {
            None => {
                relayout |= self.text_snapshot.is_some();
                self.text_snapshot = None;
                self.text_revision = None;
            }
            Some(state) if Some(state.revision) != self.text_revision => {
                relayout |= self.text_snapshot.is_none();
                self.text_revision = Some(state.revision);
                let len = state.text.chars().count();
                let (a, b) = (state.selection.start.0.min(len), state.selection.end.0.min(len));
                let synced = Mirror { text: state.text.clone(), start: a.min(b), end: a.max(b) };
                // Our own edits coming back are no news; anything else moved under us.
                if self.text_snapshot.as_ref() != Some(&synced) {
                    self.text_snapshot = Some(synced);
                    self.refresh();
                }
            }
            Some(_) => {}
        }
        if relayout {
            self.relayout();
            self.refresh();
        }
    }

    /// The caret moved or the field changed from outside.
    fn refresh(&mut self) {
        if let (Some(u), Some(m)) = (&self.undo, &self.text_snapshot) {
            if m.start != u.end || m.end != u.end {
                self.undo = None;
            }
        }
        self.by_hand = false;
        self.auto_shift();
        self.gravity_token.clear();
        self.gravity = None;
    }

    pub fn resize(&mut self, viewport_w: f64, viewport_h: f64, safe: SafeAreaInsets, dock: KeyboardDock) {
        if self.viewport != (viewport_w, viewport_h, safe, dock) {
            self.viewport = (viewport_w, viewport_h, safe, dock);
            self.relayout();
        }
    }

    fn relayout(&mut self) {
        let (w, h, safe, dock) = self.viewport;
        self.metrics = compute_docked_metrics(w, h, safe, dock, self.predictions_on());
        self.keys = layout_layer(&self.metrics, self.layer, self.config.soft_keyboard.input_mode, self.has_dictate);
    }

    fn to_layer(&mut self, layer: Layer) {
        self.layer = layer;
        self.keys = layout_layer(&self.metrics, self.layer, self.config.soft_keyboard.input_mode, self.has_dictate);
    }

    // ---- predictions ----

    /// The byte range of the word before the caret, when the caret ends it.
    fn token_range(&self) -> Option<(usize, usize)> {
        let m = self.text_snapshot.as_ref()?;
        if !m.collapsed() {
            return None;
        }
        let end = m.byte(m.start);
        if m.text[end..].chars().next().is_some_and(is_word_char) {
            return None;
        }
        let start = token_start(&m.text[..end]);
        (start < end).then_some((start, end))
    }

    fn token(&self) -> &str {
        match (self.token_range(), &self.text_snapshot) {
            (Some((a, b)), Some(m)) => &m.text[a..b],
            _ => "",
        }
    }

    /// Up to three words for the word before the caret.
    pub fn suggestions(&self) -> Vec<String> {
        if !self.predictions_on() {
            return Vec::new();
        }
        let token = self.token();
        if token.is_empty() { Vec::new() } else { self.predictor.suggest(token, self.shift == ShiftState::Caps) }
    }

    /// What the field shows at the caret.
    pub fn inline_offer(&self) -> Option<InlineOffer> {
        InlineOffer::from_suggestions(self.token(), self.suggestions())
    }

    fn refresh_gravity(&mut self) {
        let wanted = if self.layer == Layer::Abc && self.predictions_on() { self.token_range() } else { None };
        let token = match (wanted, &self.text_snapshot) {
            (Some((a, b)), Some(m)) => &m.text[a..b],
            _ => "",
        };
        if token != self.gravity_token || (self.gravity.is_none() && !token.is_empty()) {
            self.gravity = (!token.is_empty()).then(|| self.predictor.next_letters(token));
            self.gravity_token.clear();
            self.gravity_token.push_str(token);
        }
    }

    fn hit(&mut self, x: f64, y: f64, gravity: bool) -> Option<KeyRect> {
        if gravity {
            self.refresh_gravity();
        }
        let weights = if gravity { self.gravity.as_ref() } else { None };
        key_at(&self.keys, &self.metrics, x, y, weights).map(|i| self.keys[i])
    }

    // ---- edits ----

    fn emit(&mut self, output: VirtualKeyboardOutput) {
        self.out.push(output);
    }

    /// Replaces `start..end` (chars) of the mirror and tells the host.
    fn replace(&mut self, start: usize, end: usize, text: &str, how: Emit) {
        self.undo = None;
        let mut replaced = None;
        if let Some(m) = &mut self.text_snapshot {
            let (a, b) = (m.byte(start), m.byte(end));
            replaced = Some(m.text[a..b].to_string());
            m.text.replace_range(a..b, text);
            m.start = start + text.chars().count();
            m.end = m.start;
        }
        let output = match how {
            Emit::Insert => VirtualKeyboardOutput::InsertText(text.to_string()),
            Emit::Range => VirtualKeyboardOutput::ReplaceRange {
                start_chars: start,
                end_chars: end,
                text: text.to_string(),
                replaced_text: replaced,
            },
            Emit::Backspace(word) => VirtualKeyboardOutput::Backspace { word },
            Emit::Newline => VirtualKeyboardOutput::Newline,
        };
        self.emit(output);
    }

    fn selection_or_end(&self) -> (usize, usize) {
        self.text_snapshot.as_ref().map_or((0, 0), |m| (m.start, m.end))
    }

    fn auto_shift(&mut self) {
        if self.shift == ShiftState::Caps || self.by_hand {
            return;
        }
        self.shift = if self.capitalize_here() { ShiftState::Once } else { ShiftState::Off };
    }

    fn insert_as(&mut self, text: &str, how: Emit) {
        if self.config.is_read_only || text.is_empty() {
            return;
        }
        let (start, end) = self.selection_or_end();
        self.replace(start, end, text, how);
        self.by_hand = false;
        self.auto_shift();
    }

    fn insert(&mut self, text: &str) {
        self.insert_as(text, Emit::Insert);
    }

    /// The first backspace after a correction puts back what was typed.
    fn revert(&mut self) -> bool {
        let (Some(u), Some(m)) = (&self.undo, &self.text_snapshot) else { return false };
        if m.start != u.end || m.end != u.end {
            return false;
        }
        let Some(start) = u.end.checked_sub(u.replaced.chars().count() + 1) else { return false };
        if m.slice(start, u.end).strip_suffix(' ') != Some(u.replaced.as_str()) {
            return false;
        }
        let (end, original) = (u.end, u.original.clone());
        self.replace(start, end, &original, Emit::Range);
        self.kept = Some(Kept { at: start, word: original });
        true
    }

    fn erase(&mut self, word: bool) {
        if self.config.is_read_only {
            return;
        }
        if !self.revert() {
            match &self.text_snapshot {
                Some(m) if !m.collapsed() => {
                    let (a, b) = (m.start, m.end);
                    self.replace(a, b, "", Emit::Backspace(word));
                }
                Some(m) if m.start > 0 => {
                    let before = m.before();
                    let count = if word { word_erase_chars(before) } else { last_grapheme_chars(before) };
                    let at = m.start;
                    self.replace(at - count, at, "", Emit::Backspace(word));
                }
                Some(_) => {}
                None => self.emit(VirtualKeyboardOutput::Backspace { word }),
            }
        }
        self.by_hand = false;
        self.auto_shift();
    }

    /// A second space soon after the first ends the sentence.
    fn space(&mut self) {
        let now = self.now;
        let twice = now - self.last_space_ms < TWICE_MS
            && self.prose()
            && !self.config.is_read_only
            && self.text_snapshot.as_ref().is_some_and(|m| m.collapsed() && double_space_ok(m.before()));
        if twice {
            self.last_space_ms = f64::NEG_INFINITY;
            let at = self.selection_or_end().0;
            self.replace(at - 1, at, ". ", Emit::Range);
            self.by_hand = false;
            self.auto_shift();
        } else {
            if !self.corrected() {
                self.insert(" ");
            }
            self.last_space_ms = now;
        }
    }

    /// A space after a word the dictionary lacks puts the likely one in its place.
    fn corrected(&mut self) -> bool {
        if !self.predictions_on() {
            return false;
        }
        let Some(m) = &self.text_snapshot else { return false };
        if !m.collapsed() {
            return false;
        }
        let at = m.start;
        let before = m.before();
        let Some(word) = trailing_word(before) else { return false };
        let word_chars = word.chars().count();
        if self.kept.as_ref().is_some_and(|k| k.at + word_chars == at && k.word == word) {
            return false;
        }
        let head = &before[..before.len() - word.len()];
        let fixed = self.predictor.correct(word, head_starts_sentence(head), self.shift == ShiftState::Caps);
        let Some(fixed) = fixed.filter(|f| f != word) else { return false };
        let original = word.to_string();
        self.replace(at - word_chars, at, &format!("{fixed} "), Emit::Range);
        let end = self.selection_or_end().0;
        self.undo = Some(Undo { original, replaced: fixed, end });
        self.by_hand = false;
        self.auto_shift();
        true
    }

    /// A tapped suggestion takes the word's place, with a space after it.
    pub fn choose_suggestion(&mut self, word: &str) -> Vec<VirtualKeyboardOutput> {
        self.choose(word);
        std::mem::take(&mut self.out)
    }

    fn choose(&mut self, text: &str) {
        if self.config.is_read_only {
            return;
        }
        let typed = self.token().chars().count();
        if typed == 0 {
            return;
        }
        let at = self.selection_or_end().0;
        self.replace(at - typed, at, &format!("{text} "), Emit::Range);
        self.last_space_ms = f64::NEG_INFINITY;
        self.by_hand = false;
        self.auto_shift();
    }

    /// A flicked comma or stop takes the place of the space before it, and brings its own.
    fn punctuate(&mut self, mark: &str) {
        self.last_space_ms = f64::NEG_INFINITY;
        let pull = !self.config.is_read_only
            && !self.config.is_secure
            && self.text_snapshot.as_ref().is_some_and(|m| m.collapsed() && ends_nonspace_space(m.before()));
        if pull {
            let at = self.selection_or_end().0;
            self.replace(at - 1, at, &format!("{mark} "), Emit::Range);
            self.by_hand = false;
            self.auto_shift();
        } else {
            self.insert(&format!("{mark} "));
        }
    }

    fn act(&mut self, action: FlickAction) {
        match action {
            FlickAction::Text(text) => self.insert(text),
            FlickAction::Punctuation(mark) => self.punctuate(mark),
            FlickAction::Hide => {
                self.panel = PanelMode::Keys;
                self.emit(VirtualKeyboardOutput::Dismiss);
            }
            FlickAction::Emoji => self.panel = PanelMode::Emoji { category: 0, scroll_y: 0 },
            FlickAction::Dictate => self.emit(VirtualKeyboardOutput::Dictate),
            FlickAction::Paste => self.emit(VirtualKeyboardOutput::Paste),
            FlickAction::Layer(layer, _) => self.to_layer(layer),
        }
    }

    // ---- the return key ----

    /// The field takes new lines from the return key by itself.
    fn return_is_newline(&self) -> bool {
        self.config.is_multiline
            && !self.config.submit_on_enter
            && matches!(self.config.soft_keyboard.return_key_type, ReturnKeyType::Default | ReturnKeyType::None)
    }

    /// The return key types a new line: the field's own, or because the person pressed shift
    /// themselves in a field that sends.
    pub fn returns_newline(&self) -> bool {
        self.return_is_newline() || (self.config.is_multiline && self.by_hand && self.shift != ShiftState::Off)
    }

    fn return_action(&self) -> (&'static str, ImeAction) {
        match self.config.soft_keyboard.return_key_type {
            ReturnKeyType::Send => ("Send", ImeAction::Send),
            ReturnKeyType::Search | ReturnKeyType::Google | ReturnKeyType::Yahoo => ("Search", ImeAction::Search),
            ReturnKeyType::Go | ReturnKeyType::Join | ReturnKeyType::Route | ReturnKeyType::Continue | ReturnKeyType::EmergencyCall => {
                ("Go", ImeAction::Go)
            }
            ReturnKeyType::Next => ("Next", ImeAction::Next),
            ReturnKeyType::Previous => ("Done", ImeAction::Previous),
            ReturnKeyType::Done | ReturnKeyType::Default | ReturnKeyType::None => ("Done", ImeAction::Done),
        }
    }

    /// The label the return key shows.
    pub fn return_key_label(&self) -> &'static str {
        if self.returns_newline() { "\u{21b5}" } else { self.return_action().0 }
    }

    fn enter(&mut self) {
        if !self.returns_newline() {
            let action = self.return_action().1;
            self.emit(VirtualKeyboardOutput::Submit(action));
            return;
        }
        self.by_hand = false;
        if self.shift == ShiftState::Once {
            self.shift = ShiftState::Off;
        }
        self.insert_as("\n", Emit::Newline);
    }

    // ---- caret scrub ----

    fn scrub(&mut self, p: &mut Press, x: f64, y: f64) {
        let across = ((x - p.x) / SCRUB_X).trunc() as i32;
        let down = ((y - p.y) / SCRUB_Y).trunc() as i32;
        if across == 0 && down == 0 {
            return;
        }
        if let Some(m) = &mut self.text_snapshot {
            let len = m.len() as i64;
            let mut at = m.start as i64;
            if across != 0 {
                at = (at + across as i64).clamp(0, len);
            }
            if down != 0 {
                let rows = lines(&m.text);
                let at_u = at as usize;
                let row = rows.iter().rposition(|r| r.0 <= at_u).unwrap_or(0);
                let target = rows[(row as i64 + down as i64).clamp(0, rows.len() as i64 - 1) as usize];
                at = (target.0 + (at_u - rows[row].0).min(target.1 - target.0)) as i64;
            }
            m.start = at as usize;
            m.end = m.start;
        }
        p.x += across as f64 * SCRUB_X;
        p.y += down as f64 * SCRUB_Y;
        self.emit(VirtualKeyboardOutput::MoveCaret { dx: across, dy: down });
        self.undo = None;
        self.by_hand = false;
        self.auto_shift();
    }

    // ---- presses ----

    fn wait(&self, p: &mut Press, ms: f64, timer: Timer) {
        p.timer = Some((self.now + ms, timer));
    }

    /// What holding the key under a finger does.
    fn arm(&self, p: &mut Press) {
        p.timer = None;
        p.alt = false;
        match p.at.map(|k| k.kind) {
            Some(KeyKind::Char { alt: Some(_), .. }) => self.wait(p, LONG_MS, Timer::Alt),
            Some(KeyKind::Space) => self.wait(p, SPACE_HOLD_MS, Timer::SpaceHold),
            _ => {}
        }
    }

    /// Presses that type as they lift; the next key down types the one still held.
    fn rolls(p: &Press) -> bool {
        p.emoji.is_none() && matches!(p.origin.kind, KeyKind::Char { .. } | KeyKind::Space | KeyKind::Flick { .. })
    }

    fn typed(&self, value: &'static str) -> String {
        if self.shift == ShiftState::Off { value.to_string() } else { value.to_uppercase() }
    }

    fn finish(&mut self, p: Press) {
        if let Some(target) = p.emoji {
            self.emoji_finish(&p, target);
            return;
        }
        if p.tracking {
            return;
        }
        let Some(at) = p.at else { return };
        match at.kind {
            KeyKind::Flick { .. } => {
                if let Some(action) = at.kind.flick_action(p.dir) {
                    self.act(action);
                }
            }
            KeyKind::Return => self.enter(),
            KeyKind::Space => {
                let pick = if p.flicked { self.inline_offer().and_then(|o| o.primary().map(str::to_string)) } else { None };
                match pick {
                    Some(pick) => self.choose(&pick),
                    None => self.space(),
                }
            }
            KeyKind::Char { value, alt } => {
                self.last_space_ms = f64::NEG_INFINITY;
                if p.alt || p.flicked {
                    if let Some(alt) = alt {
                        self.insert(alt);
                    }
                } else {
                    let text = self.typed(value);
                    self.insert(&text);
                }
            }
            _ => {}
        }
    }

    fn new_press(&self, id: u64, origin: KeyRect, x: f64, y: f64) -> Press {
        Press {
            id,
            origin,
            at: Some(origin),
            emoji: None,
            x,
            y,
            x0: x,
            y0: y,
            dir: FlickDir::Center,
            words: 0,
            since: self.now,
            alt: false,
            flicked: false,
            tracking: false,
            timer: None,
        }
    }

    fn press(&mut self, id: u64, found: KeyRect, x: f64, y: f64) {
        let mut p = self.new_press(id, found, x, y);
        match found.kind {
            KeyKind::Shift => {
                let twice = p.since - self.last_shift_ms < TWICE_MS && self.shift != ShiftState::Caps;
                // A press on a capital the sentence chose makes it the person's own.
                if twice {
                    self.shift = ShiftState::Caps;
                } else if self.shift == ShiftState::Off {
                    self.shift = ShiftState::Once;
                } else if self.shift == ShiftState::Caps || self.by_hand {
                    self.shift = ShiftState::Off;
                }
                self.last_shift_ms = if twice { f64::NEG_INFINITY } else { p.since };
                self.by_hand = true;
            }
            KeyKind::Layer { to, .. } => self.to_layer(to),
            KeyKind::Backspace => {
                self.erase(false);
                self.wait(&mut p, REPEAT_AFTER_MS, Timer::Repeat);
            }
            _ => self.arm(&mut p),
        }
        self.presses.push(p);
    }

    fn move_press(&mut self, p: &mut Press, x: f64, y: f64) {
        if let Some(target) = p.emoji {
            self.emoji_move(p, target, x, y);
            return;
        }
        let (dx, dy) = (x - p.x0, y - p.y0);
        if p.tracking {
            self.scrub(p, x, y);
            return;
        }
        let slides_to = |k: &KeyRect| matches!(k.kind, KeyKind::Char { .. } | KeyKind::Space);
        let same = |a: Option<KeyRect>, b: Option<KeyRect>| match (a, b) {
            (Some(a), Some(b)) => a.same_key(&b),
            (None, None) => true,
            _ => false,
        };
        match p.origin.kind {
            KeyKind::Flick { .. } => p.dir = flick_direction(dx, dy),
            KeyKind::Return => {
                p.at = self.hit(x, y, false).filter(|k| k.same_key(&p.origin)).map(|_| p.origin);
            }
            KeyKind::Backspace => {
                // Dragged left, backspace takes a whole word, and another each step on.
                let words = if dx < -SWIPE_AFTER { 1 + ((-dx - SWIPE_AFTER) / SWIPE_WORD).floor() as u32 } else { 0 };
                if words > p.words {
                    p.timer = None;
                    while p.words < words {
                        self.erase(true);
                        p.words += 1;
                    }
                } else if self.hit(x, y, false).is_none() {
                    p.timer = None;
                }
            }
            KeyKind::Space => {
                if p.flicked {
                    return;
                }
                if dx.abs() >= FLICK_SPACE && dx.abs() >= dy.abs() {
                    p.flicked = true;
                    p.at = Some(p.origin);
                    p.timer = None;
                } else {
                    // Only a stationary space hold starts moving the caret.
                    if dx.hypot(dy) > SPACE_STILL {
                        p.timer = None;
                    }
                    let at = self.hit(x, y, true).filter(slides_to);
                    if same(at, p.at) {
                        return;
                    }
                    p.at = at;
                    p.x = x;
                    p.y = y;
                    if matches!(at.map(|k| k.kind), Some(KeyKind::Char { .. })) {
                        self.arm(p);
                    } else {
                        p.timer = None;
                    }
                }
            }
            KeyKind::Char { alt, .. } => {
                // Up off a letter is its other character, wherever the finger ends up.
                if alt.is_some() && dy < -FLICK_UP && dy.abs() > dx.abs() {
                    p.flicked = true;
                    p.at = Some(p.origin);
                    p.timer = None;
                } else {
                    // Otherwise the finger may slide to a neighbour before it lifts.
                    let at = self.hit(x, y, true).filter(slides_to);
                    if same(at, p.at) && !p.flicked {
                        return;
                    }
                    p.flicked = false;
                    p.at = at;
                    p.x = x;
                    p.y = y;
                    self.arm(p);
                }
            }
            _ => {}
        }
    }

    // ---- the emoji panel ----

    fn emoji_down(&mut self, id: u64, x: f64, y: f64) {
        let PanelMode::Emoji { scroll_y, .. } = self.panel else { return };
        let layout = self.emoji_layout();
        let target = if layout.abc.contains(x, y) {
            EmojiTarget::Abc
        } else if layout.backspace.contains(x, y) {
            EmojiTarget::Backspace
        } else if let Some(i) = layout.tabs.iter().position(|t| t.contains(x, y)) {
            EmojiTarget::Tab(i)
        } else if layout.grid.contains(x, y) {
            EmojiTarget::Grid { start_scroll: scroll_y, scrolled: false }
        } else {
            return;
        };
        let origin = KeyRect {
            kind: KeyKind::Backspace,
            row: 3,
            x: layout.backspace.x,
            y: layout.backspace.y,
            w: layout.backspace.w,
            h: layout.backspace.h,
        };
        let mut p = self.new_press(id, origin, x, y);
        p.emoji = Some(target);
        if target == EmojiTarget::Backspace {
            self.erase(false);
            self.wait(&mut p, REPEAT_AFTER_MS, Timer::Repeat);
        }
        self.presses.push(p);
    }

    fn emoji_move(&mut self, p: &mut Press, target: EmojiTarget, x: f64, y: f64) {
        p.x = x;
        p.y = y;
        let EmojiTarget::Grid { start_scroll, scrolled } = target else { return };
        let PanelMode::Emoji { category, .. } = self.panel else { return };
        let dy = y - p.y0;
        if scrolled || dy.abs() > EMOJI_SCROLL_AFTER {
            p.emoji = Some(EmojiTarget::Grid { start_scroll, scrolled: true });
            let count = EMOJI_CATEGORIES[category].emojis.len();
            let max = self.emoji_layout().max_scroll(count);
            let scroll_y = (start_scroll as f64 - dy).clamp(0.0, max).round() as i32;
            self.panel = PanelMode::Emoji { category, scroll_y };
        }
    }

    fn emoji_finish(&mut self, p: &Press, target: EmojiTarget) {
        let PanelMode::Emoji { category, scroll_y } = self.panel else { return };
        let layout = self.emoji_layout();
        match target {
            EmojiTarget::Abc if layout.abc.contains(p.x, p.y) => {
                self.panel = PanelMode::Keys;
                self.to_layer(default_layer(self.config.soft_keyboard.input_mode));
            }
            EmojiTarget::Tab(i) if layout.tabs[i].contains(p.x, p.y) => {
                self.panel = PanelMode::Emoji { category: i, scroll_y: 0 };
            }
            EmojiTarget::Grid { scrolled: false, .. } => {
                let emojis = EMOJI_CATEGORIES[category].emojis;
                let scroll = scroll_y as f64;
                if let Some(cell) = layout.cell_at(p.x0, p.y0, scroll, emojis.len()) {
                    if layout.cell_at(p.x, p.y, scroll, emojis.len()) == Some(cell) {
                        self.insert(emojis[cell]);
                    }
                }
            }
            _ => {}
        }
    }

    // ---- pointers and the clock ----

    /// Runs the timers due by `now`, each at its own time.
    fn run_timers(&mut self, now: f64) {
        loop {
            let due = self
                .presses
                .iter()
                .enumerate()
                .filter_map(|(i, p)| p.timer.filter(|(t, _)| *t <= now).map(|(t, _)| (i, t)))
                .min_by(|a, b| a.1.total_cmp(&b.1));
            let Some((i, t)) = due else { break };
            let mut p = self.presses.remove(i);
            let kind = p.timer.take().map(|(_, k)| k);
            self.now = t;
            match kind {
                Some(Timer::Alt) => p.alt = true,
                Some(Timer::SpaceHold) => p.tracking = true,
                Some(Timer::Repeat) => {
                    let words = t - p.since >= WORDS_AFTER_MS;
                    self.erase(words);
                    p.timer = Some((t + if words { WORD_MS } else { REPEAT_MS }, Timer::Repeat));
                }
                None => {}
            }
            self.presses.insert(i, p);
        }
        self.now = now;
    }

    fn take_out(&mut self) -> Vec<VirtualKeyboardOutput> {
        std::mem::take(&mut self.out)
    }

    pub fn pointer_down(&mut self, id: u64, x: f64, y: f64, now_ms: f64) -> Vec<VirtualKeyboardOutput> {
        self.run_timers(now_ms);
        self.presses.retain(|p| p.id != id);
        if matches!(self.panel, PanelMode::Emoji { .. }) {
            self.emoji_down(id, x, y);
            return self.take_out();
        }
        if self.hit(x, y, true).is_none() {
            return self.take_out();
        }
        // Two thumbs overlap: the earlier key types now.
        let mut i = 0;
        while i < self.presses.len() {
            if Self::rolls(&self.presses[i]) && !self.presses[i].tracking {
                let p = self.presses.remove(i);
                self.finish(p);
            } else {
                i += 1;
            }
        }
        // The earlier key may have changed the layer, or opened a panel, under this finger.
        if self.panel == PanelMode::Keys {
            if let Some(found) = self.hit(x, y, true) {
                self.press(id, found, x, y);
            }
        }
        self.take_out()
    }

    pub fn pointer_move(&mut self, id: u64, x: f64, y: f64, now_ms: f64) -> Vec<VirtualKeyboardOutput> {
        self.run_timers(now_ms);
        if let Some(i) = self.presses.iter().position(|p| p.id == id) {
            let mut p = self.presses.remove(i);
            self.move_press(&mut p, x, y);
            self.presses.insert(i, p);
        }
        self.take_out()
    }

    /// A finger lifts, at a place when the platform gave one.
    pub fn pointer_up(&mut self, id: u64, x: Option<f64>, y: Option<f64>, now_ms: f64) -> Vec<VirtualKeyboardOutput> {
        self.run_timers(now_ms);
        if let Some(i) = self.presses.iter().position(|p| p.id == id) {
            let mut p = self.presses.remove(i);
            if let (Some(x), Some(y)) = (x, y) {
                self.move_press(&mut p, x, y);
            }
            p.timer = None;
            self.finish(p);
        }
        self.take_out()
    }

    pub fn pointer_cancel(&mut self, id: u64) {
        self.presses.retain(|p| p.id != id);
    }

    /// Runs the hold, repeat and caret timers due by `now_ms`.
    pub fn tick(&mut self, now_ms: f64) -> Vec<VirtualKeyboardOutput> {
        self.run_timers(now_ms);
        self.take_out()
    }

    /// How long until the next timer is due, when one is set.
    pub fn next_timer_ms(&self, now_ms: f64) -> Option<f64> {
        self.presses.iter().filter_map(|p| p.timer.map(|(t, _)| (t - now_ms).max(0.0))).min_by(|a, b| a.total_cmp(b))
    }
}
