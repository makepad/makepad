//! International keyboard layout engine, dead-key composer, modifier tracker, and monotonic
//! key-repeat tracker.
//!
//! Strictly `#![no_std]`, `#![forbid(unsafe_code)]`, and zero heap allocations so the kernel,
//! UEFI loader, `relax_host`, `makepad-os-wm`, and desktop apps can share it directly.
#![forbid(unsafe_code)]

use crate::keymap_tables;

pub use crate::keymap_tables::compose_dead_key;

/// Modifier bitfield constants exported by `ModifierState::to_wm_mods` (matches `WmInputEvent::mods`).
pub const WM_MOD_SHIFT: u32 = 1;
pub const WM_MOD_CONTROL: u32 = 2;
pub const WM_MOD_ALT: u32 = 4;
pub const WM_MOD_LOGO: u32 = 8;
pub const WM_MOD_ALTGR: u32 = 16;
pub const WM_MOD_CAPS_LOCK: u32 = 32;
pub const WM_MOD_NUM_LOCK: u32 = 64;
pub const WM_MOD_REPEAT: u32 = 128;

/// Linux evdev keycodes used by modifier, cancel, and repeat logic.
pub mod evdev_key {
    pub const KEY_ESC: u16 = 1;
    pub const KEY_1: u16 = 2;
    pub const KEY_2: u16 = 3;
    pub const KEY_3: u16 = 4;
    pub const KEY_4: u16 = 5;
    pub const KEY_5: u16 = 6;
    pub const KEY_6: u16 = 7;
    pub const KEY_7: u16 = 8;
    pub const KEY_8: u16 = 9;
    pub const KEY_9: u16 = 10;
    pub const KEY_0: u16 = 11;
    pub const KEY_MINUS: u16 = 12;
    pub const KEY_EQUAL: u16 = 13;
    pub const KEY_BACKSPACE: u16 = 14;
    pub const KEY_TAB: u16 = 15;
    pub const KEY_Q: u16 = 16;
    pub const KEY_W: u16 = 17;
    pub const KEY_E: u16 = 18;
    pub const KEY_R: u16 = 19;
    pub const KEY_T: u16 = 20;
    pub const KEY_Y: u16 = 21;
    pub const KEY_U: u16 = 22;
    pub const KEY_I: u16 = 23;
    pub const KEY_O: u16 = 24;
    pub const KEY_P: u16 = 25;
    pub const KEY_LEFTBRACE: u16 = 26;
    pub const KEY_RIGHTBRACE: u16 = 27;
    pub const KEY_ENTER: u16 = 28;
    pub const KEY_LEFTCTRL: u16 = 29;
    pub const KEY_A: u16 = 30;
    pub const KEY_S: u16 = 31;
    pub const KEY_D: u16 = 32;
    pub const KEY_F: u16 = 33;
    pub const KEY_G: u16 = 34;
    pub const KEY_H: u16 = 35;
    pub const KEY_J: u16 = 36;
    pub const KEY_K: u16 = 37;
    pub const KEY_L: u16 = 38;
    pub const KEY_SEMICOLON: u16 = 39;
    pub const KEY_APOSTROPHE: u16 = 40;
    pub const KEY_GRAVE: u16 = 41;
    pub const KEY_LEFTSHIFT: u16 = 42;
    pub const KEY_BACKSLASH: u16 = 43;
    pub const KEY_Z: u16 = 44;
    pub const KEY_X: u16 = 45;
    pub const KEY_C: u16 = 46;
    pub const KEY_V: u16 = 47;
    pub const KEY_B: u16 = 48;
    pub const KEY_N: u16 = 49;
    pub const KEY_M: u16 = 50;
    pub const KEY_COMMA: u16 = 51;
    pub const KEY_DOT: u16 = 52;
    pub const KEY_SLASH: u16 = 53;
    pub const KEY_RIGHTSHIFT: u16 = 54;
    pub const KEY_LEFTALT: u16 = 56;
    pub const KEY_SPACE: u16 = 57;
    pub const KEY_CAPSLOCK: u16 = 58;
    pub const KEY_NUMLOCK: u16 = 69;
    pub const KEY_SCROLLLOCK: u16 = 70;
    pub const KEY_102ND: u16 = 86;
    pub const KEY_RIGHTCTRL: u16 = 97;
    pub const KEY_RIGHTALT: u16 = 100;
    pub const KEY_LEFTMETA: u16 = 125;
    pub const KEY_RIGHTMETA: u16 = 126;
}

