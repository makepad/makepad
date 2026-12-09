//! A VT100 / ANSI terminal screen: the bytes an agent's PTY produced go in,
//! a `(cols, rows)` grid of styled cells comes out for the widget to draw.
//!
//! It covers what shells and TUI agents emit: SGR colours (16, 256 and true
//! colour), cursor movement and erasing, scroll regions, insert and delete,
//! the alternate screen, a scrollback ring, UTF-8, wide characters, and the
//! status reports programs wait for. The input is untrusted: any byte
//! sequence leaves the screen in a valid state and never panics.

use std::collections::VecDeque;

/// A cell colour as the program set it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Color {
    /// The terminal's own foreground or background.
    #[default]
    Default,
    /// One of the 256 palette colours.
    Indexed(u8),
    Rgb(u8, u8, u8),
}

impl Color {
    /// The colour as RGB, `default` standing in for [`Color::Default`].
    pub fn rgb(self, default: [u8; 3]) -> [u8; 3] {
        match self {
            Color::Default => default,
            Color::Indexed(index) => palette_rgb(index),
            Color::Rgb(r, g, b) => [r, g, b],
        }
    }
}

/// The xterm 256-colour palette.
pub fn palette_rgb(index: u8) -> [u8; 3] {
    const BASE: [[u8; 3]; 16] = [
        [0x1a, 0x1b, 0x26],
        [0xf7, 0x76, 0x8e],
        [0x9e, 0xce, 0x6a],
        [0xe0, 0xaf, 0x68],
        [0x7a, 0xa2, 0xf7],
        [0xbb, 0x9a, 0xf7],
        [0x7d, 0xcf, 0xff],
        [0xa9, 0xb1, 0xd6],
        [0x41, 0x48, 0x68],
        [0xff, 0x89, 0x9d],
        [0xb9, 0xf2, 0x7c],
        [0xff, 0x9e, 0x64],
        [0x8d, 0xb0, 0xff],
        [0xc7, 0xa9, 0xff],
        [0xa4, 0xda, 0xff],
        [0xc0, 0xca, 0xf5],
    ];
    match index {
        0..=15 => BASE[index as usize],
        16..=231 => {
            let i = index - 16;
            let level = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
            [level(i / 36), level((i / 6) % 6), level(i % 6)]
        }
        232..=255 => {
            let v = 8 + (index - 232) * 10;
            [v, v, v]
        }
    }
}

/// Bits of [`Cell::attrs`].
pub mod attr {
    pub const BOLD: u8 = 1 << 0;
    pub const DIM: u8 = 1 << 1;
    pub const ITALIC: u8 = 1 << 2;
    pub const UNDERLINE: u8 = 1 << 3;
    pub const INVERSE: u8 = 1 << 4;
    pub const STRIKE: u8 = 1 << 5;
    pub const HIDDEN: u8 = 1 << 6;
    /// The right half of a wide character: draws nothing itself.
    pub const WIDE_TAIL: u8 = 1 << 7;
}

/// One character cell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cell {
    pub ch: char,
    pub fg: Color,
    pub bg: Color,
    pub attrs: u8,
}

impl Default for Cell {
    fn default() -> Self {
        Cell { ch: ' ', fg: Color::Default, bg: Color::Default, attrs: 0 }
    }
}

