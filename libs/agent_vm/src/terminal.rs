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

    /// Feeds bytes the PTY produced.
    pub fn feed(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        for &byte in bytes {
            self.step(byte);
        }
        self.generation += 1;
    }

    fn step(&mut self, byte: u8) {
        match self.state {
            State::Ground => self.ground(byte),
            State::Escape => self.escape(byte),
            State::Charset(slot) => {
                if let Some(set) = self.line_drawing.get_mut(slot as usize) {
                    *set = byte == b'0';
                }
                self.state = State::Ground;
            }
            State::SkipOne => self.state = State::Ground,
            State::Csi => self.csi(byte),
            State::Osc => match byte {
                0x07 => self.finish_osc(),
                0x1b => self.state = State::OscEscape,
                0x18 | 0x1a => self.state = State::Ground,
                _ => {
                    if self.osc.len() < MAX_OSC {
                        self.osc.push(byte);
                    }
                }
            },
            State::OscEscape => {
                self.finish_osc();
                if byte != b'\\' {
                    // Not a string terminator: the escape starts a sequence.
                    self.escape(byte);
                }
            }
            State::IgnoreString => match byte {
                0x1b => self.state = State::IgnoreStringEscape,
                0x07 | 0x18 | 0x1a => self.state = State::Ground,
                _ => {}
            },
            State::IgnoreStringEscape => {
                self.state = State::Ground;
                if byte != b'\\' {
                    self.escape(byte);
                }
            }
        }
    }

    fn ground(&mut self, byte: u8) {
        if self.utf8_need > 0 {
            if byte & 0xc0 == 0x80 {
                self.utf8_acc = (self.utf8_acc << 6) | u32::from(byte & 0x3f);
                self.utf8_need -= 1;
                if self.utf8_need == 0 {
                    let ch = char::from_u32(self.utf8_acc).unwrap_or(char::REPLACEMENT_CHARACTER);
                    self.print(ch);
                }
                return;
            }
            // A sequence cut short: show that, then take this byte afresh.
            self.utf8_need = 0;
            self.print(char::REPLACEMENT_CHARACTER);
        }
        match byte {
            0x00..=0x1f | 0x7f => self.control(byte),
            0x20..=0x7e => {
                let active = self.line_drawing[usize::from(self.shifted_out)];
                self.print(if active { line_drawing_char(byte) } else { byte as char });
            }
            0xc2..=0xdf => (self.utf8_acc, self.utf8_need) = (u32::from(byte & 0x1f), 1),
            0xe0..=0xef => (self.utf8_acc, self.utf8_need) = (u32::from(byte & 0x0f), 2),
            0xf0..=0xf4 => (self.utf8_acc, self.utf8_need) = (u32::from(byte & 0x07), 3),
            _ => self.print(char::REPLACEMENT_CHARACTER),
        }
    }

    /// A C0 control character, in any state that executes them.
    fn control(&mut self, byte: u8) {
        match byte {
            0x07 => self.bells += 1,
            0x08 => {
                let cursor = &mut self.screen_mut().cursor;
                cursor.x = cursor.x.saturating_sub(1);
                cursor.wrap_pending = false;
            }
            0x09 => {
                let last = self.cols - 1;
                let cursor = &mut self.screen_mut().cursor;
                cursor.x = ((cursor.x / 8 + 1) * 8).min(last);
                cursor.wrap_pending = false;
            }
            0x0a..=0x0c => self.line_feed(),
            0x0d => {
                let cursor = &mut self.screen_mut().cursor;
                cursor.x = 0;
                cursor.wrap_pending = false;
            }
            0x0e => self.shifted_out = true,
            0x0f => self.shifted_out = false,
            0x1b => {
                self.state = State::Escape;
                self.intermediate = 0;
            }
            _ => {}
        }
    }

    fn escape(&mut self, byte: u8) {
        self.state = State::Ground;
        match byte {
            b'[' => {
                self.state = State::Csi;
                self.params.clear();
                self.param_started = false;
                self.next_joined = false;
                self.private = 0;
                self.intermediate = 0;
            }
            b']' => {
                self.state = State::Osc;
                self.osc.clear();
            }
            b'P' | b'X' | b'^' | b'_' => self.state = State::IgnoreString,
            b'(' => self.state = State::Charset(0),
            b')' => self.state = State::Charset(1),
            b'*' | b'+' | b'-' | b'.' | b'/' => self.state = State::Charset(u8::MAX),
            b'#' | b' ' | b'%' => self.state = State::SkipOne,
            b'7' => self.save_cursor(),
            b'8' => self.restore_cursor(),
            b'D' => self.line_feed(),
            b'E' => {
                self.screen_mut().cursor.x = 0;
                self.line_feed();
            }
            b'M' => self.reverse_index(),
            b'c' => self.reset(),
            0x1b => self.state = State::Escape,
            0x18 | 0x1a => {}
            _ => {}
        }
    }

    fn csi(&mut self, byte: u8) {
        match byte {
            b'0'..=b'9' => {
                if !self.param_started {
                    if self.params.len() >= MAX_PARAMS {
                        return;
                    }
                    self.params.push((0, self.next_joined));
                    self.param_started = true;
                }
                if let Some((value, _)) = self.params.last_mut() {
                    *value = value.saturating_mul(10).saturating_add(u16::from(byte - b'0'));
                }
            }
            b';' | b':' => {
                if !self.param_started && self.params.len() < MAX_PARAMS {
                    self.params.push((0, self.next_joined));
                }
                self.param_started = false;
                self.next_joined = byte == b':';
            }
            b'<' | b'=' | b'>' | b'?' => self.private = byte,
            0x20..=0x2f => self.intermediate = byte,
            0x40..=0x7e => {
                self.state = State::Ground;
                self.dispatch_csi(byte);
            }
            0x18 | 0x1a => self.state = State::Ground,
            0x00..=0x1f => self.control(byte),
            _ => self.state = State::Ground,
        }
    }

    /// Parameter `index`, `default` when absent or 0.
    fn param(&self, index: usize, default: usize) -> usize {
        match self.params.get(index) {
            Some((0, _)) | None => default,
            Some((value, _)) => *value as usize,
        }
    }

    fn dispatch_csi(&mut self, final_byte: u8) {
        if self.intermediate != 0 {
            // `CSI ... SP q` (cursor shape), `CSI ! p` (soft reset) and the
            // like: nothing on the grid changes.
            if self.intermediate == b'!' && final_byte == b'p' {
                self.soft_reset();
            }
            return;
        }
        if self.private == b'?' {
            match final_byte {
                b'h' => self.set_private_modes(true),
                b'l' => self.set_private_modes(false),
                b'n' if self.param(0, 0) == 6 => self.report_cursor(true),
                _ => {}
            }
            return;
        }
        if self.private != 0 {
            if self.private == b'>' && final_byte == b'c' {
                self.responses.extend_from_slice(b"\x1b[>0;0;0c");
            }
            return;
        }
        let (cols, rows) = (self.cols, self.rows);
        let n = self.param(0, 1);
        match final_byte {
            b'A' => self.move_rows(-(n as isize)),
            b'B' | b'e' => self.move_rows(n as isize),
            b'C' | b'a' => self.set_x(self.screen().cursor.x.saturating_add(n)),
            b'D' => self.set_x(self.screen().cursor.x.saturating_sub(n)),
            b'E' => {
                self.move_rows(n as isize);
                self.set_x(0);
            }
            b'F' => {
                self.move_rows(-(n as isize));
                self.set_x(0);
            }
            b'G' | b'`' => self.set_x(n - 1),
            b'd' => self.set_y(n - 1),
            b'H' | b'f' => {
                self.set_y(n - 1);
                self.set_x(self.param(1, 1) - 1);
            }
            b'J' => self.erase_display(self.param(0, 0)),
            b'K' => self.erase_line(self.param(0, 0)),
            b'L' => self.insert_lines(n),
            b'M' => self.delete_lines(n),
            b'P' => self.delete_chars(n),
            b'@' => self.insert_chars(n),
            b'X' => {
                let (x, y) = self.cursor();
                let blank = self.pen.blank();
                let end = x.saturating_add(n).min(cols);
                self.screen_mut().lines[y][x..end].fill(blank);
            }
            b'S' => self.scroll_up(n),
            b'T' => self.scroll_down(n),
            b'b' => {
                if let Some(ch) = self.last_char {
                    for _ in 0..n.min(cols * rows) {
                        self.print(ch);
                    }
                }
            }
            b'm' => self.select_graphic_rendition(),
            b'r' => {
                let top = self.param(0, 1) - 1;
                let bottom = self.param(1, rows).min(rows) - 1;
                if top < bottom {
                    let screen = self.screen_mut();
                    screen.top = top;
                    screen.bottom = bottom;
                    screen.cursor = Cursor::default();
                }
            }
            b's' => self.save_cursor(),
            b'u' => self.restore_cursor(),
            b'n' => match self.param(0, 0) {
                5 => self.responses.extend_from_slice(b"\x1b[0n"),
                6 => self.report_cursor(false),
                _ => {}
            },
            b'c' => self.responses.extend_from_slice(b"\x1b[?6c"),
            _ => {}
        }
    }

    fn report_cursor(&mut self, private: bool) {
        let (x, y) = self.cursor();
        let mark = if private { "?" } else { "" };
        self.responses.extend_from_slice(format!("\x1b[{mark}{};{}R", y + 1, x + 1).as_bytes());
    }

    fn set_private_modes(&mut self, on: bool) {
        for index in 0..self.params.len() {
            match self.params[index].0 {
                1 => self.app_cursor_keys = on,
                7 => self.autowrap = on,
                25 => self.cursor_visible = on,
                47 | 1047 => self.switch_screen(on, false),
                1048 => {
                    if on {
                        self.save_cursor()
                    } else {
                        self.restore_cursor()
                    }
                }
                1049 => self.switch_screen(on, true),
                2004 => self.bracketed_paste = on,
                _ => {}
            }
        }
    }

    fn switch_screen(&mut self, alternate: bool, save_cursor: bool) {
        if alternate == self.on_alternate {
            return;
        }
        if alternate {
            if save_cursor {
                self.save_cursor();
            }
            self.on_alternate = true;
            self.alternate = Screen::new(self.cols, self.rows);
        } else {
            self.on_alternate = false;
            if save_cursor {
                self.restore_cursor();
            }
        }
    }

    fn select_graphic_rendition(&mut self) {
        if self.params.is_empty() {
            self.pen = Pen::default();
            return;
        }
        let mut i = 0;
        while i < self.params.len() {
            let code = self.params[i].0;
            i += 1;
            match code {
                0 => self.pen = Pen::default(),
                1 => self.pen.attrs |= attr::BOLD,
                2 => self.pen.attrs |= attr::DIM,
                3 => self.pen.attrs |= attr::ITALIC,
                4 => {
                    // `4:0` is "no underline"; a plain 4 or any other style is one.
                    let off = self.params.get(i).is_some_and(|(v, joined)| *joined && *v == 0);
                    if off {
                        self.pen.attrs &= !attr::UNDERLINE;
                    } else {
                        self.pen.attrs |= attr::UNDERLINE;
                    }
                }
                7 => self.pen.attrs |= attr::INVERSE,
                8 => self.pen.attrs |= attr::HIDDEN,
                9 => self.pen.attrs |= attr::STRIKE,
                21 => self.pen.attrs |= attr::UNDERLINE,
                22 => self.pen.attrs &= !(attr::BOLD | attr::DIM),
                23 => self.pen.attrs &= !attr::ITALIC,
                24 => self.pen.attrs &= !attr::UNDERLINE,
                27 => self.pen.attrs &= !attr::INVERSE,
                28 => self.pen.attrs &= !attr::HIDDEN,
                29 => self.pen.attrs &= !attr::STRIKE,
                30..=37 => self.pen.fg = Color::Indexed((code - 30) as u8),
                39 => self.pen.fg = Color::Default,
                40..=47 => self.pen.bg = Color::Indexed((code - 40) as u8),
                49 => self.pen.bg = Color::Default,
                90..=97 => self.pen.fg = Color::Indexed((code - 90 + 8) as u8),
                100..=107 => self.pen.bg = Color::Indexed((code - 100 + 8) as u8),
                38 | 48 | 58 => {
                    let color = self.extended_color(&mut i);
                    match (code, color) {
                        (38, Some(color)) => self.pen.fg = color,
                        (48, Some(color)) => self.pen.bg = color,
                        _ => {}
                    }
                }
                _ => {}
            }
            // Sub-parameters of a code that takes none (`4:3`) are skipped.
            while self.params.get(i).is_some_and(|(_, joined)| *joined) {
                i += 1;
            }
        }
    }

    /// The colour after a 38 / 48 / 58: `5;n`, `2;r;g;b`, or the same joined
    /// with colons (where a colour-space field may come before the red).
    fn extended_color(&self, i: &mut usize) -> Option<Color> {
        let joined = self.params.get(*i).is_some_and(|(_, joined)| *joined);
        if joined {
            let start = *i;
            while self.params.get(*i).is_some_and(|(_, joined)| *joined) {
                *i += 1;
            }
            let sub: Vec<u16> = self.params[start..*i].iter().map(|(v, _)| *v).collect();
            return match sub.as_slice() {
                [5, n] => Some(Color::Indexed(*n as u8)),
                [2, r, g, b] | [2, _, r, g, b] => Some(Color::Rgb(*r as u8, *g as u8, *b as u8)),
                _ => None,
            };
        }
        let kind = self.params.get(*i)?.0;
        *i += 1;
        match kind {
            5 => {
                let n = self.params.get(*i)?.0;
                *i += 1;
                Some(Color::Indexed(n as u8))
            }
            2 => {
                let rgb: Vec<u16> = self.params.get(*i..*i + 3)?.iter().map(|(v, _)| *v).collect();
                *i += 3;
                Some(Color::Rgb(rgb[0] as u8, rgb[1] as u8, rgb[2] as u8))
            }
            _ => None,
        }
    }

    fn finish_osc(&mut self) {
        self.state = State::Ground;
        let osc = std::mem::take(&mut self.osc);
        let Some(split) = osc.iter().position(|b| *b == b';') else {
            return;
        };
        if matches!(&osc[..split], b"0" | b"2") {
            self.title = String::from_utf8_lossy(&osc[split + 1..])
                .chars()
                .filter(|c| !c.is_control())
                .take(256)
                .collect();
        }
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

/// The DEC special graphics set: what `ESC ( 0` maps ASCII to.
fn line_drawing_char(byte: u8) -> char {
    match byte {
        b'`' => '◆',
        b'a' => '▒',
        b'f' => '°',
        b'g' => '±',
        b'j' => '┘',
        b'k' => '┐',
        b'l' => '┌',
        b'm' => '└',
        b'n' => '┼',
        b'o' => '⎺',
        b'p' => '⎻',
        b'q' => '─',
        b'r' => '⎼',
        b's' => '⎽',
        b't' => '├',
        b'u' => '┤',
        b'v' => '┴',
        b'w' => '┬',
        b'x' => '│',
        b'y' => '≤',
        b'z' => '≥',
        b'{' => 'π',
        b'|' => '≠',
        b'}' => '£',
        b'~' => '·',
        other => other as char,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn term(cols: u16, rows: u16, input: &str) -> Terminal {
        let mut t = Terminal::new(cols, rows);
        t.feed(input.as_bytes());
        t
    }

    #[test]
    fn text_carriage_return_line_feed_and_wrap() {
        let t = term(10, 4, "hello\r\nworld");
        assert_eq!(t.text(), "hello\nworld\n\n");
        assert_eq!(t.cursor(), (5, 1));

        // A bare line feed keeps the column; a carriage return goes home.
        let t = term(10, 4, "ab\ncd\rX");
        assert_eq!(t.row_text(0), "ab");
        assert_eq!(t.row_text(1), "X cd");

        // The last column holds its character until the next one wraps.
        let mut t = term(5, 3, "12345");
        assert_eq!(t.cursor(), (4, 0), "cursor stays on the last column");
        t.feed(b"6");
        assert_eq!((t.row_text(0), t.row_text(1)), ("12345".to_string(), "6".to_string()));
        assert_eq!(t.cursor(), (1, 1));

        // Backspace and tab.
        let t = term(20, 2, "abc\x08\x08X\tY");
        assert_eq!(t.row_text(0), "aXc     Y");
    }

    #[test]
    fn sgr_colors_16_256_and_truecolor() {
        let t = term(40, 2, "\x1b[31mr\x1b[1;92;44mg\x1b[38;5;208mo\x1b[48;2;1;2;3mt\x1b[0mn");
        let row = t.row(0);
        assert_eq!(row[0], Cell { ch: 'r', fg: Color::Indexed(1), bg: Color::Default, attrs: 0 });
        assert_eq!(
            row[1],
            Cell { ch: 'g', fg: Color::Indexed(10), bg: Color::Indexed(4), attrs: attr::BOLD }
        );
        assert_eq!((row[2].fg, row[2].bg), (Color::Indexed(208), Color::Indexed(4)));
        assert_eq!((row[3].fg, row[3].bg), (Color::Indexed(208), Color::Rgb(1, 2, 3)));
        assert_eq!(row[4], Cell { ch: 'n', ..Cell::default() }, "SGR 0 resets everything");

        // The colon forms, with and without the colour-space field.
        let t = term(40, 2, "\x1b[38:2::10:20:30ma\x1b[48:5:99mb\x1b[38:2:7:8:9mc");
        let row = t.row(0);
        assert_eq!(row[0].fg, Color::Rgb(10, 20, 30));
        assert_eq!(row[1].bg, Color::Indexed(99));
        assert_eq!(row[2].fg, Color::Rgb(7, 8, 9));

        // Attributes on and off; a styled underline; a bare `CSI m`.
        let t = term(40, 2, "\x1b[3;4;7ma\x1b[23;24;27mb\x1b[4:3mc\x1b[4:0md\x1b[9me\x1b[mf");
        let row = t.row(0);
        assert_eq!(row[0].attrs, attr::ITALIC | attr::UNDERLINE | attr::INVERSE);
        assert_eq!(row[1].attrs, 0);
        assert_eq!(row[2].attrs, attr::UNDERLINE);
        assert_eq!(row[3].attrs, 0);
        assert_eq!(row[4].attrs, attr::STRIKE);
        assert_eq!(row[5].attrs, 0);

        // Palette corners.
        assert_eq!(palette_rgb(16), [0, 0, 0]);
        assert_eq!(palette_rgb(231), [255, 255, 255]);
        assert_eq!(palette_rgb(196), [255, 0, 0]);
        assert_eq!(palette_rgb(232), [8, 8, 8]);
        assert_eq!(Color::Default.rgb([1, 2, 3]), [1, 2, 3]);
    }

    #[test]
    fn cursor_movement_and_erasing() {
        // H and f position (1-based, row first); A B C D move and clamp.
        let mut t = term(10, 5, "\x1b[3;4Hx\x1b[2;2fy");
        assert_eq!((t.row_text(2), t.row_text(1)), ("   x".to_string(), " y".to_string()));
        t.feed(b"\x1b[H\x1b[2B\x1b[3C");
        assert_eq!(t.cursor(), (3, 2));
        t.feed(b"\x1b[A\x1b[2D");
        assert_eq!(t.cursor(), (1, 1));
        t.feed(b"\x1b[99A\x1b[99D");
        assert_eq!(t.cursor(), (0, 0), "clamped at the top-left");
        t.feed(b"\x1b[99B\x1b[99C");
        assert_eq!(t.cursor(), (9, 4), "clamped at the bottom-right");
        t.feed(b"\x1b[2;7H\x1b[4G\x1b[3d");
        assert_eq!(t.cursor(), (3, 2), "G sets the column, d the row");

        // K: to the end, to the start, the whole line.
        let mut t = term(10, 3, "0123456789\x1b[1;5H\x1b[K");
        assert_eq!(t.row_text(0), "0123");
        t.feed(b"\x1b[1;3H\x1b[1K");
        assert_eq!(t.row_text(0), "   3");
        t.feed(b"\x1b[2K");
        assert_eq!(t.row_text(0), "");

        // J: below, above, everything; erased cells take the background.
        let fill = "aaaaa\r\nbbbbb\r\nccccc";
        let mut t = term(5, 3, fill);
        t.feed(b"\x1b[2;3H\x1b[J");
        assert_eq!(t.text(), "aaaaa\nbb\n");
        let mut t = term(5, 3, fill);
        t.feed(b"\x1b[2;3H\x1b[1J");
        assert_eq!(t.text(), "\n   bb\nccccc");
        let mut t = term(5, 3, fill);
        t.feed(b"\x1b[44m\x1b[2J");
        assert_eq!(t.text(), "\n\n");
        assert_eq!(t.row(1)[2].bg, Color::Indexed(4));

        // Insert and delete characters and lines.
        let mut t = term(8, 3, "abcdef\x1b[1;2H\x1b[2@");
        assert_eq!(t.row_text(0), "a  bcdef");
        t.feed(b"\x1b[3P");
        assert_eq!(t.row_text(0), "acdef");
        let mut t = term(5, 4, "1\r\n2\r\n3\r\n4\x1b[2;1H\x1b[L");
        assert_eq!(t.text(), "1\n\n2\n3");
        t.feed(b"\x1b[2M");
        assert_eq!(t.text(), "1\n3\n\n");
    }

    #[test]
    fn scrolling_fills_a_bounded_scrollback_ring() {
        let mut t = Terminal::new(8, 3);
        t.set_scrollback_limit(4);
        for i in 0..10 {
            t.feed(format!("line{i}\r\n").as_bytes());
        }
        // 10 lines and a final empty one on 3 rows: 8 scrolled out, 4 kept.
        assert_eq!(t.scrollback_len(), 4);
        assert_eq!(t.scrollback_text(0).as_deref(), Some("line4"));
        assert_eq!(t.scrollback_text(3).as_deref(), Some("line7"));
        assert_eq!(t.text(), "line8\nline9\n");

        // The scrolled view: offset 2 shows two scrollback lines on top.
        assert_eq!(cells_text(t.view_row(0, 2)), "line6");
        assert_eq!(cells_text(t.view_row(1, 2)), "line7");
        assert_eq!(cells_text(t.view_row(2, 2)), "line8");
        assert_eq!(cells_text(t.view_row(0, 99)), "line4", "the offset clamps");

        // A scroll region keeps its lines out of the scrollback.
        let mut t = term(6, 4, "top\r\na\r\nb\r\nbottom\x1b[2;3r\x1b[3;1H\n\n");
        assert_eq!(t.text(), "top\n\n\nbottom");
        assert_eq!(t.scrollback_len(), 0);
        // Reverse index at the region's top scrolls it down.
        t.feed(b"\x1b[2;1Hx\x1bM");
        assert_eq!(t.text(), "top\n\nx\nbottom");
    }

    #[test]
    fn alternate_screen_keeps_the_primary() {
        let mut t = term(10, 3, "shell$ \x1b[31m");
        t.feed(b"\x1b[?1049h");
        assert!(t.on_alternate_screen());
        assert_eq!(t.text(), "\n\n", "the alternate screen starts empty");
        t.feed(b"\x1b[2;2Hfull-screen\r\n\r\n\r\n\r\n");
        assert_eq!(t.scrollback_len(), 0, "the alternate screen has no scrollback");
        t.feed(b"\x1b[?1049l");
        assert!(!t.on_alternate_screen());
        assert_eq!(t.row_text(0), "shell$");
        assert_eq!(t.cursor(), (7, 0), "the cursor is back where it was");
        t.feed(b"x");
        assert_eq!(t.row(0)[7].fg, Color::Indexed(1), "and so is the pen");
    }

    #[test]
    fn modes_reports_title_and_charsets() {
        let mut t = Terminal::new(20, 5);
        t.feed(b"\x1b[?25l\x1b[?1h\x1b[?2004h");
        assert!(!t.cursor_visible() && t.app_cursor_keys() && t.bracketed_paste());
        t.feed(b"\x1b[?25h\x1b[?1l\x1b[?2004l");
        assert!(t.cursor_visible() && !t.app_cursor_keys() && !t.bracketed_paste());

        t.feed(b"\x1b[3;5H\x1b[6n\x1b[5n\x1b[c");
        assert_eq!(t.take_responses(), b"\x1b[3;5R\x1b[0n\x1b[?6c");
        assert!(t.take_responses().is_empty());

        t.feed(b"\x1b]0;agent \x07\x1b]2;second\x1b\\");
        assert_eq!(t.title(), "second");
        t.feed(b"\x1b]2;with\x1bMescape");
        assert_eq!(t.title(), "with", "an escape ends the string and is then obeyed");

        // DEC line drawing, shift out and in, and the repeat sequence.
        let t = term(20, 2, "\x1b(0lqk\x1b(Blqk \x1b)0\x0eq\x0fq x\x1b[3b");
        assert_eq!(t.row_text(0), "┌─┐lqk ─q xxxx");

        // A device control string is swallowed whole.
        let t = term(20, 2, "a\x1bPsecret\x1b\\b\x1b_apc\x07c");
        assert_eq!(t.row_text(0), "abc");
    }

    #[test]
    fn utf8_split_across_feeds_and_wide_characters() {
        let mut t = Terminal::new(10, 2);
        let bytes = "é漢".as_bytes();
        for byte in bytes {
            t.feed(std::slice::from_ref(byte));
        }
        assert_eq!(t.row_text(0), "é漢");
        assert_eq!(t.cursor(), (3, 0), "a wide character takes two columns");
        assert_ne!(t.row(0)[2].attrs & attr::WIDE_TAIL, 0);

        // A broken sequence and a stray continuation byte show as U+FFFD.
        let mut t = Terminal::new(10, 2);
        t.feed(&[0xe6, b'a', 0x80, b'b']);
        assert_eq!(t.row_text(0), "\u{fffd}a\u{fffd}b");

        // A combining mark takes no column; overwriting half a wide
        // character blanks the other half.
        let mut t = term(10, 2, "e\u{301}x");
        assert_eq!(t.cursor(), (2, 0));
        t.feed("\r漢\rA".as_bytes());
        assert_eq!(t.row_text(0), "A");
        assert_eq!(char_width('a'), 1);
        assert_eq!(char_width('漢'), 2);
        assert_eq!(char_width('\u{301}'), 0);

        // A wide character that does not fit wraps whole.
        let t = term(3, 2, "ab漢");
        assert_eq!((t.row_text(0), t.row_text(1)), ("ab".to_string(), "漢".to_string()));
    }

    #[test]
    fn resize_keeps_content_and_the_cursor_line() {
        let mut t = term(10, 4, "one\r\ntwo\r\nthree\r\nfour");
        t.resize(6, 2);
        assert_eq!(t.size(), (6, 2));
        assert_eq!(t.text(), "three\nfour", "the cursor's line stays on screen");
        assert_eq!(t.scrollback_len(), 2);
        assert_eq!(t.cursor(), (4, 1));
        t.resize(12, 5);
        assert_eq!(t.text(), "three\nfour\n\n\n");
        t.feed(b"!");
        assert_eq!(t.row_text(1), "four!");
        // Degenerate sizes clamp instead of failing.
        t.resize(0, 0);
        assert_eq!(t.size(), (1, 1));
        t.feed(b"abc\r\n\x1b[5;5H\x1b[2J");
        t.resize(u16::MAX, u16::MAX);
        assert_eq!(t.size(), (MAX_COLS as u16, MAX_ROWS as u16));
    }

    #[test]
    fn arbitrary_bytes_never_break_the_screen() {
        // A deterministic stream weighted toward escape sequences: every
        // prefix must leave a grid of the right shape and a cursor inside it.
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let alphabet = b"\x1b\x1b\x1b[[[]]();;;::??0123456789ABCDHJKLMPSTXabcdfhlmnrsu@`\r\n\x08\x09\x07\x0e\x0f\x18 !#%\\PX^_~";
        let mut t = Terminal::new(17, 5);
        t.set_scrollback_limit(50);
        for round in 0..400 {
            let mut chunk = Vec::new();
            for _ in 0..(next() % 96) {
                let r = next();
                chunk.push(if r % 5 == 0 { (r >> 8) as u8 } else { alphabet[(r >> 8) as usize % alphabet.len()] });
            }
            t.feed(&chunk);
            if round % 37 == 0 {
                t.resize((next() % 40) as u16, (next() % 12) as u16);
            }
            let (cols, rows) = t.size();
            let (x, y) = t.cursor();
            assert!(x < cols as usize && y < rows as usize, "cursor inside the grid");
            for y in 0..rows as usize {
                assert_eq!(t.row(y).len(), cols as usize, "row {y} has every column");
                assert!(t.view_row(y, 3).len() > 0);
            }
            assert!(t.scrollback_len() <= 50);
            assert!(t.take_responses().len() < 64 * 1024);
        }
    }
}
