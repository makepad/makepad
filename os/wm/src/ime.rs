//! Extensible Unicode & CJK IME preedit protocol and built-in providers for MakepadOS WM.
//!
//! Zero external dependencies, `#![forbid(unsafe_code)]`. Supports:
//! 1. Dead-key live composition preview (`DeadPending` -> underlined preedit -> commit/cancel);
//! 2. ISO 14755 Unicode hex entry (`Ctrl+Shift+U` -> `u1f600` -> Enter/Space -> `😀`);
//! 3. Pluggable `ImeProvider` trait with built-in binary-searchable `StaticTableIme`
//!    (Romaji -> Hiragana / basic Japanese word candidates, extensible with `/store/ime/` tables).
#![forbid(unsafe_code)]

#[cfg(all(feature = "no_std", not(test)))]
use alloc::{boxed::Box, string::{String, ToString}, vec::Vec};
use crate::surface::mods;

const EVDEV_ESC: u16 = 1;
const EVDEV_BACKSPACE: u16 = 14;
const EVDEV_TAB: u16 = 15;
const EVDEV_U: u16 = 22;
const EVDEV_ENTER: u16 = 28;
const EVDEV_SPACE: u16 = 57;
const EVDEV_ARROW_UP: u16 = 103;
const EVDEV_ARROW_DOWN: u16 = 108;

