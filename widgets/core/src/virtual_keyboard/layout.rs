//! Pure geometry of the renderstack virtual keyboard: responsive metrics, the key tables of
//! each layer, the emoji panel's places, and gravity-weighted hit testing.
//!
//! All coordinates are panel-local points: `x` from the viewport's left edge, `y` from the top
//! of the keyboard panel (the suggestion strip, when there is one, is at `y = 0`, or below the
//! band the panel covers under a fold: [`KeyboardMetrics::strip_top`]).

use crate::makepad_platform::{
    display_context::{FoldHinge, FoldHingeOrientation},
    ime::InputMode,
    SafeAreaInsets,
};

/// The key grid's spacing, from the Town phone keyboard.
pub const GAP: f64 = 5.0;
pub const PAD_X: f64 = 3.0;
/// How much a likely next letter narrows the distance to its key.
pub const GRAVITY: f64 = 0.25;
/// Travel that turns a press on a flick key into a flick.
pub const FLICK: f64 = 14.0;
/// The widest the key track gets; wider safe spans centre it.
pub const MAX_KEYBOARD_WIDTH: f64 = 680.0;
/// The widest the key track gets under a fold's crease: a foldable bent into a small laptop
/// spreads its keys like a laptop's.
pub const MAX_DOCKED_KEYBOARD_WIDTH: f64 = 840.0;
/// The tallest key row under a crease.
pub const MAX_DOCKED_ROW_HEIGHT: f64 = 54.0;
/// The share of the segment under a crease the keyboard grows into.
pub const DOCKED_SEGMENT_SHARE: f64 = 0.72;
/// Below this height a viewport wider than tall is a phone on its side.
pub const LANDSCAPE_MAX_HEIGHT: f64 = 460.0;
/// The most of a landscape viewport's height the whole keyboard may take.
pub const LANDSCAPE_MAX_SHARE: f64 = 0.46;
/// The least width of one emoji cell.
pub const EMOJI_MIN_CELL: f64 = 44.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Layer {
    Abc,
    Num,
    Sym,
    NumericPad,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FlickDir {
    Center,
    Left,
    Up,
    Right,
    Down,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlickAction {
    Text(&'static str),
    Punctuation(&'static str),
    Layer(Layer, &'static str),
    Hide,
    Emoji,
    Dictate,
    /// The clipboard's text into the field, as the platform's own Paste.
    Paste,
}

impl FlickAction {
    /// What the flick wheel shows for this action.
    pub fn label(&self) -> &'static str {
        match self {
            FlickAction::Text(text) | FlickAction::Punctuation(text) => text,
            FlickAction::Layer(_, label) => label,
            FlickAction::Hide => "\u{2304} Hide",
            FlickAction::Emoji => "\u{1F600}",
            FlickAction::Dictate => "\u{1F3A4}",
            FlickAction::Paste => "\u{1F4CB} Paste",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyKind {
    Char { value: &'static str, alt: Option<&'static str> },
    Shift,
    Backspace,
    Layer { to: Layer, label: &'static str },
    Flick {
        label: &'static str,
        hint: &'static str,
        teal: bool,
        center: FlickAction,
        left: Option<FlickAction>,
        up: Option<FlickAction>,
        right: Option<FlickAction>,
        down: Option<FlickAction>,
    },
    Space,
    Return,
}

impl KeyKind {
    /// A flick key's action for a direction; a direction without one acts as the centre.
    pub fn flick_action(&self, dir: FlickDir) -> Option<FlickAction> {
        match *self {
            KeyKind::Flick { center, left, up, right, down, .. } => Some(
                match dir {
                    FlickDir::Center => None,
                    FlickDir::Left => left,
                    FlickDir::Up => up,
                    FlickDir::Right => right,
                    FlickDir::Down => down,
                }
                .unwrap_or(center),
            ),
            _ => None,
        }
    }

    /// A flick key's action for a direction, without falling back to the centre.
    pub fn flick_slot(&self, dir: FlickDir) -> Option<FlickAction> {
        match *self {
            KeyKind::Flick { center, left, up, right, down, .. } => match dir {
                FlickDir::Center => Some(center),
                FlickDir::Left => left,
                FlickDir::Up => up,
                FlickDir::Right => right,
                FlickDir::Down => down,
            },
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct KeyRect {
    pub kind: KeyKind,
    pub row: u8,
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl KeyRect {
    pub fn center(&self) -> (f64, f64) {
        (self.x + self.w / 2.0, self.y + self.h / 2.0)
    }

    pub fn contains(&self, x: f64, y: f64) -> bool {
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }

    /// The same key of the same layout (keys are rebuilt on a layer change).
    pub fn same_key(&self, other: &KeyRect) -> bool {
        self.kind == other.kind && self.row == other.row && self.x == other.x && self.y == other.y
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct KeyboardMetrics {
    pub viewport_width: f64,
    pub viewport_height: f64,
    pub keyboard_width: f64,
    pub origin_x: f64,
    pub row_height: f64,
    pub gap: f64,
    pub pad_x: f64,
    pub pad_top: f64,
    pub pad_bottom: f64,
    pub suggestion_height: f64,
    pub keys_height: f64,
    /// Backdrop above the strip: docked under a fold, the crease and what of the segment below
    /// it the keys leave, so the panel reaches up to the crease and no key sits in it; 0 at
    /// the bottom of a flat screen.
    pub cover_height: f64,
    /// The whole panel, `cover_height` included: the height the keyboard reports.
    pub total_height: f64,
}

impl KeyboardMetrics {
    /// The top of the suggestion strip, panel-local.
    pub fn strip_top(&self) -> f64 {
        self.cover_height
    }

    /// The top of the first key row, panel-local.
    pub fn keys_top(&self) -> f64 {
        self.cover_height + self.suggestion_height + self.pad_top
    }

    /// The top of key row `row`, panel-local.
    pub fn row_top(&self, row: usize) -> f64 {
        self.keys_top() + row as f64 * (self.row_height + self.gap)
    }

    /// The width of one letter key on the ten-key rows.
    pub fn unit(&self) -> f64 {
        (self.keyboard_width - 2.0 * self.pad_x - 9.0 * self.gap) / 10.0
    }
}

fn finite(v: f64) -> f64 {
    if v.is_finite() { v.max(0.0) } else { 0.0 }
}

/// The keyboard's size for a viewport. Portrait (and any viewport at least
/// `LANDSCAPE_MAX_HEIGHT` tall) uses rows of `6.2 %` of the height clamped to 38..46 pt; a
/// landscape phone uses compact rows of `9.5 %` clamped to 30..38 pt, shrunk further (never
/// below 30 pt) so the whole keyboard stays within `LANDSCAPE_MAX_SHARE` of the height. The key
/// track is at most `MAX_KEYBOARD_WIDTH` wide, centred in the safe span between `safe.left` and
/// `safe.right` (a phone on its side keeps its keys clear of the camera cutout). `safe.bottom`
/// (the home indicator) is added below the keys.
pub fn compute_metrics(viewport_w: f64, viewport_h: f64, safe: SafeAreaInsets, has_suggestions: bool) -> KeyboardMetrics {
    let viewport_width = finite(viewport_w);
    let viewport_height = finite(viewport_h);
    let safe_bottom = finite(safe.bottom);
    let (keyboard_width, origin_x) = key_track(viewport_width, safe, MAX_KEYBOARD_WIDTH);
    let landscape = viewport_height < LANDSCAPE_MAX_HEIGHT && viewport_width > viewport_height;
    let (gap, pad_top, pad_bottom, suggestion_height, row_height) = if landscape {
        let (gap, pad_top, pad_bottom) = (4.0, 4.0, 4.0 + safe_bottom);
        let suggestion_height = if has_suggestions { 26.0 } else { 0.0 };
        let fit = (viewport_height * LANDSCAPE_MAX_SHARE - suggestion_height - pad_top - pad_bottom - 3.0 * gap) / 4.0;
        let row = (viewport_height * 0.095).clamp(30.0, 38.0).min(fit).max(30.0);
        (gap, pad_top, pad_bottom, suggestion_height, row)
    } else {
        let suggestion_height = if has_suggestions { 30.0 } else { 0.0 };
        (GAP, 6.0, 6.0 + safe_bottom, suggestion_height, (viewport_height * 0.062).clamp(38.0, 46.0))
    };
    let keys_height = 4.0 * row_height + 3.0 * gap;
    KeyboardMetrics {
        viewport_width,
        viewport_height,
        keyboard_width,
        origin_x,
        row_height,
        gap,
        pad_x: PAD_X,
        pad_top,
        pad_bottom,
        suggestion_height,
        keys_height,
        cover_height: 0.0,
        total_height: suggestion_height + pad_top + keys_height + pad_bottom,
    }
}

/// The key track's width and left edge: at most `max_width`, centred in the safe span between
/// `safe.left` and `safe.right`.
fn key_track(viewport_width: f64, safe: SafeAreaInsets, max_width: f64) -> (f64, f64) {
    let safe_left = finite(safe.left).min(viewport_width);
    let span = (viewport_width - safe_left - finite(safe.right)).max(0.0);
    let width = span.min(max_width);
    (width, safe_left + (span - width) / 2.0)
}

/// Where the keyboard sits in the viewport.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum KeyboardDock {
    /// Along the bottom edge.
    #[default]
    Bottom,
    /// In the bottom segment of a foldable bent along a horizontal crease (tabletop, a small
    /// laptop), with the crease's top and the segment's top from the viewport's top.
    BelowCrease { crease_top: f64, segment_top: f64 },
}

impl KeyboardDock {
    /// Below a window's fold when its crease runs across, at the bottom otherwise.
    pub fn for_hinge(hinge: Option<FoldHinge>) -> Self {
        match hinge {
            Some(hinge) if hinge.orientation == FoldHingeOrientation::Horizontal => KeyboardDock::BelowCrease {
                crease_top: hinge.first.pos.y + hinge.first.size.y,
                segment_top: hinge.second.pos.y,
            },
            _ => KeyboardDock::Bottom,
        }
    }
}

/// [`compute_metrics`] for a dock. Below a crease the keyboard sits at the bottom of the segment
/// under it like a small laptop's: its track up to `MAX_DOCKED_KEYBOARD_WIDTH` wide, its rows
/// growing from their flat size towards `MAX_DOCKED_ROW_HEIGHT` as it fills
/// `DOCKED_SEGMENT_SHARE` of the segment, and shrinking only where they would not fit there. Its
/// panel reaches up over the rest of the segment and the crease (`cover_height`): the app's
/// content ends at the crease, and no key straddles it. A crease outside the viewport, or one
/// with no room for keys below it, leaves the keyboard at the bottom.
pub fn compute_docked_metrics(
    viewport_w: f64,
    viewport_h: f64,
    safe: SafeAreaInsets,
    dock: KeyboardDock,
    has_suggestions: bool,
) -> KeyboardMetrics {
    let m = compute_metrics(viewport_w, viewport_h, safe, has_suggestions);
    let KeyboardDock::BelowCrease { crease_top, segment_top } = dock else { return m };
    let segment_height = m.viewport_height - segment_top;
    if !(crease_top > 0.0 && segment_top >= crease_top && segment_height > 0.0) {
        return m;
    }
    let around = m.suggestion_height + m.pad_top + m.pad_bottom + 3.0 * m.gap;
    let grown = ((segment_height * DOCKED_SEGMENT_SHARE - around) / 4.0).min(MAX_DOCKED_ROW_HEIGHT).max(m.row_height);
    let row_height = grown.min((segment_height - around) / 4.0);
    if !(row_height > 0.0) {
        return m;
    }
    let (keyboard_width, origin_x) = key_track(m.viewport_width, safe, MAX_DOCKED_KEYBOARD_WIDTH);
    let keys_height = 4.0 * row_height + 3.0 * m.gap;
    let total_height = m.viewport_height - crease_top;
    KeyboardMetrics {
        keyboard_width,
        origin_x,
        row_height,
        keys_height,
        cover_height: total_height - (m.suggestion_height + m.pad_top + keys_height + m.pad_bottom),
        total_height,
        ..m
    }
}

fn is_numeric_mode(input_mode: InputMode) -> bool {
    matches!(input_mode, InputMode::Numeric | InputMode::Tel | InputMode::Decimal)
}

/// The layer a field of this input mode opens on.
pub fn default_layer(input_mode: InputMode) -> Layer {
    if is_numeric_mode(input_mode) { Layer::NumericPad } else { Layer::Abc }
}

const fn ch(value: &'static str, alt: Option<&'static str>) -> KeyKind {
    KeyKind::Char { value, alt }
}

/// One key of a row and its width in letter units (0 = takes the rest of the row).
type RowKey = (KeyKind, f64);

fn chars(row: &mut Vec<RowKey>, values: &'static str, alts: Option<&'static str>) {
    let mut alts = alts.map(|a| a.split(' '));
    for value in values.split(' ') {
        let alt = alts.as_mut().and_then(|a| a.next());
        row.push((ch(value, alt), 1.0));
    }
}

const AT_KEY: KeyKind = KeyKind::Flick {
    label: "@",
    hint: ", ? . !",
    teal: true,
    center: FlickAction::Text("@"),
    left: Some(FlickAction::Punctuation(",")),
    up: Some(FlickAction::Punctuation("?")),
    right: Some(FlickAction::Punctuation(".")),
    down: Some(FlickAction::Punctuation("!")),
};

/// The menu key: a tap changes layer; up the other layer, right the emojis, down hides, and
/// left dictates where the app has dictation, else pastes (a touch browser offers no Paste of
/// its own over the canvas).
fn menu_key(label: &'static str, to: Layer, up: Layer, up_label: &'static str, has_dictate: bool) -> KeyKind {
    KeyKind::Flick {
        label,
        hint: if has_dictate { "\u{1F3A4} \u{b7} \u{1F600}" } else { "\u{1F4CB} \u{b7} \u{1F600}" },
        teal: false,
        center: FlickAction::Layer(to, label),
        left: Some(if has_dictate { FlickAction::Dictate } else { FlickAction::Paste }),
        up: Some(FlickAction::Layer(up, up_label)),
        right: Some(FlickAction::Emoji),
        down: Some(FlickAction::Hide),
    }
}

fn layer_rows(layer: Layer, input_mode: InputMode, has_dictate: bool) -> Vec<Vec<RowKey>> {
    // The last row is the same on every layer.
    let bottom = |menu: KeyKind| vec![(menu, 1.35), (AT_KEY, 1.15), (KeyKind::Space, 0.0), (KeyKind::Return, 1.75)];
    let mut rows = vec![Vec::with_capacity(10), Vec::with_capacity(10), Vec::with_capacity(9)];
    match layer {
        Layer::Abc => {
            chars(&mut rows[0], "q w e r t y u i o p", Some("1 2 3 4 5 6 7 8 9 0"));
            chars(&mut rows[1], "a s d f g h j k l", Some("# / - _ : ; ( ) '"));
            rows[2].push((KeyKind::Shift, 1.35));
            chars(&mut rows[2], "z x c v b n m", None);
            rows[2].push((KeyKind::Backspace, 1.35));
            // A numeric field's way back from the letters is its keypad.
            let numbers = if is_numeric_mode(input_mode) { Layer::NumericPad } else { Layer::Num };
            rows.push(bottom(menu_key("123", numbers, Layer::Sym, "#+=", has_dictate)));
        }
        Layer::Num => {
            chars(&mut rows[0], "1 2 3 4 5 6 7 8 9 0", None);
            chars(&mut rows[1], "- / : ; ( ) $ & @ \"", None);
            rows[2].push((KeyKind::Layer { to: Layer::Sym, label: "#+=" }, 1.35));
            chars(&mut rows[2], "# _ ' ! , . ?", None);
            rows[2].push((KeyKind::Backspace, 1.35));
            rows.push(bottom(menu_key("ABC", Layer::Abc, Layer::Sym, "#+=", has_dictate)));
        }
        Layer::Sym => {
            chars(&mut rows[0], "[ ] { } # % ^ * + =", None);
            chars(&mut rows[1], "_ \\ | ~ < > ` ' \" /", None);
            rows[2].push((KeyKind::Layer { to: Layer::Num, label: "123" }, 1.35));
            chars(&mut rows[2], ". , ? ! ' @", None);
            rows[2].push((KeyKind::Backspace, 1.35));
            rows.push(bottom(menu_key("ABC", Layer::Abc, Layer::Num, "123", has_dictate)));
        }
        Layer::NumericPad => unreachable!("the keypad has its own grid"),
    }
    rows
}

/// The keypad: three columns of digits and a column of actions, Return spanning the last two rows.
fn layout_numeric_pad(m: &KeyboardMetrics, input_mode: InputMode) -> Vec<KeyRect> {
    let left = match input_mode {
        InputMode::Tel => ch("+", Some("*")),
        InputMode::Decimal => ch(".", Some(",")),
        _ => ch(".", Some("-")),
    };
    let hide = KeyKind::Flick {
        label: "\u{2304}",
        hint: "",
        teal: false,
        center: FlickAction::Hide,
        left: None,
        up: None,
        right: None,
        down: None,
    };
    let grid: [[Option<KeyKind>; 4]; 4] = [
        [Some(ch("1", None)), Some(ch("2", None)), Some(ch("3", None)), Some(hide)],
        [Some(ch("4", None)), Some(ch("5", None)), Some(ch("6", None)), Some(KeyKind::Layer { to: Layer::Abc, label: "ABC" })],
        [Some(ch("7", None)), Some(ch("8", None)), Some(ch("9", None)), Some(KeyKind::Return)],
        [Some(left), Some(ch("0", None)), Some(KeyKind::Backspace), None],
    ];
    let w = (m.keyboard_width - 2.0 * m.pad_x - 3.0 * m.gap) / 4.0;
    let mut keys = Vec::with_capacity(15);
    for (r, row) in grid.iter().enumerate() {
        for (c, kind) in row.iter().enumerate() {
            let Some(kind) = *kind else { continue };
            let spans = matches!(kind, KeyKind::Return);
            keys.push(KeyRect {
                kind,
                row: r as u8,
                x: m.origin_x + m.pad_x + c as f64 * (w + m.gap),
                y: m.row_top(r),
                w,
                h: if spans { 2.0 * m.row_height + m.gap } else { m.row_height },
            });
        }
    }
    keys
}

/// The keys of one layer in their places. Runs only when the layer, the viewport or the field
/// changes; at most 32 keys.
pub fn layout_layer(metrics: &KeyboardMetrics, layer: Layer, input_mode: InputMode, has_dictate: bool) -> Vec<KeyRect> {
    if layer == Layer::NumericPad {
        return layout_numeric_pad(metrics, input_mode);
    }
    let m = metrics;
    let unit = m.unit();
    let room = m.keyboard_width - 2.0 * m.pad_x;
    let left = m.origin_x + m.pad_x;
    let mut keys = Vec::with_capacity(32);
    for (r, row) in layer_rows(layer, input_mode, has_dictate).into_iter().enumerate() {
        let n = row.len();
        let mut widths: Vec<f64> = row.iter().map(|(_, units)| units * unit).collect();
        let used = |widths: &[f64]| widths.iter().sum::<f64>() + m.gap * (n as f64 - 1.0);
        if let Some(flex) = row.iter().position(|(_, units)| *units == 0.0) {
            widths[flex] = room - used(&widths);
        }
        let mut x = left + (room - used(&widths)) / 2.0;
        // The third row keeps its two modifiers at the edges and centres the characters.
        let edged = r == 2;
        if edged {
            let inner = widths[1..n - 1].iter().sum::<f64>() + m.gap * (n as f64 - 3.0);
            x = left + (room - inner) / 2.0;
        }
        for (i, (kind, _)) in row.into_iter().enumerate() {
            let at = if edged && i == 0 {
                left
            } else if edged && i == n - 1 {
                left + room - widths[i]
            } else {
                let at = x;
                x += widths[i] + m.gap;
                at
            };
            keys.push(KeyRect { kind, row: r as u8, x: at, y: m.row_top(r), w: widths[i], h: m.row_height });
        }
    }
    keys
}

fn letter_weight(kind: &KeyKind, weights: Option<&[f32; 26]>) -> f64 {
    match (kind, weights) {
        (KeyKind::Char { value, .. }, Some(w)) => match value.as_bytes() {
            [b @ b'a'..=b'z'] => w[(b - b'a') as usize] as f64,
            _ => 0.0,
        },
        _ => 0.0,
    }
}

/// The key under a point; outside the keys there is none, and gaps are never dead. Between
/// characters the nearest centre wins, and a likely next letter (`weights`, 0 to 1 indexed
/// `a..=z`) counts as a little nearer: the border beside it moves, its own centre never
/// changes. O(keys of the hit row); allocates nothing.
pub fn key_at(keys: &[KeyRect], metrics: &KeyboardMetrics, x: f64, y: f64, weights: Option<&[f32; 26]>) -> Option<usize> {
    let m = metrics;
    let top = m.keys_top();
    if x < m.origin_x || x >= m.origin_x + m.keyboard_width || y < top - m.pad_top || y >= top + m.keys_height {
        return None;
    }
    let row = (((y - top + m.gap / 2.0) / (m.row_height + m.gap)).floor().max(0.0) as usize).min(3);
    let band = m.row_top(row) + m.row_height / 2.0;
    let in_row = |k: &KeyRect| k.y <= band && band < k.y + k.h;
    let is_char = |k: &KeyRect| matches!(k.kind, KeyKind::Char { .. });
    let first = keys.iter().find(|k| in_row(k) && is_char(k));
    let last = keys.iter().rev().find(|k| in_row(k) && is_char(k));
    // A row of characters alone (the top rows) has no other key to give its outer edges to.
    let others = keys.iter().any(|k| in_row(k) && !is_char(k));
    let among = match (first, last) {
        (Some(first), Some(last)) => !others || (x >= first.x - m.gap / 2.0 && x < last.x + last.w + m.gap / 2.0),
        _ => false,
    };
    let mut best = None;
    let mut near = f64::INFINITY;
    for (i, k) in keys.iter().enumerate() {
        if !in_row(k) || is_char(k) != among {
            continue;
        }
        let d = if among {
            (x - k.x - k.w / 2.0).abs() * (1.0 - GRAVITY * letter_weight(&k.kind, weights))
        } else {
            (k.x - x).max(x - k.x - k.w).max(0.0)
        };
        if d < near {
            near = d;
            best = Some(i);
        }
    }
    best
}

/// Which way a flick key's finger went.
pub fn flick_direction(dx: f64, dy: f64) -> FlickDir {
    if dx.hypot(dy) < FLICK {
        FlickDir::Center
    } else if dx.abs() > dy.abs() {
        if dx > 0.0 { FlickDir::Right } else { FlickDir::Left }
    } else if dy > 0.0 {
        FlickDir::Down
    } else {
        FlickDir::Up
    }
}

/// A rectangle of the emoji panel, panel-local.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PanelRect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl PanelRect {
    pub fn contains(&self, x: f64, y: f64) -> bool {
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }
}

/// The emoji panel lies over the keys: the grid over the first three rows, and on the last row
/// `ABC` where the menu key was, a tab a page, and backspace at the right edge.
#[derive(Clone, Debug, PartialEq)]
pub struct EmojiPanelLayout {
    pub grid: PanelRect,
    pub cols: usize,
    pub cell_w: f64,
    pub cell_h: f64,
    pub abc: PanelRect,
    pub tabs: Vec<PanelRect>,
    pub backspace: PanelRect,
}

impl EmojiPanelLayout {
    /// How far a page of `count` emojis scrolls.
    pub fn max_scroll(&self, count: usize) -> f64 {
        let rows = count.div_ceil(self.cols.max(1));
        (rows as f64 * self.cell_h - self.grid.h).max(0.0)
    }

    /// The index of the emoji cell under a point, at a scroll, on a page of `count`.
    pub fn cell_at(&self, x: f64, y: f64, scroll_y: f64, count: usize) -> Option<usize> {
        if !self.grid.contains(x, y) {
            return None;
        }
        let col = (((x - self.grid.x) / self.cell_w).floor() as usize).min(self.cols - 1);
        let row = ((y - self.grid.y + scroll_y) / self.cell_h).floor().max(0.0) as usize;
        let index = row * self.cols + col;
        (index < count).then_some(index)
    }

    /// A cell's rectangle at a scroll (it may lie partly outside the grid).
    pub fn cell_rect(&self, index: usize, scroll_y: f64) -> PanelRect {
        let (row, col) = (index / self.cols, index % self.cols);
        PanelRect {
            x: self.grid.x + col as f64 * self.cell_w,
            y: self.grid.y + row as f64 * self.cell_h - scroll_y,
            w: self.cell_w,
            h: self.cell_h,
        }
    }
}

pub fn layout_emoji_panel(metrics: &KeyboardMetrics, categories: usize) -> EmojiPanelLayout {
    let m = metrics;
    let left = m.origin_x + m.pad_x;
    let room = m.keyboard_width - 2.0 * m.pad_x;
    let grid = PanelRect { x: left, y: m.keys_top(), w: room, h: 3.0 * m.row_height + 2.0 * m.gap };
    let cols = ((room / EMOJI_MIN_CELL).floor() as usize).max(6);
    let edge = 1.35 * m.unit();
    let y = m.row_top(3);
    let abc = PanelRect { x: left, y, w: edge, h: m.row_height };
    let backspace = PanelRect { x: left + room - edge, y, w: edge, h: m.row_height };
    let between = room - 2.0 * edge - 2.0 * m.gap;
    let n = categories.max(1) as f64;
    let tab_w = (between - m.gap * (n - 1.0)) / n;
    let tabs = (0..categories)
        .map(|i| PanelRect { x: left + edge + m.gap + i as f64 * (tab_w + m.gap), y, w: tab_w, h: m.row_height })
        .collect();
    EmojiPanelLayout { grid, cols, cell_w: room / cols as f64, cell_h: grid.h / 3.0, abc, tabs, backspace }
}