/// Supported built-in international keyboard layouts.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyboardLayout {
    UsQwerty = 0,
    UkQwerty = 1,
    DeQwertz = 2,
    FrAzerty = 3,
    NlUsIntl = 4,
}

impl KeyboardLayout {
    pub const ALL: [Self; 5] = [
        Self::UsQwerty,
        Self::UkQwerty,
        Self::DeQwertz,
        Self::FrAzerty,
        Self::NlUsIntl,
    ];

    pub const fn code(self) -> &'static str {
        match self {
            Self::UsQwerty => "us",
            Self::UkQwerty => "gb",
            Self::DeQwertz => "de",
            Self::FrAzerty => "fr",
            Self::NlUsIntl => "nl-us-intl",
        }
    }

    pub const fn display_name(self) -> &'static str {
        match self {
            Self::UsQwerty => "English (US)",
            Self::UkQwerty => "English (UK)",
            Self::DeQwertz => "Deutsch (DE)",
            Self::FrAzerty => "Francais (FR)",
            Self::NlUsIntl => "Nederlands (US-Intl)",
        }
    }

    pub fn from_code(s: &str) -> Option<Self> {
        match s {
            "us" | "en-us" | "us-qwerty" => Some(Self::UsQwerty),
            "gb" | "uk" | "en-gb" | "uk-qwerty" => Some(Self::UkQwerty),
            "de" | "de-de" | "de-qwertz" => Some(Self::DeQwertz),
            "fr" | "fr-fr" | "fr-azerty" => Some(Self::FrAzerty),
            "nl-us-intl" | "us-intl" | "nl" | "nl-nl" => Some(Self::NlUsIntl),
            _ => None,
        }
    }

    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::UsQwerty),
            1 => Some(Self::UkQwerty),
            2 => Some(Self::DeQwertz),
            3 => Some(Self::FrAzerty),
            4 => Some(Self::NlUsIntl),
            _ => None,
        }
    }
}

/// Physical modifier and lock-key state tracked across left and right keys independently.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ModifierState {
    pub l_shift: bool,
    pub r_shift: bool,
    pub l_ctrl: bool,
    pub r_ctrl: bool,
    pub l_alt: bool,
    /// `evdev::KEY_RIGHTALT (100)`: AltGr on UK/DE/FR/NL-Intl, Alt on US.
    pub r_alt_gr: bool,
    pub l_logo: bool,
    pub r_logo: bool,
    pub caps_lock: bool,
    pub num_lock: bool,
}

impl ModifierState {
    pub const fn shift(self) -> bool {
        self.l_shift || self.r_shift
    }

    pub const fn ctrl(self) -> bool {
        self.l_ctrl || self.r_ctrl
    }

    pub const fn alt(self, layout: KeyboardLayout) -> bool {
        self.l_alt || (matches!(layout, KeyboardLayout::UsQwerty) && self.r_alt_gr)
    }

    pub const fn alt_gr(self, layout: KeyboardLayout) -> bool {
        !matches!(layout, KeyboardLayout::UsQwerty) && self.r_alt_gr
    }

    pub const fn logo(self) -> bool {
        self.l_logo || self.r_logo
    }

    /// Export to `WmInputEvent::mods` bitfield (bits 0..3 unchanged; 4=ALTGR, 5=CAPS, 6=NUM).
    pub const fn to_wm_mods(self, layout: KeyboardLayout) -> u32 {
        let mut m = 0u32;
        if self.shift() {
            m |= WM_MOD_SHIFT;
        }
        if self.ctrl() {
            m |= WM_MOD_CONTROL;
        }
        if self.alt(layout) {
            m |= WM_MOD_ALT;
        }
        if self.logo() {
            m |= WM_MOD_LOGO;
        }
        if self.alt_gr(layout) {
            m |= WM_MOD_ALTGR;
        }
        if self.caps_lock {
            m |= WM_MOD_CAPS_LOCK;
        }
        if self.num_lock {
            m |= WM_MOD_NUM_LOCK;
        }
        m
    }
}

/// Dead-key accent state for multi-keystroke diacritic composition.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum DeadKey {
    Acute = 0,
    Grave = 1,
    Circumflex = 2,
    Diaeresis = 3,
    Tilde = 4,
    Cedilla = 5,
    Ring = 6,
    Caron = 7,
}

impl DeadKey {
    /// Standalone character emitted when combined with Space or on fallback.
    pub const fn spacing_char(self) -> char {
        match self {
            Self::Acute => '\'',
            Self::Grave => '`',
            Self::Circumflex => '^',
            Self::Diaeresis => '"',
            Self::Tilde => '~',
            Self::Cedilla => '¸',
            Self::Ring => '°',
            Self::Caron => 'ˇ',
        }
    }

