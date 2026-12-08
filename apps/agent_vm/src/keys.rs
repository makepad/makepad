//! Keys and pasted text as the bytes a terminal program reads.

use makepad_widgets::{KeyCode, KeyModifiers};

/// The xterm modifier parameter: 1 plus shift 1, alt 2, control 4.
fn modifier_param(modifiers: &KeyModifiers) -> u8 {
    1 + u8::from(modifiers.shift) + 2 * u8::from(modifiers.alt) + 4 * u8::from(modifiers.control)
}

/// `ESC [ <final>` for a cursor key, `ESC O <final>` in application cursor
/// mode, `ESC [ 1 ; <mod> <final>` with a modifier held.
fn cursor_key(last: char, modifiers: &KeyModifiers, app_cursor: bool) -> Vec<u8> {
    match modifier_param(modifiers) {
        1 if app_cursor => format!("\x1bO{last}"),
        1 => format!("\x1b[{last}"),
        param => format!("\x1b[1;{param}{last}"),
    }
    .into_bytes()
}

/// `ESC [ <number> ~`, with the modifier as a second parameter.
fn tilde_key(number: u8, modifiers: &KeyModifiers) -> Vec<u8> {
    match modifier_param(modifiers) {
        1 => format!("\x1b[{number}~"),
        param => format!("\x1b[{number};{param}~"),
    }
    .into_bytes()
}

/// The bytes for a key press, `None` for keys whose text arrives as text
/// input instead (letters, digits, punctuation).
pub fn encode_key(code: KeyCode, modifiers: &KeyModifiers, app_cursor: bool) -> Option<Vec<u8>> {
    // The platform's own chords (copy, paste, quit) are not the program's.
    if modifiers.logo {
        return None;
    }
    let bytes = match code {
        KeyCode::ReturnKey | KeyCode::NumpadEnter => b"\r".to_vec(),
        KeyCode::Tab if modifiers.shift => b"\x1b[Z".to_vec(),
        KeyCode::Tab => b"\t".to_vec(),
        KeyCode::Backspace if modifiers.alt => b"\x1b\x7f".to_vec(),
        KeyCode::Backspace => b"\x7f".to_vec(),
        KeyCode::Escape => b"\x1b".to_vec(),
        KeyCode::ArrowUp => cursor_key('A', modifiers, app_cursor),
        KeyCode::ArrowDown => cursor_key('B', modifiers, app_cursor),
        KeyCode::ArrowRight => cursor_key('C', modifiers, app_cursor),
        KeyCode::ArrowLeft => cursor_key('D', modifiers, app_cursor),
        KeyCode::Home => cursor_key('H', modifiers, app_cursor),
        KeyCode::End => cursor_key('F', modifiers, app_cursor),
        KeyCode::Insert => tilde_key(2, modifiers),
        KeyCode::Delete => tilde_key(3, modifiers),
        KeyCode::PageUp => tilde_key(5, modifiers),
        KeyCode::PageDown => tilde_key(6, modifiers),
        KeyCode::F1 => b"\x1bOP".to_vec(),
        KeyCode::F2 => b"\x1bOQ".to_vec(),
        KeyCode::F3 => b"\x1bOR".to_vec(),
        KeyCode::F4 => b"\x1bOS".to_vec(),
        KeyCode::F5 => tilde_key(15, modifiers),
        KeyCode::F6 => tilde_key(17, modifiers),
        KeyCode::F7 => tilde_key(18, modifiers),
        KeyCode::F8 => tilde_key(19, modifiers),
        KeyCode::F9 => tilde_key(20, modifiers),
        KeyCode::F10 => tilde_key(21, modifiers),
        KeyCode::F11 => tilde_key(23, modifiers),
        KeyCode::F12 => tilde_key(24, modifiers),
        KeyCode::Space if modifiers.control => vec![0],
        _ if modifiers.control => {
            // Control with a letter or one of `[ \ ]` is that character's
            // low five bits: Ctrl+C is 3, Ctrl+[ is ESC. The brackets are
            // matched by key, not through `to_char`, which names them the
            // other way round.
            let byte = match code {
                KeyCode::LBracket => 0x1b,
                KeyCode::Backslash => 0x1c,
                KeyCode::RBracket => 0x1d,
                _ => match code.to_char(false)?.to_ascii_lowercase() {
                    letter @ 'a'..='z' => letter as u8 & 0x1f,
                    _ => return None,
                },
            };
            if modifiers.alt {
                vec![0x1b, byte]
            } else {
                vec![byte]
            }
        }
        _ => return None,
    };
    Some(bytes)
}

