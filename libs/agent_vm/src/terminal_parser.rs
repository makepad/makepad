use super::*;

impl Terminal {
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
