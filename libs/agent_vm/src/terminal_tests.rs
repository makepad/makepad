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