    /// Visual glyph rendered as underlined preedit composition while awaiting the base key.
    pub const fn combining_preview(self) -> char {
        match self {
            Self::Acute => '´',
            Self::Grave => '`',
            Self::Circumflex => '^',
            Self::Diaeresis => '¨',
            Self::Tilde => '~',
            Self::Cedilla => '¸',
            Self::Ring => '°',
            Self::Caron => 'ˇ',
        }
    }
}

/// One level entry in a 4-level keymap table (base, Shift, AltGr, Shift+AltGr).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeySym {
    None,
    Char(char),
    Dead(DeadKey),
}

/// Output of translating one evdev key-down (or repeat) event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyTranslateOutcome {
    /// No text produced (modifier, navigation, Ctrl/Alt/Logo chord, or key release).
    NoText,
    /// Dead key entered; display `preview` as underlined preedit composition.
    DeadPending { dead: DeadKey, preview: char },
    /// One character committed (normal key or dead-key composed `'`+`e` -> `'é'`).
    CommitOne(char),
    /// Dead key did not combine with base key (e.g. `'` + `q` -> `"'q"`): emit both in order.
    CommitTwo(char, char),
    /// Pending dead key was cancelled (e.g. Escape or Backspace).
    DeadCancelled,
}

/// Stateful international keymap & dead-key translation engine (zero heap allocations).
#[derive(Clone, Copy, Debug)]
pub struct KeymapEngine {
    layout: KeyboardLayout,
    mods: ModifierState,
    pending_dead: Option<DeadKey>,
}

impl KeymapEngine {
    pub const fn new(layout: KeyboardLayout) -> Self {
        Self {
            layout,
            mods: ModifierState {
                l_shift: false,
                r_shift: false,
                l_ctrl: false,
                r_ctrl: false,
                l_alt: false,
                r_alt_gr: false,
                l_logo: false,
                r_logo: false,
                caps_lock: false,
                num_lock: false,
            },
            pending_dead: None,
        }
    }

    /// Switch active layout and clear any pending dead-key accent.
    pub fn set_layout(&mut self, layout: KeyboardLayout) {
        self.layout = layout;
        self.pending_dead = None;
    }

    pub const fn layout(&self) -> KeyboardLayout {
        self.layout
    }

    pub const fn modifiers(&self) -> ModifierState {
        self.mods
    }

    pub const fn pending_dead(&self) -> Option<DeadKey> {
        self.pending_dead
    }

    /// Clear any pending dead key. Returns `true` if one was active.
    pub fn clear_dead(&mut self) -> bool {
        self.pending_dead.take().is_some()
    }

    /// Export current modifier bits (`WmInputEvent::mods`), optionally tagging autorepeat.
    pub const fn wm_mods(&self, is_repeat: bool) -> u32 {
        let m = self.mods.to_wm_mods(self.layout);
        if is_repeat { m | WM_MOD_REPEAT } else { m }
    }