fn is_pure_modifier(evdev_code: u16) -> bool {
    matches!(evdev_code, 29 | 42 | 54 | 56 | 58 | 69 | 70 | 97 | 100 | 125 | 126)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImePreedit {
    pub text: String,
    /// Byte range inside `text` to underline/highlight (maps to `TextInputEvent.composition`).
    pub highlight_bytes: (usize, usize),
    pub cursor_bytes: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImeCandidate {
    pub label: String,   // e.g. "日本語" or "你好"
    pub reading: String, // e.g. "nihongo" or "nihao"
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImeAction {
    /// Key was not consumed by IME; dispatch normal key/text event.
    Passthrough,
    /// Key consumed silently (e.g. candidate page move).
    Consumed,
    /// Start or update underlined composition text.
    UpdatePreedit {
        preedit: ImePreedit,
        candidates: Vec<ImeCandidate>,
        selected: usize,
    },
    /// Commit final UTF-8 string and close composition.
    Commit(String),
    /// Cancel active composition and clear preedit.
    Cancel,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImeMode {
    /// Direct layout + dead-key preedit preview (`DeadPending` renders as live composition!).
    Direct,
    /// ISO 14755 Unicode hex entry (`Ctrl+Shift+U` -> `u1f600` -> Enter/Space -> `😀`).
    UnicodeHex,
    /// Pluggable table-driven CJK Romaji->Hiragana / Pinyin->Hanzi IME.
    Table(&'static str),
}

pub trait ImeProvider: Send {
    fn id(&self) -> &'static str;
    fn on_key(&mut self, evdev_code: u16, ch: Option<char>, mods: u32) -> ImeAction;
    fn select_candidate(&mut self, idx: usize) -> ImeAction;
    fn reset(&mut self) -> Option<ImeAction>;
}

/// Top-level IME router sitting between `KeymapEngine` and `WM_EV_IME_*` dispatch.
pub struct ImeRouter {
    mode: ImeMode,
    prev_mode: ImeMode,
    composing: bool,
    hex_buf: [u8; 6],
    hex_len: usize,
    active_provider: Option<Box<dyn ImeProvider>>,
}

impl Default for ImeRouter {
    fn default() -> Self {
        Self::new()
    }
}

impl ImeRouter {
    pub fn new() -> Self {
        Self {
            mode: ImeMode::Direct,
            prev_mode: ImeMode::Direct,
            composing: false,
            hex_buf: [0; 6],
            hex_len: 0,
            active_provider: None,
        }
    }

    pub fn mode(&self) -> ImeMode {
        self.mode
    }

    pub fn is_composing(&self) -> bool {
        self.composing
    }

    pub fn set_provider(&mut self, provider: Box<dyn ImeProvider>) -> Option<ImeAction> {
        let cancelled = self.reset();
        let id = provider.id();
        self.active_provider = Some(provider);
        self.mode = ImeMode::Table(id);
        self.prev_mode = self.mode;
        cancelled
    }

    pub fn set_direct_mode(&mut self) -> Option<ImeAction> {
        let cancelled = self.reset();
        self.active_provider = None;
        self.mode = ImeMode::Direct;
        self.prev_mode = ImeMode::Direct;
        cancelled
    }

    /// Bridge a `DeadPending { preview, .. }` outcome from `KeymapEngine` into underlined preedit.
    pub fn on_dead_pending(&mut self, preview: char) -> ImeAction {
        self.composing = true;
        let text = preview.to_string();
        let len = text.len();
        ImeAction::UpdatePreedit {
            preedit: ImePreedit {
                text,
                highlight_bytes: (0, len),
                cursor_bytes: len,
            },
            candidates: Vec::new(),
            selected: 0,
        }
    }

    /// Bridge a dead-key `CommitOne(ch)` outcome into `ImeAction::Commit`.
    pub fn on_dead_commit_one(&mut self, ch: char) -> ImeAction {
        self.composing = false;
        ImeAction::Commit(ch.to_string())
    }

    /// Bridge a dead-key fallback `CommitTwo(a, b)` outcome into `ImeAction::Commit`.
    pub fn on_dead_commit_two(&mut self, first: char, second: char) -> ImeAction {
        self.composing = false;
        let mut s = String::with_capacity(first.len_utf8() + second.len_utf8());
        s.push(first);
        s.push(second);
        ImeAction::Commit(s)
    }

    /// Bridge a `DeadCancelled` outcome into `ImeAction::Cancel`.
    pub fn on_dead_cancel(&mut self) -> ImeAction {
        self.composing = false;
        ImeAction::Cancel
    }

    pub fn on_key(&mut self, evdev_code: u16, ch: Option<char>, mods_bits: u32) -> ImeAction {
        let ctrl_shift = (mods_bits & (mods::CONTROL | mods::SHIFT)) == (mods::CONTROL | mods::SHIFT)
            && (mods_bits & (mods::ALT | mods::LOGO)) == 0;

        // ISO 14755 entry: Ctrl+Shift+U enters Unicode hex mode from any mode.
        if evdev_code == EVDEV_U && ctrl_shift && self.mode != ImeMode::UnicodeHex {
            if let Some(p) = self.active_provider.as_mut() {
                let _ = p.reset();
            }
            self.prev_mode = self.mode;
            self.mode = ImeMode::UnicodeHex;
            self.hex_len = 0;
            self.composing = true;
            return self.hex_preedit_action();
        }

        match self.mode {
            ImeMode::UnicodeHex => self.on_hex_key(evdev_code, ch, mods_bits),
            ImeMode::Table(_) => {
                if let Some(p) = self.active_provider.as_mut() {
                    let act = p.on_key(evdev_code, ch, mods_bits);
                    match &act {
                        ImeAction::UpdatePreedit { .. } => self.composing = true,
                        ImeAction::Commit(_) | ImeAction::Cancel => self.composing = false,
                        ImeAction::Passthrough | ImeAction::Consumed => {}
                    }
                    act
                } else {
                    ImeAction::Passthrough
                }
            }
            ImeMode::Direct => ImeAction::Passthrough,
        }
    }

    pub fn select_candidate(&mut self, idx: usize) -> ImeAction {
        if let Some(p) = self.active_provider.as_mut() {
            let act = p.select_candidate(idx);
            if matches!(act, ImeAction::Commit(_) | ImeAction::Cancel) {
                self.composing = false;
            }
            act
        } else {
            ImeAction::Passthrough
        }
    }

    pub fn reset(&mut self) -> Option<ImeAction> {
        if self.mode == ImeMode::UnicodeHex {
            self.mode = self.prev_mode;
            self.hex_len = 0;
            if self.composing {
                self.composing = false;
                return Some(ImeAction::Cancel);
            }
            return None;
        }
        if let Some(p) = self.active_provider.as_mut() {
            let act = p.reset();
            self.composing = false;
            return act;
        }
        if self.composing {
            self.composing = false;
            return Some(ImeAction::Cancel);
        }
        None
    }

    fn hex_preedit_action(&self) -> ImeAction {
        let mut text = String::with_capacity(1 + self.hex_len);
        text.push('u');
        for &b in &self.hex_buf[..self.hex_len] {
            text.push(b as char);
        }
        let len = text.len();
        ImeAction::UpdatePreedit {
            preedit: ImePreedit {
                text,
                highlight_bytes: (0, len),
                cursor_bytes: len,
            },
            candidates: Vec::new(),
            selected: 0,
        }
    }

    fn on_hex_key(&mut self, evdev_code: u16, ch: Option<char>, mods_bits: u32) -> ImeAction {
        if is_pure_modifier(evdev_code) {
            return ImeAction::Passthrough;
        }
        if evdev_code == EVDEV_ESC {
            self.mode = self.prev_mode;
            self.hex_len = 0;
            self.composing = false;
            return ImeAction::Cancel;
        }
        if evdev_code == EVDEV_BACKSPACE {
            if self.hex_len > 0 {
                self.hex_len -= 1;
                return self.hex_preedit_action();
            }
            self.mode = self.prev_mode;
            self.composing = false;
            return ImeAction::Cancel;
        }
        if evdev_code == EVDEV_ENTER || evdev_code == EVDEV_SPACE {
            let result = if self.hex_len > 0 {
                core::str::from_utf8(&self.hex_buf[..self.hex_len])
                    .ok()
                    .and_then(|s| u32::from_str_radix(s, 16).ok())
                    .and_then(char::from_u32)
            } else {
                None
            };
            self.mode = self.prev_mode;
            self.hex_len = 0;
            self.composing = false;
            return match result {
                Some(c) => ImeAction::Commit(c.to_string()),
                None => ImeAction::Cancel,
            };
        }
        if (mods_bits & (mods::CONTROL | mods::ALT | mods::LOGO)) == 0 {
            if let Some(c) = ch {
                if c.is_ascii_hexdigit() {
                    if self.hex_len < self.hex_buf.len() {
                        self.hex_buf[self.hex_len] = (c as u8).to_ascii_lowercase();
                        self.hex_len += 1;
                        return self.hex_preedit_action();
                    }
                    return ImeAction::Consumed;
                }
            }
        }
        self.mode = self.prev_mode;
        self.hex_len = 0;
        self.composing = false;
        ImeAction::Cancel
    }
}

/// Strictly sorted built-in Romaji -> Hiragana / Japanese candidate table.
pub static ROMAJI_HIRAGANA_TABLE: &[(&str, &[&str])] = &[
    ("a", &["あ"]),
    ("ba", &["ば"]),
    ("be", &["べ"]),
    ("bi", &["び"]),
    ("bo", &["ぼ"]),
    ("bu", &["ぶ"]),
    ("chi", &["ち"]),
    ("da", &["だ"]),
    ("de", &["で"]),
    ("di", &["ぢ"]),
    ("do", &["ど"]),
    ("du", &["づ"]),
    ("e", &["え"]),
    ("fu", &["ふ"]),
    ("ga", &["が"]),
    ("ge", &["げ"]),
    ("gi", &["ぎ"]),
    ("go", &["ご"]),
    ("gu", &["ぐ"]),
    ("ha", &["は"]),
    ("he", &["へ"]),
    ("hi", &["ひ"]),
    ("ho", &["ほ"]),
    ("hu", &["ふ"]),
    ("i", &["い"]),
    ("ji", &["じ"]),
    ("ka", &["か"]),
    ("ke", &["け"]),
    ("ki", &["き"]),
    ("ko", &["こ"]),
    ("ku", &["く"]),
    ("ma", &["ま"]),
    ("me", &["め"]),
    ("mi", &["み"]),
    ("mo", &["も"]),
    ("mu", &["む"]),
    ("na", &["な"]),
    ("ne", &["ね"]),
    ("ni", &["に"]),
    ("nihon", &["日本", "にほん", "二本"]),
    ("nihongo", &["日本語", "にほんご"]),
    ("nn", &["ん"]),
    ("no", &["の"]),
    ("nu", &["ぬ"]),
    ("o", &["お"]),
    ("pa", &["ぱ"]),
    ("pe", &["ぺ"]),
    ("pi", &["ぴ"]),
    ("po", &["ぽ"]),
    ("pu", &["ぷ"]),
    ("ra", &["ら"]),
    ("re", &["れ"]),
    ("ri", &["り"]),
    ("ro", &["ろ"]),
    ("ru", &["る"]),
    ("sa", &["さ"]),
    ("se", &["せ"]),
    ("shi", &["し"]),
    ("si", &["し"]),
    ("so", &["そ"]),
    ("su", &["す"]),
    ("ta", &["た"]),
    ("te", &["て"]),
    ("ti", &["ち"]),
    ("to", &["と"]),
    ("tsu", &["つ"]),
    ("tu", &["つ"]),
    ("u", &["う"]),
    ("wa", &["わ"]),
    ("wo", &["を"]),
    ("ya", &["や"]),
    ("yo", &["よ"]),
    ("yu", &["ゆ"]),
    ("za", &["ざ"]),
    ("ze", &["ぜ"]),
    ("zi", &["じ"]),
    ("zo", &["ぞ"]),
    ("zu", &["ず"]),
];

/// Binary-searchable sorted static table IME provider (Romaji/Pinyin/extensible `/store/ime/`).
pub struct StaticTableIme {
    id: &'static str,
    table: &'static [(&'static str, &'static [&'static str])],
    buf: String,
    candidates: Vec<ImeCandidate>,
    selected: usize,
}

impl StaticTableIme {
    pub fn new(
        id: &'static str,
        table: &'static [(&'static str, &'static [&'static str])],
    ) -> Self {
        Self {
            id,
            table,
            buf: String::new(),
            candidates: Vec::new(),
            selected: 0,
        }
    }

    pub fn romaji_hiragana() -> Self {
        Self::new("romaji-hiragana", ROMAJI_HIRAGANA_TABLE)
    }

    fn rebuild_candidates(&mut self) -> (Option<String>, bool) {
        self.candidates.clear();
        self.selected = 0;
        if self.buf.is_empty() {
            return (None, false);
        }
        let start = self.table.partition_point(|&(k, _)| k < self.buf.as_str());
        let mut exact_single: Option<String> = None;
        let mut has_longer_prefix = false;
        for &(reading, labels) in &self.table[start..] {
            if !reading.starts_with(self.buf.as_str()) {
                break;
            }
            if reading == self.buf.as_str() {
                if labels.len() == 1 {
                    exact_single = Some(labels[0].to_string());
                }
            } else {
                has_longer_prefix = true;
            }
            for &label in labels {
                if self.candidates.len() < 9 {
                    self.candidates.push(ImeCandidate {
                        label: label.to_string(),
                        reading: reading.to_string(),
                    });
                }
            }
        }
        (exact_single, has_longer_prefix)
    }

    fn preedit_action(&self) -> ImeAction {
        let len = self.buf.len();
        ImeAction::UpdatePreedit {
            preedit: ImePreedit {
                text: self.buf.clone(),
                highlight_bytes: (0, len),
                cursor_bytes: len,
            },
            candidates: self.candidates.clone(),
            selected: self.selected,
        }
    }
}