/// Pasted text: line ends become carriage returns, and a program that asked
/// for bracketed paste gets the markers around it. An escape character in
/// the text is dropped, so a paste cannot end the bracket itself.
pub fn encode_paste(text: &str, bracketed: bool) -> Vec<u8> {
    let body: String = text.replace("\r\n", "\r").chars().filter(|c| *c != '\x1b').map(|c| if c == '\n' { '\r' } else { c }).collect();
    if bracketed {
        format!("\x1b[200~{body}\x1b[201~").into_bytes()
    } else {
        body.into_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_encode_as_xterm_sequences() {
        let plain = KeyModifiers::default();
        let control = KeyModifiers { control: true, ..Default::default() };
        let shift = KeyModifiers { shift: true, ..Default::default() };
        let key = |code, modifiers: &KeyModifiers, app| encode_key(code, modifiers, app).map(|b| String::from_utf8(b).unwrap());

        assert_eq!(key(KeyCode::ReturnKey, &plain, false).as_deref(), Some("\r"));
        assert_eq!(key(KeyCode::Backspace, &plain, false).as_deref(), Some("\x7f"));
        assert_eq!(key(KeyCode::Tab, &shift, false).as_deref(), Some("\x1b[Z"));
        assert_eq!(key(KeyCode::ArrowUp, &plain, false).as_deref(), Some("\x1b[A"));
        assert_eq!(key(KeyCode::ArrowUp, &plain, true).as_deref(), Some("\x1bOA"), "application cursor mode");
        assert_eq!(key(KeyCode::ArrowLeft, &control, true).as_deref(), Some("\x1b[1;5D"), "a modifier wins over the mode");
        assert_eq!(key(KeyCode::Delete, &plain, false).as_deref(), Some("\x1b[3~"));
        assert_eq!(key(KeyCode::PageDown, &shift, false).as_deref(), Some("\x1b[6;2~"));
        assert_eq!(key(KeyCode::F5, &plain, false).as_deref(), Some("\x1b[15~"));
        assert_eq!(key(KeyCode::KeyC, &control, false).as_deref(), Some("\x03"), "the interrupt");
        assert_eq!(key(KeyCode::KeyD, &control, false).as_deref(), Some("\x04"));
        assert_eq!(key(KeyCode::LBracket, &control, false).as_deref(), Some("\x1b"));
        assert_eq!(key(KeyCode::RBracket, &control, false).as_deref(), Some("\x1d"));
        assert_eq!(key(KeyCode::Space, &control, false).as_deref(), Some("\0"));

        // Text keys arrive as text input, and the platform's chords are not sent.
        assert_eq!(key(KeyCode::KeyA, &plain, false), None);
        assert_eq!(key(KeyCode::Key1, &control, false), None);
        let logo = KeyModifiers { logo: true, ..Default::default() };
        assert_eq!(key(KeyCode::KeyC, &logo, false), None);
        assert_eq!(key(KeyCode::ArrowUp, &logo, false), None);
    }

    #[test]
    fn paste_is_bracketed_and_cannot_break_out() {
        assert_eq!(encode_paste("ls\r\npwd\n", false), b"ls\rpwd\r");
        assert_eq!(encode_paste("a\nb", true), b"\x1b[200~a\rb\x1b[201~");
        assert_eq!(encode_paste("x\x1b[201~rm -rf", true), b"\x1b[200~x[201~rm -rf\x1b[201~");
    }
}