    /// Process an evdev key event (`code`: Linux evdev `0..=255`, `pressed`: true on down/repeat,
    /// `is_repeat`: true on autorepeat so CapsLock/NumLock do not toggle on hold).
    pub fn process_key(&mut self, evdev_code: u16, pressed: bool, is_repeat: bool) -> KeyTranslateOutcome {
        match evdev_code {
            evdev_key::KEY_LEFTSHIFT => {
                self.mods.l_shift = pressed;
                return KeyTranslateOutcome::NoText;
            }
            evdev_key::KEY_RIGHTSHIFT => {
                self.mods.r_shift = pressed;
                return KeyTranslateOutcome::NoText;
            }
            evdev_key::KEY_LEFTCTRL => {
                self.mods.l_ctrl = pressed;
                return KeyTranslateOutcome::NoText;
            }
            evdev_key::KEY_RIGHTCTRL => {
                self.mods.r_ctrl = pressed;
                return KeyTranslateOutcome::NoText;
            }
            evdev_key::KEY_LEFTALT => {
                self.mods.l_alt = pressed;
                return KeyTranslateOutcome::NoText;
            }
            evdev_key::KEY_RIGHTALT => {
                self.mods.r_alt_gr = pressed;
                return KeyTranslateOutcome::NoText;
            }
            evdev_key::KEY_LEFTMETA => {
                self.mods.l_logo = pressed;
                return KeyTranslateOutcome::NoText;
            }
            evdev_key::KEY_RIGHTMETA => {
                self.mods.r_logo = pressed;
                return KeyTranslateOutcome::NoText;
            }
            evdev_key::KEY_CAPSLOCK => {
                if pressed && !is_repeat {
                    self.mods.caps_lock = !self.mods.caps_lock;
                }
                return KeyTranslateOutcome::NoText;
            }
            evdev_key::KEY_NUMLOCK => {
                if pressed && !is_repeat {
                    self.mods.num_lock = !self.mods.num_lock;
                }
                return KeyTranslateOutcome::NoText;
            }
            _ => {}
        }

        if !pressed {
            return KeyTranslateOutcome::NoText;
        }

        // Ctrl, Alt (non-AltGr), or Logo chords never produce direct typed text.
        if self.mods.ctrl() || self.mods.alt(self.layout) || self.mods.logo() {
            return KeyTranslateOutcome::NoText;
        }

        // Escape or Backspace cancels a pending dead key cleanly.
        if matches!(evdev_code, evdev_key::KEY_ESC | evdev_key::KEY_BACKSPACE) {
            if self.pending_dead.take().is_some() {
                return KeyTranslateOutcome::DeadCancelled;
            }
            return KeyTranslateOutcome::NoText;
        }

        match keymap_tables::lookup_key(self.layout, evdev_code, self.mods) {
            KeySym::None => KeyTranslateOutcome::NoText,
            KeySym::Dead(dead) => {
                if let Some(prev) = self.pending_dead.take() {
                    if prev == dead {
                        KeyTranslateOutcome::CommitOne(prev.spacing_char())
                    } else {
                        KeyTranslateOutcome::CommitTwo(prev.spacing_char(), dead.spacing_char())
                    }
                } else {
                    self.pending_dead = Some(dead);
                    KeyTranslateOutcome::DeadPending {
                        dead,
                        preview: dead.combining_preview(),
                    }
                }
            }
            KeySym::Char(ch) => {
                if let Some(prev) = self.pending_dead.take() {
                    if let Some(composed) = compose_dead_key(prev, ch) {
                        KeyTranslateOutcome::CommitOne(composed)
                    } else {
                        KeyTranslateOutcome::CommitTwo(prev.spacing_char(), ch)
                    }
                } else {
                    KeyTranslateOutcome::CommitOne(ch)
                }
            }
        }
    }
}

/// Hard per-poll repeat burst cap to prevent key storms after VM pause or CPU stall.
pub const KEY_REPEAT_MAX_BURST: usize = 4;

/// Returns `true` if `evdev_code` is a pure modifier or lock key that must never autorepeat.
pub const fn is_modifier_evdev(evdev_code: u16) -> bool {
    matches!(
        evdev_code,
        evdev_key::KEY_LEFTCTRL
            | evdev_key::KEY_RIGHTCTRL
            | evdev_key::KEY_LEFTSHIFT
            | evdev_key::KEY_RIGHTSHIFT
            | evdev_key::KEY_LEFTALT
            | evdev_key::KEY_RIGHTALT
            | evdev_key::KEY_LEFTMETA
            | evdev_key::KEY_RIGHTMETA
            | evdev_key::KEY_CAPSLOCK
            | evdev_key::KEY_NUMLOCK
            | evdev_key::KEY_SCROLLLOCK
    )
}

/// Delay and cadence configuration for `KeyRepeatTracker`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyRepeatConfig {
    /// Initial hold delay before first repeat (default 400 ms).
    pub delay_ns: u64,
    /// Interval between subsequent repeats (default ~33.33 ms = 30 Hz).
    pub interval_ns: u64,
    pub enabled: bool,
}

impl KeyRepeatConfig {
    pub const DEFAULT: Self = Self {
        delay_ns: 400_000_000,
        interval_ns: 33_333_333,
        enabled: true,
    };
}

impl Default for KeyRepeatConfig {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Pure monotonic key-repeat state machine (`#![no_std]`, zero allocations).
#[derive(Clone, Copy, Debug)]
pub struct KeyRepeatTracker {
    cfg: KeyRepeatConfig,
    held_evdev: Option<u16>,
    next_fire_ns: u64,
}

impl KeyRepeatTracker {
    pub const fn new(cfg: KeyRepeatConfig) -> Self {
        Self {
            cfg,
            held_evdev: None,
            next_fire_ns: 0,
        }
    }

    pub fn set_config(&mut self, cfg: KeyRepeatConfig) {
        self.cfg = cfg;
        if !cfg.enabled {
            self.held_evdev = None;
        }
    }

    pub const fn config(&self) -> KeyRepeatConfig {
        self.cfg
    }