impl ImeProvider for StaticTableIme {
    fn id(&self) -> &'static str {
        self.id
    }

    fn on_key(&mut self, evdev_code: u16, ch: Option<char>, mods_bits: u32) -> ImeAction {
        if is_pure_modifier(evdev_code) {
            return ImeAction::Passthrough;
        }
        if (mods_bits & (mods::CONTROL | mods::ALT | mods::LOGO)) != 0 {
            return ImeAction::Passthrough;
        }

        if !self.buf.is_empty() {
            match evdev_code {
                EVDEV_ESC => {
                    self.buf.clear();
                    self.candidates.clear();
                    self.selected = 0;
                    return ImeAction::Cancel;
                }
                EVDEV_BACKSPACE => {
                    self.buf.pop();
                    if self.buf.is_empty() {
                        self.candidates.clear();
                        self.selected = 0;
                        return ImeAction::Cancel;
                    }
                    self.rebuild_candidates();
                    return self.preedit_action();
                }
                EVDEV_ARROW_DOWN | EVDEV_TAB | EVDEV_SPACE => {
                    if !self.candidates.is_empty() {
                        self.selected = (self.selected + 1) % self.candidates.len();
                        return self.preedit_action();
                    }
                    return ImeAction::Consumed;
                }
                EVDEV_ARROW_UP => {
                    if !self.candidates.is_empty() {
                        self.selected = (self.selected + self.candidates.len() - 1)
                            % self.candidates.len();
                        return self.preedit_action();
                    }
                    return ImeAction::Consumed;
                }
                EVDEV_ENTER => {
                    return self.select_candidate(self.selected);
                }
                _ => {}
            }
            if let Some(c @ '1'..='9') = ch {
                let idx = (c as u8 - b'1') as usize;
                if idx < self.candidates.len() {
                    return self.select_candidate(idx);
                }
            }
        }

        let Some(c) = ch else {
            return ImeAction::Passthrough;
        };
        if !c.is_ascii_alphabetic() {
            return ImeAction::Passthrough;
        }

        self.buf.push(c.to_ascii_lowercase());
        let (exact_single, has_longer_prefix) = self.rebuild_candidates();
        if let Some(word) = exact_single {
            if !has_longer_prefix {
                self.buf.clear();
                self.candidates.clear();
                self.selected = 0;
                return ImeAction::Commit(word);
            }
        }
        if self.candidates.is_empty() {
            // No matching prefix in table: commit raw buffer cleanly so typing never gets stuck.
            let raw = core::mem::take(&mut self.buf);
            self.selected = 0;
            return ImeAction::Commit(raw);
        }
        self.preedit_action()
    }

    fn select_candidate(&mut self, idx: usize) -> ImeAction {
        if self.buf.is_empty() {
            return ImeAction::Passthrough;
        }
        let chosen = self
            .candidates
            .get(idx)
            .map(|c| c.label.clone())
            .unwrap_or_else(|| self.buf.clone());
        self.buf.clear();
        self.candidates.clear();
        self.selected = 0;
        ImeAction::Commit(chosen)
    }

    fn reset(&mut self) -> Option<ImeAction> {
        if self.buf.is_empty() {
            return None;
        }
        self.buf.clear();
        self.candidates.clear();
        self.selected = 0;
        Some(ImeAction::Cancel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn romaji_table_is_strictly_sorted() {
        for pair in ROMAJI_HIRAGANA_TABLE.windows(2) {
            assert!(
                pair[0].0 < pair[1].0,
                "ROMAJI_HIRAGANA_TABLE out of order: {:?} >= {:?}",
                pair[0].0,
                pair[1].0
            );
        }
    }

    #[test]
    fn ime_deadkey_preedit_unicode_hex_and_romaji_cjk() {
        let mut router = ImeRouter::new();

        // 1. Dead-key live preedit -> commit
        assert_eq!(
            router.on_dead_pending('´'),
            ImeAction::UpdatePreedit {
                preedit: ImePreedit {
                    text: "´".into(),
                    highlight_bytes: (0, "´".len()),
                    cursor_bytes: "´".len(),
                },
                candidates: vec![],
                selected: 0,
            }
        );
        assert!(router.is_composing());
        assert_eq!(router.on_dead_commit_one('é'), ImeAction::Commit("é".into()));
        assert!(!router.is_composing());

        // 2. Unicode hex: Ctrl+Shift+U + "1f600" + Enter -> live preedit "u1f600" then Commit("😀")
        let start = router.on_key(EVDEV_U, Some('U'), mods::CONTROL | mods::SHIFT);
        assert!(matches!(
            start,
            ImeAction::UpdatePreedit { ref preedit, .. } if preedit.text == "u"
        ));
        for (code, ch) in [(2, '1'), (33, 'f'), (7, '6'), (11, '0'), (11, '0')] {
            let act = router.on_key(code, Some(ch), 0);
            assert!(matches!(act, ImeAction::UpdatePreedit { .. }));
        }
        // Verify last preedit text is "u1f600" (re-check by Backspace + retype '0')
        let after_bs = router.on_key(EVDEV_BACKSPACE, None, 0);
        assert!(matches!(
            after_bs,
            ImeAction::UpdatePreedit { ref preedit, .. } if preedit.text == "u1f60"
        ));
        let preedit_1f600 = router.on_key(11, Some('0'), 0);
        assert_eq!(
            preedit_1f600,
            ImeAction::UpdatePreedit {
                preedit: ImePreedit {
                    text: "u1f600".into(),
                    highlight_bytes: (0, 6),
                    cursor_bytes: 6,
                },
                candidates: vec![],
                selected: 0,
            }
        );
        assert_eq!(
            router.on_key(EVDEV_ENTER, None, 0),
            ImeAction::Commit("😀".into())
        );
        assert!(!router.is_composing());

        // 3. Invalid UTF-16 surrogate 0xD800 cancels cleanly
        let _ = router.on_key(EVDEV_U, Some('U'), mods::CONTROL | mods::SHIFT);
        for (code, ch) in [(32, 'd'), (9, '8'), (11, '0'), (11, '0')] {
            let _ = router.on_key(code, Some(ch), 0);
        }
        assert_eq!(router.on_key(EVDEV_ENTER, None, 0), ImeAction::Cancel);
        assert!(!router.is_composing());

        // 4. StaticTableIme: k + a -> Commit("か"); n + i + h + o + n -> candidate selection
        router.set_provider(Box::new(StaticTableIme::romaji_hiragana()));
        assert_eq!(router.mode(), ImeMode::Table("romaji-hiragana"));

        let k_act = router.on_key(37, Some('k'), 0);
        assert!(matches!(
            k_act,
            ImeAction::UpdatePreedit { ref preedit, .. } if preedit.text == "k"
        ));
        assert_eq!(router.on_key(30, Some('a'), 0), ImeAction::Commit("か".into()));

        let mut last = ImeAction::Passthrough;
        for (code, ch) in [(49, 'n'), (23, 'i'), (35, 'h'), (24, 'o'), (49, 'n')] {
            last = router.on_key(code, Some(ch), 0);
        }
        match last {
            ImeAction::UpdatePreedit { preedit, candidates, selected } => {
                assert_eq!(preedit.text, "nihon");
                assert_eq!(selected, 0);
                assert!(candidates.iter().any(|c| c.label == "日本"));
                assert!(candidates.iter().any(|c| c.label == "にほん"));
            }
            other => panic!("expected UpdatePreedit for nihon, got {other:?}"),
        }
        // Move to candidate #1 ("にほん") and commit via Enter
        let moved = router.on_key(EVDEV_ARROW_DOWN, None, 0);
        assert!(matches!(moved, ImeAction::UpdatePreedit { selected: 1, .. }));
        assert_eq!(router.on_key(EVDEV_ENTER, None, 0), ImeAction::Commit("にほん".into()));
    }
}