/// Columns a character takes: 0 for combining marks, 2 for East Asian wide
/// characters and emoji, 1 otherwise.
pub fn char_width(ch: char) -> usize {
    let c = ch as u32;
    if c < 0x300 {
        return 1;
    }
    const ZERO: [(u32, u32); 12] = [
        (0x0300, 0x036f),
        (0x0483, 0x0489),
        (0x0591, 0x05bd),
        (0x0610, 0x061a),
        (0x064b, 0x065f),
        (0x1ab0, 0x1aff),
        (0x1dc0, 0x1dff),
        (0x200b, 0x200f),
        (0x2060, 0x2064),
        (0x20d0, 0x20ff),
        (0xfe00, 0xfe0f),
        (0xe0100, 0xe01ef),
    ];
    const WIDE: [(u32, u32); 14] = [
        (0x1100, 0x115f),
        (0x2e80, 0x303e),
        (0x3041, 0x33ff),
        (0x3400, 0x4dbf),
        (0x4e00, 0x9fff),
        (0xa000, 0xa4cf),
        (0xac00, 0xd7a3),
        (0xf900, 0xfaff),
        (0xfe30, 0xfe4f),
        (0xff00, 0xff60),
        (0xffe0, 0xffe6),
        (0x1f300, 0x1f64f),
        (0x1f900, 0x1f9ff),
        (0x20000, 0x3fffd),
    ];
    if ZERO.iter().any(|(lo, hi)| (*lo..=*hi).contains(&c)) {
        0
    } else if WIDE.iter().any(|(lo, hi)| (*lo..=*hi).contains(&c)) {
        2
    } else {
        1
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Pen {
    fg: Color,
    bg: Color,
    attrs: u8,
}

impl Pen {
    /// An erased cell: blank, in the pen's background.
    fn blank(&self) -> Cell {
        Cell { ch: ' ', fg: Color::Default, bg: self.bg, attrs: 0 }
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct Cursor {
    x: usize,
    y: usize,
    /// The last column was written: the next character wraps first.
    wrap_pending: bool,
}

#[derive(Clone, Debug)]
struct Screen {
    lines: Vec<Vec<Cell>>,
    cursor: Cursor,
    saved: Option<(Cursor, Pen)>,
    /// The scroll region, both rows inclusive.
    top: usize,
    bottom: usize,
}

impl Screen {
    fn new(cols: usize, rows: usize) -> Self {
        Screen {
            lines: vec![vec![Cell::default(); cols]; rows],
            cursor: Cursor::default(),
            saved: None,
            top: 0,
            bottom: rows - 1,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Ground,
    Escape,
    /// `ESC (` and friends: one more byte names the character set.
    Charset(u8),
    /// `ESC #` and other two-byte escapes whose argument is ignored.
    SkipOne,
    Csi,
    Osc,
    OscEscape,
    /// DCS, SOS, PM, APC: a string this terminal ignores.
    IgnoreString,
    IgnoreStringEscape,
}

/// The most parameters a control sequence keeps; further ones are dropped.
const MAX_PARAMS: usize = 32;
/// The most bytes of an OSC string that are kept; the rest is dropped.
const MAX_OSC: usize = 4096;
/// Scrollback lines kept by default; the oldest line leaves first.
pub const DEFAULT_SCROLLBACK: usize = 10_000;
/// The largest grid a resize accepts.
pub const MAX_COLS: usize = 1000;
pub const MAX_ROWS: usize = 1000;

/// The terminal: parser, screens and scrollback.
pub struct Terminal {
    cols: usize,
    rows: usize,
    primary: Screen,
    alternate: Screen,
    on_alternate: bool,
    pen: Pen,
    scrollback: VecDeque<Vec<Cell>>,
    scrollback_limit: usize,

    state: State,
    /// Each parameter and whether a `:` joined it to the one before.
    params: Vec<(u16, bool)>,
    param_started: bool,
    next_joined: bool,
    private: u8,
    intermediate: u8,
    osc: Vec<u8>,
    utf8_acc: u32,
    utf8_need: u8,
    last_char: Option<char>,
    /// The G0 and G1 character sets are DEC line drawing.
    line_drawing: [bool; 2],
    shifted_out: bool,

    title: String,
    cursor_visible: bool,
    autowrap: bool,
    app_cursor_keys: bool,
    bracketed_paste: bool,
    responses: Vec<u8>,
    bells: u64,
    generation: u64,
}

impl Terminal {
    pub fn new(cols: u16, rows: u16) -> Self {
        let cols = (cols as usize).clamp(1, MAX_COLS);
        let rows = (rows as usize).clamp(1, MAX_ROWS);
        Terminal {
            cols,
            rows,
            primary: Screen::new(cols, rows),
            alternate: Screen::new(cols, rows),
            on_alternate: false,
            pen: Pen::default(),
            scrollback: VecDeque::new(),
            scrollback_limit: DEFAULT_SCROLLBACK,
            state: State::Ground,
            params: Vec::new(),
            param_started: false,
            next_joined: false,
            private: 0,
            intermediate: 0,
            osc: Vec::new(),
            utf8_acc: 0,
            utf8_need: 0,
            last_char: None,
            line_drawing: [false; 2],
            shifted_out: false,
            title: String::new(),
            cursor_visible: true,
            autowrap: true,
            app_cursor_keys: false,
            bracketed_paste: false,
            responses: Vec::new(),
            bells: 0,
            generation: 0,
        }
    }

    // ---- what the widget reads ----

    pub fn size(&self) -> (u16, u16) {
        (self.cols as u16, self.rows as u16)
    }

    /// Row `y` of the live screen.
    pub fn row(&self, y: usize) -> &[Cell] {
        &self.screen().lines[y.min(self.rows - 1)]
    }

    /// Row `y` of the view scrolled `offset` lines back into the scrollback
    /// (0 is the live screen).
    pub fn view_row(&self, y: usize, offset: usize) -> &[Cell] {
        let offset = offset.min(self.scrollback.len());
        let y = y.min(self.rows - 1);
        if y < offset {
            &self.scrollback[self.scrollback.len() - offset + y]
        } else {
            self.row(y - offset)
        }
    }

    /// The cursor's column and row on the live screen.
    pub fn cursor(&self) -> (usize, usize) {
        let cursor = &self.screen().cursor;
        (cursor.x.min(self.cols - 1), cursor.y)
    }

    pub fn cursor_visible(&self) -> bool {
        self.cursor_visible
    }

    pub fn scrollback_len(&self) -> usize {
        self.scrollback.len()
    }

    pub fn set_scrollback_limit(&mut self, lines: usize) {
        self.scrollback_limit = lines;
        while self.scrollback.len() > lines {
            self.scrollback.pop_front();
        }
    }

    pub fn on_alternate_screen(&self) -> bool {
        self.on_alternate
    }

    /// The title the program set with OSC 0 or 2.
    pub fn title(&self) -> &str {
        &self.title
    }

    /// Cursor keys send `ESC O A` instead of `ESC [ A`.
    pub fn app_cursor_keys(&self) -> bool {
        self.app_cursor_keys
    }

    /// Pasted text is to be wrapped in `ESC [ 200 ~` / `ESC [ 201 ~`.
    pub fn bracketed_paste(&self) -> bool {
        self.bracketed_paste
    }

    /// Bells rung so far.
    pub fn bells(&self) -> u64 {
        self.bells
    }

    /// Counts up on every [`feed`](Self::feed) and resize that changed
    /// something: a cheap "does the widget need a redraw".
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Bytes the terminal answers the program with (status and attribute
    /// reports); the caller sends them to the PTY as input.
    pub fn take_responses(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.responses)
    }

    /// Row `y` of the live screen as text, trailing blanks removed.
    pub fn row_text(&self, y: usize) -> String {
        cells_text(self.row(y))
    }

    /// The live screen as text, one line per row.
    pub fn text(&self) -> String {
        (0..self.rows).map(|y| self.row_text(y)).collect::<Vec<_>>().join("\n")
    }

    /// Scrollback line `index` (0 is the oldest) as text.
    pub fn scrollback_text(&self, index: usize) -> Option<String> {
        self.scrollback.get(index).map(|line| cells_text(line))
    }

    // ---- input ----

    /// Changes the grid. Content keeps its place from the top-left; rows that
    /// no longer fit above the cursor move into the scrollback.
    pub fn resize(&mut self, cols: u16, rows: u16) {
        let cols = (cols as usize).clamp(1, MAX_COLS);
        let rows = (rows as usize).clamp(1, MAX_ROWS);
        if cols == self.cols && rows == self.rows {
            return;
        }
        for alternate in [false, true] {
            let blank = Cell::default();
            let screen = if alternate { &mut self.alternate } else { &mut self.primary };
            while screen.lines.len() > rows && screen.cursor.y >= rows {
                let line = screen.lines.remove(0);
                screen.cursor.y -= 1;
                if !alternate {
                    self.scrollback.push_back(line);
                }
            }
            screen.lines.resize(rows, vec![blank; cols]);
            for line in &mut screen.lines {
                line.resize(cols, blank);
            }
            screen.top = 0;
            screen.bottom = rows - 1;
            screen.cursor.x = screen.cursor.x.min(cols - 1);
            screen.cursor.y = screen.cursor.y.min(rows - 1);
            screen.cursor.wrap_pending = false;
            if let Some((saved, _)) = &mut screen.saved {
                saved.x = saved.x.min(cols - 1);
                saved.y = saved.y.min(rows - 1);
            }
        }
        // Scrollback lines keep the width they had; the view pads or clips.
        while self.scrollback.len() > self.scrollback_limit {
            self.scrollback.pop_front();
        }
        self.cols = cols;
        self.rows = rows;
        self.generation += 1;
    }

    // ---- screen operations ----

    fn screen(&self) -> &Screen {
        if self.on_alternate {
            &self.alternate
        } else {
            &self.primary
        }
    }

    fn screen_mut(&mut self) -> &mut Screen {
        if self.on_alternate {
            &mut self.alternate
        } else {
            &mut self.primary
        }
    }

    fn set_x(&mut self, x: usize) {
        let last = self.cols - 1;
        let cursor = &mut self.screen_mut().cursor;
        cursor.x = x.min(last);
        cursor.wrap_pending = false;
    }

    fn set_y(&mut self, y: usize) {
        let last = self.rows - 1;
        let cursor = &mut self.screen_mut().cursor;
        cursor.y = y.min(last);
        cursor.wrap_pending = false;
    }

    /// Moves the cursor up or down; it stops at the scroll region's edge when
    /// it started inside the region, at the screen's edge otherwise.
    fn move_rows(&mut self, delta: isize) {
        let last = self.rows - 1;
        let screen = self.screen_mut();
        let y = screen.cursor.y;
        let (lo, hi) = if (screen.top..=screen.bottom).contains(&y) {
            (screen.top, screen.bottom)
        } else {
            (0, last)
        };
        screen.cursor.y = y.saturating_add_signed(delta).clamp(lo, hi);
        screen.cursor.wrap_pending = false;
    }

    fn save_cursor(&mut self) {
        let pen = self.pen;
        let screen = self.screen_mut();
        screen.saved = Some((screen.cursor, pen));
    }

    fn restore_cursor(&mut self) {
        let (cols, rows) = (self.cols, self.rows);
        let screen = self.screen_mut();
        if let Some((cursor, pen)) = screen.saved {
            screen.cursor = cursor;
            screen.cursor.x = screen.cursor.x.min(cols - 1);
            screen.cursor.y = screen.cursor.y.min(rows - 1);
            self.pen = pen;
        } else {
            screen.cursor = Cursor::default();
        }
    }

    fn soft_reset(&mut self) {
        self.pen = Pen::default();
        self.cursor_visible = true;
        self.autowrap = true;
        self.app_cursor_keys = false;
        self.line_drawing = [false; 2];
        self.shifted_out = false;
        let rows = self.rows;
        let screen = self.screen_mut();
        screen.top = 0;
        screen.bottom = rows - 1;
        screen.saved = None;
    }

    fn reset(&mut self) {
        self.soft_reset();
        self.bracketed_paste = false;
        self.on_alternate = false;
        self.primary = Screen::new(self.cols, self.rows);
        self.alternate = Screen::new(self.cols, self.rows);
        self.scrollback.clear();
        self.last_char = None;
    }

    fn print(&mut self, ch: char) {
        let width = char_width(ch);
        if width == 0 {
            return;
        }
        let (cols, autowrap, pen) = (self.cols, self.autowrap, self.pen);
        if width > cols {
            return;
        }
        if self.screen().cursor.wrap_pending
            || (width == 2 && self.screen().cursor.x + 2 > cols && autowrap)
        {
            self.screen_mut().cursor.x = 0;
            self.screen_mut().cursor.wrap_pending = false;
            self.line_feed();
        }
        let screen = self.screen_mut();
        let y = screen.cursor.y;
        let x = screen.cursor.x.min(cols - width);
        let line = &mut screen.lines[y];
        // Overwriting half of a wide character blanks its other half.
        if line[x].attrs & attr::WIDE_TAIL != 0 && x > 0 {
            line[x - 1] = pen.blank();
        }
        let end = x + width - 1;
        if end + 1 < cols && line[end + 1].attrs & attr::WIDE_TAIL != 0 {
            line[end + 1] = pen.blank();
        }
        line[x] = Cell { ch, fg: pen.fg, bg: pen.bg, attrs: pen.attrs & !attr::WIDE_TAIL };
        if width == 2 {
            line[x + 1] = Cell { ch: ' ', fg: pen.fg, bg: pen.bg, attrs: pen.attrs | attr::WIDE_TAIL };
        }
        if x + width >= cols {
            screen.cursor.x = cols - 1;
            screen.cursor.wrap_pending = autowrap;
        } else {
            screen.cursor.x = x + width;
        }
        self.last_char = Some(ch);
    }

    fn line_feed(&mut self) {
        let last = self.rows - 1;
        let screen = self.screen_mut();
        screen.cursor.wrap_pending = false;
        if screen.cursor.y == screen.bottom {
            self.scroll_up(1);
        } else if screen.cursor.y < last {
            screen.cursor.y += 1;
        }
    }

    fn reverse_index(&mut self) {
        let screen = self.screen_mut();
        screen.cursor.wrap_pending = false;
        if screen.cursor.y == screen.top {
            self.scroll_down(1);
        } else if screen.cursor.y > 0 {
            screen.cursor.y -= 1;
        }
    }

    /// Scrolls the region up by `n` lines. Lines that leave the top of the
    /// primary screen (not a sub-region, not the alternate screen) enter the
    /// scrollback.
    fn scroll_up(&mut self, n: usize) {
        let blank = vec![self.pen.blank(); self.cols];
        let keep = !self.on_alternate && self.primary.top == 0;
        let limit = self.scrollback_limit;
        let screen = if self.on_alternate { &mut self.alternate } else { &mut self.primary };
        let (top, bottom) = (screen.top, screen.bottom);
        for _ in 0..n.min(bottom - top + 1) {
            let line = screen.lines.remove(top);
            screen.lines.insert(bottom, blank.clone());
            if keep && limit > 0 {
                if self.scrollback.len() >= limit {
                    self.scrollback.pop_front();
                }
                self.scrollback.push_back(line);
            }
        }
    }

    fn scroll_down(&mut self, n: usize) {
        let blank = vec![self.pen.blank(); self.cols];
        let screen = self.screen_mut();
        let (top, bottom) = (screen.top, screen.bottom);
        for _ in 0..n.min(bottom - top + 1) {
            screen.lines.remove(bottom);
            screen.lines.insert(top, blank.clone());
        }
    }

    fn insert_lines(&mut self, n: usize) {
        let blank = vec![self.pen.blank(); self.cols];
        let screen = self.screen_mut();
        let (y, bottom) = (screen.cursor.y, screen.bottom);
        if !(screen.top..=bottom).contains(&y) {
            return;
        }
        for _ in 0..n.min(bottom - y + 1) {
            screen.lines.remove(bottom);
            screen.lines.insert(y, blank.clone());
        }
        screen.cursor.x = 0;
        screen.cursor.wrap_pending = false;
    }

    fn delete_lines(&mut self, n: usize) {
        let blank = vec![self.pen.blank(); self.cols];
        let screen = self.screen_mut();
        let (y, bottom) = (screen.cursor.y, screen.bottom);
        if !(screen.top..=bottom).contains(&y) {
            return;
        }
        for _ in 0..n.min(bottom - y + 1) {
            screen.lines.remove(y);
            screen.lines.insert(bottom, blank.clone());
        }
        screen.cursor.x = 0;
        screen.cursor.wrap_pending = false;
    }

    fn delete_chars(&mut self, n: usize) {
        let (x, y) = self.cursor();
        let (cols, blank) = (self.cols, self.pen.blank());
        let n = n.min(cols - x);
        let line = &mut self.screen_mut().lines[y];
        line.copy_within(x + n.., x);
        line[cols - n..].fill(blank);
    }

    fn insert_chars(&mut self, n: usize) {
        let (x, y) = self.cursor();
        let (cols, blank) = (self.cols, self.pen.blank());
        let n = n.min(cols - x);
        let line = &mut self.screen_mut().lines[y];
        line.copy_within(x..cols - n, x + n);
        line[x..x + n].fill(blank);
    }

    fn erase_line(&mut self, mode: usize) {
        let (x, y) = self.cursor();
        let blank = self.pen.blank();
        let line = &mut self.screen_mut().lines[y];
        match mode {
            0 => line[x..].fill(blank),
            1 => line[..=x].fill(blank),
            2 => line.fill(blank),
            _ => {}
        }
    }

    fn erase_display(&mut self, mode: usize) {
        let (_, y) = self.cursor();
        let blank = self.pen.blank();
        match mode {
            0 => {
                self.erase_line(0);
                for line in &mut self.screen_mut().lines[y + 1..] {
                    line.fill(blank);
                }
            }
            1 => {
                self.erase_line(1);
                for line in &mut self.screen_mut().lines[..y] {
                    line.fill(blank);
                }
            }
            2 => {
                for line in &mut self.screen_mut().lines {
                    line.fill(blank);
                }
            }
            3 => self.scrollback.clear(),
            _ => {}
        }
    }
}

fn cells_text(cells: &[Cell]) -> String {
    let text: String =
        cells.iter().filter(|c| c.attrs & attr::WIDE_TAIL == 0).map(|c| c.ch).collect();
    text.trim_end().to_string()
}

#[path = "terminal_parser.rs"]
mod parser;

#[cfg(test)]
#[path = "terminal_tests.rs"]
mod tests;