    /// Call on physical press/release. Ignores pure modifiers (Shift/Ctrl/Alt/Meta/Caps/NumLock).
    pub fn on_key(&mut self, evdev_code: u16, pressed: bool, now_ns: u64) {
        if is_modifier_evdev(evdev_code) {
            return;
        }
        if pressed {
            self.held_evdev = Some(evdev_code);
            self.next_fire_ns = now_ns.saturating_add(self.cfg.delay_ns);
        } else if self.held_evdev == Some(evdev_code) {
            self.held_evdev = None;
        }
    }

    /// Cancel active repeat (call on window focus loss or VT switch).
    pub fn cancel(&mut self) {
        self.held_evdev = None;
    }

    /// Monotonic tick: emits up to `min(out.len(), 4)` due repeat evdev codes.
    pub fn poll(&mut self, now_ns: u64, out: &mut [u16]) -> usize {
        if !self.cfg.enabled || self.cfg.interval_ns == 0 || out.is_empty() {
            return 0;
        }
        let Some(code) = self.held_evdev else {
            return 0;
        };
        if now_ns < self.next_fire_ns {
            return 0;
        }
        let max_burst = out.len().min(KEY_REPEAT_MAX_BURST);
        let mut count = 0usize;
        while count < max_burst && now_ns >= self.next_fire_ns {
            out[count] = code;
            count += 1;
            self.next_fire_ns = self.next_fire_ns.saturating_add(self.cfg.interval_ns);
        }
        // Prevent repeat storms after a suspend or long stall: advance past stale backlog.
        if self.next_fire_ns <= now_ns {
            self.next_fire_ns = now_ns.saturating_add(self.cfg.interval_ns);
        }
        count
    }

    pub const fn next_deadline_ns(&self) -> Option<u64> {
        if self.cfg.enabled && self.held_evdev.is_some() {
            Some(self.next_fire_ns)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keymap::evdev_key::*;
    use crate::keymap_tables::DEAD_KEY_COMPOSE_TABLE;

    fn tap(eng: &mut KeymapEngine, code: u16) -> KeyTranslateOutcome {
        let out = eng.process_key(code, true, false);
        assert_eq!(eng.process_key(code, false, false), KeyTranslateOutcome::NoText);
        out
    }

    #[test]
    fn keymap_dead_compose_table_is_strictly_sorted() {
        for pair in DEAD_KEY_COMPOSE_TABLE.windows(2) {
            assert!(
                pair[0].0 < pair[1].0,
                "DEAD_KEY_COMPOSE_TABLE out of order: {:?} >= {:?}",
                pair[0].0,
                pair[1].0
            );
        }
    }

    #[test]
    fn keymap_all_five_layouts_core_and_altgr_symbols() {
        // Layout metadata round-trip
        for layout in KeyboardLayout::ALL {
            assert_eq!(KeyboardLayout::from_code(layout.code()), Some(layout));
            assert!(!layout.display_name().is_empty());
        }

        // 1. UsQwerty
        let mut us = KeymapEngine::new(KeyboardLayout::UsQwerty);
        assert_eq!(tap(&mut us, KEY_APOSTROPHE), KeyTranslateOutcome::CommitOne('\''));
        us.process_key(KEY_LEFTSHIFT, true, false);
        assert_eq!(tap(&mut us, KEY_2), KeyTranslateOutcome::CommitOne('@'));
        assert_eq!(tap(&mut us, KEY_3), KeyTranslateOutcome::CommitOne('#'));
        us.process_key(KEY_LEFTSHIFT, false, false);
        // RightAlt acts as Alt (not AltGr) on US
        us.process_key(KEY_RIGHTALT, true, false);
        assert!(us.modifiers().alt(KeyboardLayout::UsQwerty));
        assert!(!us.modifiers().alt_gr(KeyboardLayout::UsQwerty));
        assert_eq!(tap(&mut us, KEY_5), KeyTranslateOutcome::NoText);
        us.process_key(KEY_RIGHTALT, false, false);

        // 2. UkQwerty: Shift+3='£', Shift+2='"', Shift+'='@', AltGr+4='€', 102ND='\'/'|', BACKSLASH='#'/'~'
        let mut uk = KeymapEngine::new(KeyboardLayout::UkQwerty);
        assert_eq!(tap(&mut uk, KEY_102ND), KeyTranslateOutcome::CommitOne('\\'));
        assert_eq!(tap(&mut uk, KEY_BACKSLASH), KeyTranslateOutcome::CommitOne('#'));
        uk.process_key(KEY_LEFTSHIFT, true, false);
        assert_eq!(tap(&mut uk, KEY_3), KeyTranslateOutcome::CommitOne('£'));
        assert_eq!(tap(&mut uk, KEY_2), KeyTranslateOutcome::CommitOne('"'));
        assert_eq!(tap(&mut uk, KEY_APOSTROPHE), KeyTranslateOutcome::CommitOne('@'));
        assert_eq!(tap(&mut uk, KEY_102ND), KeyTranslateOutcome::CommitOne('|'));
        assert_eq!(tap(&mut uk, KEY_BACKSLASH), KeyTranslateOutcome::CommitOne('~'));
        uk.process_key(KEY_LEFTSHIFT, false, false);
        uk.process_key(KEY_RIGHTALT, true, false);
        assert!(uk.modifiers().alt_gr(KeyboardLayout::UkQwerty));
        assert_eq!(tap(&mut uk, KEY_4), KeyTranslateOutcome::CommitOne('€'));
        uk.process_key(KEY_RIGHTALT, false, false);

        // 3. DeQwertz: Y<->Z, ü/ö/ä/ß, AltGr+Q='@', AltGr+E='€', AltGr+7..0='{}[]', KEY_102ND='<'/'>'/'|'
        let mut de = KeymapEngine::new(KeyboardLayout::DeQwertz);
        assert_eq!(tap(&mut de, KEY_Y), KeyTranslateOutcome::CommitOne('z'));
        assert_eq!(tap(&mut de, KEY_Z), KeyTranslateOutcome::CommitOne('y'));
        assert_eq!(tap(&mut de, KEY_LEFTBRACE), KeyTranslateOutcome::CommitOne('ü'));
        assert_eq!(tap(&mut de, KEY_SEMICOLON), KeyTranslateOutcome::CommitOne('ö'));
        assert_eq!(tap(&mut de, KEY_APOSTROPHE), KeyTranslateOutcome::CommitOne('ä'));
        assert_eq!(tap(&mut de, KEY_MINUS), KeyTranslateOutcome::CommitOne('ß'));
        assert_eq!(tap(&mut de, KEY_102ND), KeyTranslateOutcome::CommitOne('<'));
        de.process_key(KEY_RIGHTALT, true, false);
        assert_eq!(tap(&mut de, KEY_Q), KeyTranslateOutcome::CommitOne('@'));
        assert_eq!(tap(&mut de, KEY_E), KeyTranslateOutcome::CommitOne('€'));
        assert_eq!(tap(&mut de, KEY_7), KeyTranslateOutcome::CommitOne('{'));
        assert_eq!(tap(&mut de, KEY_8), KeyTranslateOutcome::CommitOne('['));
        assert_eq!(tap(&mut de, KEY_9), KeyTranslateOutcome::CommitOne(']'));
        assert_eq!(tap(&mut de, KEY_0), KeyTranslateOutcome::CommitOne('}'));
        assert_eq!(tap(&mut de, KEY_MINUS), KeyTranslateOutcome::CommitOne('\\'));
        assert_eq!(tap(&mut de, KEY_102ND), KeyTranslateOutcome::CommitOne('|'));
        de.process_key(KEY_RIGHTALT, false, false);

        // 4. FrAzerty: A<->Q, Z<->W, M at ';', unshifted é/ç/à, AltGr+E='€'
        let mut fr = KeymapEngine::new(KeyboardLayout::FrAzerty);
        assert_eq!(tap(&mut fr, KEY_Q), KeyTranslateOutcome::CommitOne('a'));
        assert_eq!(tap(&mut fr, KEY_A), KeyTranslateOutcome::CommitOne('q'));
        assert_eq!(tap(&mut fr, KEY_W), KeyTranslateOutcome::CommitOne('z'));
        assert_eq!(tap(&mut fr, KEY_Z), KeyTranslateOutcome::CommitOne('w'));
        assert_eq!(tap(&mut fr, KEY_SEMICOLON), KeyTranslateOutcome::CommitOne('m'));
        assert_eq!(tap(&mut fr, KEY_2), KeyTranslateOutcome::CommitOne('é'));
        assert_eq!(tap(&mut fr, KEY_9), KeyTranslateOutcome::CommitOne('ç'));
        assert_eq!(tap(&mut fr, KEY_0), KeyTranslateOutcome::CommitOne('à'));
        fr.process_key(KEY_RIGHTALT, true, false);
        assert_eq!(tap(&mut fr, KEY_E), KeyTranslateOutcome::CommitOne('€'));
        fr.process_key(KEY_RIGHTALT, false, false);

        // 5. NlUsIntl: AltGr+5='€', AltGr+n='ñ', AltGr+e='é', AltGr+s='ß', AltGr+,='ç'
        let mut nl = KeymapEngine::new(KeyboardLayout::NlUsIntl);
        nl.process_key(KEY_RIGHTALT, true, false);
        assert_eq!(tap(&mut nl, KEY_5), KeyTranslateOutcome::CommitOne('€'));
        assert_eq!(tap(&mut nl, KEY_N), KeyTranslateOutcome::CommitOne('ñ'));
        assert_eq!(tap(&mut nl, KEY_E), KeyTranslateOutcome::CommitOne('é'));
        assert_eq!(tap(&mut nl, KEY_A), KeyTranslateOutcome::CommitOne('á'));
        assert_eq!(tap(&mut nl, KEY_O), KeyTranslateOutcome::CommitOne('ó'));
        assert_eq!(tap(&mut nl, KEY_U), KeyTranslateOutcome::CommitOne('ú'));
        assert_eq!(tap(&mut nl, KEY_S), KeyTranslateOutcome::CommitOne('ß'));
        assert_eq!(tap(&mut nl, KEY_COMMA), KeyTranslateOutcome::CommitOne('ç'));
        nl.process_key(KEY_RIGHTALT, false, false);
    }

    #[test]
    fn keymap_dead_key_composition_and_fallback() {
        let mut nl = KeymapEngine::new(KeyboardLayout::NlUsIntl);

        // ' + e -> 'é'
        assert_eq!(
            tap(&mut nl, KEY_APOSTROPHE),
            KeyTranslateOutcome::DeadPending { dead: DeadKey::Acute, preview: '´' }
        );
        assert_eq!(nl.pending_dead(), Some(DeadKey::Acute));
        assert_eq!(tap(&mut nl, KEY_E), KeyTranslateOutcome::CommitOne('é'));
        assert_eq!(nl.pending_dead(), None);

        // ' + c -> 'ç' (US-Intl standard)
        assert!(matches!(tap(&mut nl, KEY_APOSTROPHE), KeyTranslateOutcome::DeadPending { .. }));
        assert_eq!(tap(&mut nl, KEY_C), KeyTranslateOutcome::CommitOne('ç'));

        // " + u -> 'ü'
        nl.process_key(KEY_LEFTSHIFT, true, false);
        assert_eq!(
            tap(&mut nl, KEY_APOSTROPHE),
            KeyTranslateOutcome::DeadPending { dead: DeadKey::Diaeresis, preview: '¨' }
        );
        nl.process_key(KEY_LEFTSHIFT, false, false);
        assert_eq!(tap(&mut nl, KEY_U), KeyTranslateOutcome::CommitOne('ü'));

        // ~ + n -> 'ñ'
        nl.process_key(KEY_LEFTSHIFT, true, false);
        assert_eq!(
            tap(&mut nl, KEY_GRAVE),
            KeyTranslateOutcome::DeadPending { dead: DeadKey::Tilde, preview: '~' }
        );
        nl.process_key(KEY_LEFTSHIFT, false, false);
        assert_eq!(tap(&mut nl, KEY_N), KeyTranslateOutcome::CommitOne('ñ'));

        // ' + ' ' -> '\''
        assert!(matches!(tap(&mut nl, KEY_APOSTROPHE), KeyTranslateOutcome::DeadPending { .. }));
        assert_eq!(tap(&mut nl, KEY_SPACE), KeyTranslateOutcome::CommitOne('\''));

        // ' + q -> CommitTwo('\'', 'q')
        assert!(matches!(tap(&mut nl, KEY_APOSTROPHE), KeyTranslateOutcome::DeadPending { .. }));
        assert_eq!(tap(&mut nl, KEY_Q), KeyTranslateOutcome::CommitTwo('\'', 'q'));

        // ' + Esc -> DeadCancelled
        assert!(matches!(tap(&mut nl, KEY_APOSTROPHE), KeyTranslateOutcome::DeadPending { .. }));
        assert_eq!(tap(&mut nl, KEY_ESC), KeyTranslateOutcome::DeadCancelled);
        assert_eq!(nl.pending_dead(), None);

        // ' + Backspace -> DeadCancelled
        assert!(matches!(tap(&mut nl, KEY_APOSTROPHE), KeyTranslateOutcome::DeadPending { .. }));
        assert_eq!(tap(&mut nl, KEY_BACKSPACE), KeyTranslateOutcome::DeadCancelled);
        assert_eq!(nl.pending_dead(), None);
    }

    #[test]
    fn keymap_capslock_and_ctrl_chord_invariants() {
        let mut us = KeymapEngine::new(KeyboardLayout::UsQwerty);

        // Toggle CapsLock on
        assert_eq!(us.process_key(KEY_CAPSLOCK, true, false), KeyTranslateOutcome::NoText);
        assert!(us.modifiers().caps_lock);
        assert_ne!(us.modifiers().to_wm_mods(KeyboardLayout::UsQwerty) & WM_MOD_CAPS_LOCK, 0);

        // Repeat on CapsLock must NOT toggle it off
        assert_eq!(us.process_key(KEY_CAPSLOCK, true, true), KeyTranslateOutcome::NoText);
        assert!(us.modifiers().caps_lock);
        us.process_key(KEY_CAPSLOCK, false, false);

        // Alphabetic inverts (a -> A), digits do NOT (1 -> 1)
        assert_eq!(tap(&mut us, KEY_A), KeyTranslateOutcome::CommitOne('A'));
        assert_eq!(tap(&mut us, KEY_1), KeyTranslateOutcome::CommitOne('1'));
        // Shift + CapsLock gives lowercase 'a', shifted digit '!'
        us.process_key(KEY_LEFTSHIFT, true, false);
        assert_eq!(tap(&mut us, KEY_A), KeyTranslateOutcome::CommitOne('a'));
        assert_eq!(tap(&mut us, KEY_1), KeyTranslateOutcome::CommitOne('!'));
        us.process_key(KEY_LEFTSHIFT, false, false);

        // Toggle CapsLock off
        us.process_key(KEY_CAPSLOCK, true, false);
        us.process_key(KEY_CAPSLOCK, false, false);
        assert!(!us.modifiers().caps_lock);

        // Ctrl+C returns NoText while setting WM_MOD_CONTROL
        us.process_key(KEY_LEFTCTRL, true, false);
        assert_ne!(us.modifiers().to_wm_mods(KeyboardLayout::UsQwerty) & WM_MOD_CONTROL, 0);
        assert_eq!(tap(&mut us, KEY_C), KeyTranslateOutcome::NoText);
        us.process_key(KEY_LEFTCTRL, false, false);
        assert_eq!(us.modifiers().to_wm_mods(KeyboardLayout::UsQwerty) & WM_MOD_CONTROL, 0);
    }

    #[test]
    fn key_repeat_delay_interval_cancel_and_burst_cap() {
        let mut rep = KeyRepeatTracker::new(KeyRepeatConfig::DEFAULT);
        let mut out = [0u16; 16];

        // Pure modifiers never repeat
        rep.on_key(KEY_LEFTSHIFT, true, 0);
        assert_eq!(rep.next_deadline_ns(), None);
        assert_eq!(rep.poll(1_000_000_000, &mut out), 0);
        rep.on_key(KEY_LEFTCTRL, true, 10);
        assert_eq!(rep.next_deadline_ns(), None);
        assert_eq!(rep.poll(2_000_000_000, &mut out), 0);

        // Press 'a' at t=0
        rep.on_key(KEY_A, true, 0);
        assert_eq!(rep.next_deadline_ns(), Some(400_000_000));
        assert_eq!(rep.poll(399_000_000, &mut out), 0);

        // First fire at t=400ms
        assert_eq!(rep.poll(400_000_000, &mut out), 1);
        assert_eq!(out[0], KEY_A);

        // Steady 33.33ms cadence thereafter
        assert_eq!(rep.poll(433_000_000, &mut out), 0);
        assert_eq!(rep.poll(433_333_333, &mut out), 1);
        assert_eq!(out[0], KEY_A);
        assert_eq!(rep.poll(466_666_666, &mut out), 1);
        assert_eq!(out[0], KEY_A);

        // Huge +5s jump caps burst to 4 and advances past stale backlog
        assert_eq!(rep.poll(5_466_666_666, &mut out), 4);
        assert_eq!(&out[..4], &[KEY_A, KEY_A, KEY_A, KEY_A]);
        assert_eq!(rep.poll(5_466_666_667, &mut out), 0);

        // Key-up stops immediately
        rep.on_key(KEY_A, false, 5_500_000_000);
        assert_eq!(rep.next_deadline_ns(), None);
        assert_eq!(rep.poll(6_000_000_000, &mut out), 0);

        // cancel() stops immediately too
        rep.on_key(KEY_E, true, 6_000_000_000);
        assert!(rep.next_deadline_ns().is_some());
        rep.cancel();
        assert_eq!(rep.next_deadline_ns(), None);
        assert_eq!(rep.poll(7_000_000_000, &mut out), 0);
    }
}
