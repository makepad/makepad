//! The virtual keyboard's gestures on a stand-in field and a clock the case moves, ported from
//! the Town phone keyboard's behavioural tests.

use super::emoji::EMOJI_CATEGORIES;
use super::engine::{KeyboardEngine, PanelMode, ShiftState, VirtualKeyboardOutput as Out, TRACKING_LABEL_ALPHA};
use super::layout::{
    compute_docked_metrics, compute_metrics, key_at, layout_emoji_panel, layout_layer, FlickAction, FlickDir, KeyKind, KeyRect,
    KeyboardDock, Layer, PanelRect, MAX_DOCKED_KEYBOARD_WIDTH, MAX_DOCKED_ROW_HEIGHT, MAX_KEYBOARD_WIDTH,
};
use super::predict::{InlineKind, Predictor, WORDS};
use crate::makepad_draw::{dvec2, Rect};
use crate::makepad_platform::display_context::{DevicePosture, FoldHinge};
use crate::makepad_platform::event::{CharOffset, ImeAction, SafeAreaInsets};
use crate::makepad_platform::ime::{ImeTextState, ImeVocabulary, InputMode, ReturnKeyType, TextInputConfig};

/// A chat composer: many lines, and the return key sends.
fn chat() -> TextInputConfig {
    let mut config = TextInputConfig::default();
    config.is_multiline = true;
    config.submit_on_enter = true;
    config.soft_keyboard.return_key_type = ReturnKeyType::Send;
    config
}

struct Rig {
    kb: KeyboardEngine,
    now: f64,
    id: u64,
    revision: u64,
    vocab: ImeVocabulary,
    out: Vec<Out>,
}

impl Rig {
    fn new(value: &str) -> Rig {
        Rig::with(value, chat(), ImeVocabulary::default())
    }

    fn with(value: &str, config: TextInputConfig, vocab: ImeVocabulary) -> Rig {
        let mut kb = KeyboardEngine::new();
        kb.resize(390.0, 844.0, SafeAreaInsets::default(), KeyboardDock::Bottom);
        let mut rig = Rig { kb, now: 1000.0, id: 0, revision: 0, vocab, out: Vec::new() };
        rig.config(config);
        let caret = value.chars().count();
        rig.sync(value, caret, caret);
        rig
    }

    fn config(&mut self, config: TextInputConfig) {
        self.kb.sync_context(config, None, (&self.vocab, 1));
    }

    /// The field's state as the host syncs it, under a new revision.
    fn sync(&mut self, text: &str, start: usize, end: usize) {
        self.revision += 1;
        let state = ImeTextState {
            text: text.to_string(),
            selection: CharOffset(start)..CharOffset(end),
            composition: None,
            revision: self.revision,
        };
        let config = *self.kb.config();
        self.kb.sync_context(config, Some(&state), (&self.vocab, 1));
    }

    /// The host applied the keyboard's edits and syncs them back.
    fn echo(&mut self) {
        let text = self.value().to_string();
        let (start, end) = self.kb.selection().unwrap();
        self.sync(&text, start, end);
    }

    fn value(&self) -> &str {
        self.kb.text().expect("the field syncs its text")
    }

    fn caret(&self) -> usize {
        self.kb.selection().unwrap().0
    }

    fn take(&mut self) -> Vec<Out> {
        std::mem::take(&mut self.out)
    }

    fn pass(&mut self, ms: f64) {
        self.now += ms;
        let out = self.kb.tick(self.now);
        self.out.extend(out);
    }

    fn key(&self, name: &str) -> KeyRect {
        self.kb
            .keys()
            .iter()
            .find(|k| match k.kind {
                KeyKind::Char { value, .. } => value == name,
                KeyKind::Shift => name == "shift",
                KeyKind::Backspace => name == "back",
                KeyKind::Space => name == "space",
                KeyKind::Return => name == "send",
                KeyKind::Layer { label, .. } | KeyKind::Flick { label, .. } => label == name,
            })
            .copied()
            .unwrap_or_else(|| panic!("no key {name}"))
    }

    /// The middle of the key with this character, kind or label.
    fn at(&self, name: &str) -> (f64, f64) {
        self.key(name).center()
    }

    fn down(&mut self, id: u64, x: f64, y: f64) {
        let out = self.kb.pointer_down(id, x, y, self.now);
        self.out.extend(out);
    }

    fn mv(&mut self, id: u64, x: f64, y: f64) {
        let out = self.kb.pointer_move(id, x, y, self.now);
        self.out.extend(out);
    }

    fn up(&mut self, id: u64, x: f64, y: f64) {
        let out = self.kb.pointer_up(id, Some(x), Some(y), self.now);
        self.out.extend(out);
    }

    fn tap_at(&mut self, (x, y): (f64, f64), held: f64) {
        self.id += 1;
        let id = self.id;
        self.down(id, x, y);
        self.pass(held);
        self.up(id, x, y);
        // Apart enough that no two taps read as a double tap.
        self.pass(400.0);
    }

    fn tap(&mut self, names: &[&str]) {
        for name in names {
            self.tap_at(self.at(name), 0.0);
        }
    }

    fn hold(&mut self, name: &str, held: f64) {
        self.tap_at(self.at(name), held);
    }

    fn tap_rect(&mut self, r: PanelRect) {
        self.tap_at((r.x + r.w / 2.0, r.y + r.h / 2.0), 0.0);
    }

    /// Two taps close together.
    fn twice(&mut self, name: &str) {
        for _ in 0..2 {
            let (x, y) = self.at(name);
            self.id += 1;
            let id = self.id;
            self.down(id, x, y);
            self.up(id, x, y);
            self.pass(20.0);
        }
        self.pass(400.0);
    }

    /// A finger that goes down in the middle of a key and lifts `dx`, `dy` away.
    fn flick(&mut self, name: &str, dx: f64, dy: f64) {
        let (x, y) = self.at(name);
        self.id += 1;
        let id = self.id;
        self.down(id, x, y);
        self.mv(id, x + dx, y + dy);
        self.up(id, x + dx, y + dy);
        self.pass(400.0);
    }
}

fn vocabulary(mentions: &[&str], channels: &[&str], lines: &[&str]) -> ImeVocabulary {
    let own = |list: &[&str]| list.iter().map(|s| s.to_string()).collect();
    ImeVocabulary { mentions: own(mentions), channels: own(channels), recent_words: own(lines) }
}

#[test]
fn keyboard_types_with_auto_shift_caps_lock_and_layers() {
    let mut k = Rig::new("");
    assert_eq!(k.kb.shift(), ShiftState::Once, "an empty field starts a sentence");
    k.tap(&["h", "i", "space", "@"]);
    assert_eq!(k.value(), "Hi @", "one tap types @");
    assert_eq!(k.take().last(), Some(&Out::InsertText("@".into())), "typing reaches the host as text");

    let mut k = Rig::new("");
    k.tap(&["o", "k"]);
    k.twice("space");
    k.tap(&["a"]);
    assert_eq!(k.value(), "Ok. A", "two spaces end the sentence and the next starts capital");

    let mut k = Rig::new("x ");
    k.tap(&["shift", "a", "b"]);
    k.twice("shift");
    assert_eq!(k.kb.shift(), ShiftState::Caps, "a double tap locks capitals");
    k.tap(&["c", "d", "shift", "e"]);
    assert_eq!(k.value(), "x AbCDe", "shift capitals one character, a double tap locks it");

    let mut k = Rig::new("x");
    k.tap(&["123", "5", "#+=", "{", "123", "$", "ABC", "q"]);
    assert_eq!(k.value(), "x5{$q", "the number and symbol layers type and lead back");
    assert_eq!(k.kb.layer(), Layer::Abc);

    let mut k = Rig::new("x");
    k.hold("q", 400.0);
    k.hold("a", 400.0);
    k.hold("p", 100.0);
    assert_eq!(k.value(), "x1#p", "a held key types its corner digit or symbol");
}

#[test]
fn keyboard_slides_to_neighbor_and_rolls_over_two_thumbs() {
    let mut k = Rig::new("x");
    let ((qx, qy), (wx, wy)) = (k.at("q"), k.at("w"));
    k.down(1, qx, qy);
    k.mv(1, wx, wy);
    k.up(1, wx, wy);
    assert_eq!(k.value(), "xw", "the key under the lifting finger is typed");
    k.down(2, qx, qy);
    k.up(2, -20.0, qy);
    assert_eq!(k.value(), "xw", "a lift off the keyboard types nothing");
    k.down(3, qx, qy);
    k.down(4, wx, wy);
    assert_eq!(k.value(), "xwq", "the second thumb down types the first key at once");
    k.up(3, qx, qy);
    k.up(4, wx, wy);
    assert_eq!(k.value(), "xwqw", "overlapping thumbs type in the order they came down");
    // Both edits went out before the host synced; its echo is no outside change.
    k.echo();
    assert_eq!(k.value(), "xwqw", "the echo of our own edits changes nothing");

    let m = *k.kb.metrics();
    assert_eq!(m.keys_height, 4.0 * m.row_height + 3.0 * m.gap, "four rows and their gaps");
    for layer in [Layer::Abc, Layer::Num, Layer::Sym] {
        let keys = layout_layer(&compute_metrics(390.0, 844.0, bottom(0.0), true), layer, InputMode::Text, true);
        assert!(
            keys.iter().all(|key| key.x >= 0.0 && key.x + key.w <= 390.01 && key.w >= 25.0),
            "every key of {layer:?} fits a narrow phone"
        );
    }
}

#[test]
fn keyboard_space_hold_scrubs_caret_and_dims_labels() {
    let mut k = Rig::new("hello world");
    let (x, y) = k.at("space");
    k.down(1, x, y);
    k.mv(1, x + 8.0, y);
    assert_eq!(k.kb.label_alpha(), 1.0, "labels stay before the hold");
    k.pass(300.0);
    assert!(k.kb.is_tracking(), "a still space bar starts moving the caret");
    assert_eq!(k.kb.label_alpha(), TRACKING_LABEL_ALPHA, "the labels dim while it does");
    k.take();
    k.mv(1, x - 45.0, y);
    assert_eq!(k.take(), vec![Out::MoveCaret { dx: -5, dy: 0 }], "five steps left go to the host");
    k.up(1, x - 45.0, y);
    assert_eq!(k.caret(), 6, "five steps left");
    assert_eq!(k.value(), "hello world", "the held space bar types nothing");
    assert_eq!(k.kb.label_alpha(), 1.0, "the labels come back");

    k.sync("abc\ndefgh", 9, 9);
    k.down(2, x, y);
    k.pass(300.0);
    k.take();
    k.mv(2, x, y - 20.0);
    assert_eq!(k.caret(), 3, "up a line, to that line's end");
    assert_eq!(k.take(), vec![Out::MoveCaret { dx: 0, dy: -1 }]);
    k.mv(2, x, y);
    k.up(2, x, y);
    assert_eq!(k.caret(), 7, "and down again at the same column");
}

#[test]
fn keyboard_moving_space_does_not_start_caret_scrub() {
    for dy in [0.0, -35.0] {
        let mut k = Rig::new("see the");
        let (x, y) = k.at("space");
        k.down(1, x, y);
        k.mv(1, x + 10.0, y + dy);
        if dy != 0.0 {
            k.mv(1, x + 10.0, y);
        }
        k.pass(300.0);
        assert!(!k.kb.is_tracking(), "a moved space bar never starts the caret hold (dy {dy})");
        k.mv(1, x + 24.0, y);
        k.up(1, x + 24.0, y);
        assert_eq!(k.value(), "see they ", "{}", if dy != 0.0 { "returning to space keeps the hold disarmed" } else { "a slow swipe takes the word" });
    }
}

#[test]
fn keyboard_backspace_repeats_accelerates_to_words_and_swipes_words() {
    let mut k = Rig::new("one two three four ");
    let (x, y) = k.at("back");
    k.down(1, x, y);
    assert_eq!(k.value(), "one two three four", "a press deletes at once");
    assert_eq!(k.take(), vec![Out::Backspace { word: false }]);
    k.pass(650.0);
    assert_eq!(k.value(), "one two three ", "holding repeats");
    k.pass(80.0);
    assert_eq!(k.value(), "one two ", "then takes whole words");
    assert_eq!(k.take().last(), Some(&Out::Backspace { word: true }), "a word at a time reaches the host");
    assert!(k.kb.next_timer_ms(k.now).is_some(), "the repeat stays armed while held");
    k.up(1, x, y);
    k.pass(1000.0);
    assert_eq!(k.value(), "one two ", "lifting stops it");
    assert_eq!(k.kb.next_timer_ms(k.now), None, "no timer is left");

    let mut k = Rig::new("a\u{1f44d}");
    k.tap(&["back"]);
    assert_eq!(k.value(), "a", "an emoji is one character");
    k.sync("ab cd", 1, 4);
    k.tap(&["x"]);
    assert_eq!((k.value(), k.caret()), ("axd", 2), "typed text replaces the selection, the caret after it");

    let mut k = Rig::new("one two three four");
    let (x, y) = k.at("back");
    k.down(1, x, y);
    assert_eq!(k.value(), "one two three fou", "the press deletes a character");
    k.mv(1, x - 10.0, y);
    assert_eq!(k.value(), "one two three fou", "a small slide does no more");
    k.mv(1, x - 20.0, y);
    assert_eq!(k.value(), "one two three ", "left takes the word");
    k.mv(1, x - 30.0, y);
    assert_eq!(k.value(), "one two three ", "once a step");
    k.mv(1, x - 48.0, y);
    assert_eq!(k.value(), "one two ", "the next step the next word");
    k.pass(2000.0);
    k.up(1, x - 48.0, y);
    assert_eq!(k.value(), "one two ", "a swipe stops the repeat");
}

#[test]
fn keyboard_at_key_flicks_punctuation_and_replaces_trailing_space() {
    let mut k = Rig::with("x ", chat(), vocabulary(&["Neon", "Rik"], &[], &[]));
    k.tap(&["@"]);
    assert_eq!(k.value(), "x @", "a tap types @");
    assert_eq!(k.kb.suggestions(), vec!["@Neon", "@Rik"], "and offers names at once");

    let mut k = Rig::new("x");
    k.flick("@", 5.0, -5.0);
    assert_eq!(k.value(), "x@", "a small wobble is still a tap");
    for (dx, dy, mark) in [(-30.0, 0.0, ","), (0.0, -30.0, "?"), (30.0, 0.0, "."), (0.0, 30.0, "!")] {
        for draft in ["hi", "hi "] {
            let mut k = Rig::new(draft);
            k.flick("@", dx, dy);
            assert_eq!(k.value(), format!("hi{mark} "), "a flick types its mark and one space after {draft:?}");
        }
    }
    let mut k = Rig::new("hi ");
    k.flick("@", -30.0, 0.0);
    assert_eq!(
        k.take(),
        vec![Out::ReplaceRange { start_chars: 2, end_chars: 3, text: ", ".into(), replaced_text: Some(" ".into()) }],
        "the mark takes the space's place in one edit"
    );
    let mut k = Rig::new("hi.");
    k.flick("@", 0.0, -30.0);
    k.flick("@", 0.0, 30.0);
    assert_eq!(k.value(), "hi.?! ", "marks follow each other closely");
    let mut k = Rig::new("hi\n");
    k.flick("@", 30.0, 0.0);
    assert_eq!(k.value(), "hi\n. ", "a new line is not pulled back");
}

#[test]
fn keyboard_menu_key_flicks_layers_emoji_and_hide() {
    let mut k = Rig::new("x");
    k.kb.set_has_dictate(true);
    let menu = |k: &Rig| *k.kb.keys().iter().find(|key| matches!(key.kind, KeyKind::Flick { teal: false, .. })).unwrap();
    let choices = |k: &Rig| {
        let kind = menu(k).kind;
        [FlickDir::Center, FlickDir::Up, FlickDir::Down, FlickDir::Left, FlickDir::Right]
            .map(|d| kind.flick_slot(d).map(|a| a.label()).unwrap_or(""))
            .join(",")
    };
    let bottom = |k: &Rig| k.kb.keys().iter().filter(|key| key.row == 3).map(|key| (key.x, key.w)).collect::<Vec<_>>();
    let rest = ",\u{2304} Hide,\u{1F3A4},\u{1F600}";
    let mut places = Vec::new();
    for (name, to, offers) in [("123", Layer::Num, "ABC,#+="), ("ABC", Layer::Abc, "123,#+=")] {
        places.push(bottom(&k));
        k.tap(&[name]);
        assert_eq!(k.kb.layer(), to, "a tap on {name}");
        assert_eq!(choices(&k), format!("{offers}{rest}"), "layers, Hide, dictation and emojis");
    }
    k.flick("123", 0.0, -30.0);
    assert_eq!(k.kb.layer(), Layer::Sym, "up from the letters");
    places.push(bottom(&k));
    assert_eq!(choices(&k), format!("ABC,123{rest}"), "from the symbols, up is the numbers");
    k.flick("ABC", 0.0, -30.0);
    assert_eq!(k.kb.layer(), Layer::Num, "up from the symbols");
    k.flick("ABC", 0.0, -30.0);
    assert_eq!(k.kb.layer(), Layer::Sym, "up from the numbers");
    k.tap(&["ABC"]);
    assert_eq!(k.kb.layer(), Layer::Abc, "a tap leads back to the letters");
    assert!(places.windows(2).all(|w| w[0] == w[1]), "the last row stays where it is on every layer");

    k.take();
    for layer in [Layer::Abc, Layer::Num] {
        k.kb.set_layer(layer);
        let name = if layer == Layer::Abc { "123" } else { "ABC" };
        k.flick(name, 0.0, 30.0);
        assert_eq!(k.kb.layer(), layer, "hiding changes no layer");
    }
    assert_eq!(k.take(), vec![Out::Dismiss, Out::Dismiss], "down hides the keyboard");

    for layer in [Layer::Abc, Layer::Num, Layer::Sym] {
        k.kb.set_layer(layer);
        let name = if layer == Layer::Abc { "123" } else { "ABC" };
        k.flick(name, -30.0, 0.0);
        assert_eq!(k.take(), vec![Out::Dictate], "left for the microphone on {layer:?}");
        k.flick(name, 30.0, 0.0);
        assert_eq!(k.kb.panel(), PanelMode::Emoji { category: 0, scroll_y: 0 }, "right for emojis on {layer:?}");
        let abc = k.kb.emoji_layout().abc;
        k.tap_rect(abc);
        assert_eq!(k.kb.panel(), PanelMode::Keys);
    }
    assert_eq!(k.value(), "x", "nothing was typed");

    k.kb.set_has_dictate(false);
    let KeyKind::Flick { left, hint, .. } = menu(&k).kind else { unreachable!() };
    assert_eq!((left, hint), (Some(FlickAction::Paste), "\u{1F4CB} \u{b7} \u{1F600}"),
        "without a dictation hook left pastes: no dead microphone");
    k.kb.set_layer(Layer::Abc);
    k.flick("123", -30.0, 0.0);
    assert_eq!(k.take(), vec![Out::Paste], "the host reads the clipboard");
    assert_eq!(k.value(), "x", "the engine types nothing of its own");
}

#[test]
fn keyboard_return_key_respects_return_key_type_and_manual_shift_newline() {
    let mut k = Rig::new("");
    assert!(k.kb.shift() == ShiftState::Once && !k.kb.returns_newline(), "a sentence's own capital leaves Send");
    assert_eq!(k.kb.return_key_label(), "Send");
    k.tap(&["send"]);
    assert_eq!(k.take(), vec![Out::Submit(ImeAction::Send)], "Send sends");
    assert_eq!(k.value(), "", "and types nothing");

    let mut k = Rig::new("ok");
    k.tap(&["send"]);
    k.tap(&["shift"]);
    assert!(k.kb.returns_newline(), "shift by hand offers a new line");
    assert_eq!(k.kb.return_key_label(), "\u{21b5}");
    k.echo();
    assert!(k.kb.returns_newline(), "the echo of our own state keeps the hand's shift");
    k.take();
    k.tap(&["send"]);
    assert_eq!(k.take(), vec![Out::Newline], "the new line reaches the host as one");
    assert!(k.value() == "ok\n" && !k.kb.returns_newline(), "once, then Send is back");
    assert_eq!(k.kb.shift(), ShiftState::Once, "the new line starts a capital");
    k.tap(&["send"]);
    assert_eq!(k.take(), vec![Out::Submit(ImeAction::Send)], "which does not turn Send");
    k.tap(&["shift"]);
    assert!(k.kb.returns_newline(), "a hand on that capital turns it");
    k.tap(&["a"]);
    assert!(!k.kb.returns_newline() && k.value() == "ok\nA", "a typed character gives Send back");
    k.tap(&["shift", "shift"]);
    assert!(!k.kb.returns_newline() && k.kb.shift() == ShiftState::Off, "so does shift off again");
    let (x, y) = k.at("send");
    k.take();
    k.down(90, x, y);
    k.up(90, x - 150.0, y);
    assert!(k.take().is_empty(), "a finger that slides off Send sends nothing");
    k.tap(&["shift"]);
    k.sync("ok\nA", 1, 1);
    assert!(!k.kb.returns_newline(), "an outside caret move forgets the hand's shift");

    for (kind, label, action) in [
        (ReturnKeyType::Search, "Search", ImeAction::Search),
        (ReturnKeyType::Go, "Go", ImeAction::Go),
        (ReturnKeyType::Next, "Next", ImeAction::Next),
        (ReturnKeyType::Done, "Done", ImeAction::Done),
    ] {
        let mut config = chat();
        config.soft_keyboard.return_key_type = kind;
        let mut k = Rig::with("q", config, ImeVocabulary::default());
        assert_eq!(k.kb.return_key_label(), label, "{kind:?}");
        k.tap(&["send"]);
        assert_eq!(k.take(), vec![Out::Submit(action)], "{kind:?} submits as {action:?}");
    }

    let mut notes = TextInputConfig::default();
    notes.is_multiline = true;
    let mut k = Rig::with("a", notes, ImeVocabulary::default());
    assert_eq!(k.kb.return_key_label(), "\u{21b5}", "a multiline field that does not submit types new lines");
    k.tap(&["send"]);
    assert_eq!((k.take(), k.value()), (vec![Out::Newline], "a\n"));

    let mut line = TextInputConfig::default();
    line.soft_keyboard.return_key_type = ReturnKeyType::Send;
    let mut k = Rig::with("a", line, ImeVocabulary::default());
    k.tap(&["shift"]);
    assert_eq!(k.kb.return_key_label(), "Send", "a one-line field never turns its return into a new line");
    assert_eq!(Rig::with("a", TextInputConfig::default(), ImeVocabulary::default()).kb.return_key_label(), "Done");
}

#[test]
fn keyboard_flicks_up_and_long_presses_for_alt_digits_and_symbols() {
    let mut k = Rig::new("x");
    for key in "qwertyuiopasdfghjkl".chars() {
        k.flick(&key.to_string(), 3.0, -24.0);
    }
    assert_eq!(k.value(), "x1234567890#/-_:;()'", "up off a letter, even past the keyboard's top");
    let ((qx, qy), (wx, _)) = (k.at("q"), k.at("w"));
    k.down(1, qx, qy);
    k.mv(1, wx, qy - 60.0);
    k.up(1, wx, qy - 60.0);
    assert!(k.value().ends_with('1'), "it stays the key the finger started on");
    k.down(2, qx, qy);
    k.pass(360.0);
    k.up(2, qx, qy);
    assert!(k.value().ends_with("11"), "holding does the same");
    k.down(3, qx, qy);
    k.mv(3, qx, qy - 30.0);
    k.mv(3, qx, qy);
    k.up(3, qx, qy);
    assert!(k.value().ends_with("11q"), "back down is the letter again");
    let before = k.value().to_string();
    k.flick("z", 0.0, -45.0);
    assert_eq!(k.value(), format!("{before}s"), "a key without a second character slides to its neighbour");
}

#[test]
fn keyboard_inline_offer_space_flick_both_directions_and_gravity() {
    let mut k = Rig::new("see tomorr");
    let offer = k.kb.inline_offer().unwrap();
    assert_eq!((offer.kind, offer.first.as_str(), offer.rest.as_str()), (Some(InlineKind::Ghost), "tomorrow", "ow"), "the rest of the word");
    k.flick("space", 40.0, 0.0);
    assert_eq!(k.value(), "see tomorrow ", "a flick along space takes it");
    let mut k = Rig::new("see teh");
    let offer = k.kb.inline_offer().unwrap();
    assert_eq!((offer.kind, offer.first.as_str(), offer.rest.as_str()), (Some(InlineKind::Fix), "the", ""), "a correction");
    assert!(offer.others.len() <= 2, "with at most two others");
    k.flick("space", 40.0, 0.0);
    assert_eq!(k.value(), "see the ", "taken the same way");
    k.flick("space", 40.0, 0.0);
    assert_eq!(k.value(), "see the  ", "with nothing offered it is a space");

    for (word, dx, dy, pick) in [("the", 16.0, 0.0, "they"), ("make", -16.0, 0.0, "makes"), ("its", 16.0, 16.0, "it's")] {
        let mut k = Rig::new(&format!("see {word}"));
        k.flick("space", dx, dy);
        assert_eq!(k.value(), format!("see {pick} "), "a threshold swipe takes the first alternative to {word}");
    }
    let mut k = Rig::new("see the");
    k.flick("space", 10.0, 0.0);
    assert_eq!(k.value(), "see the ", "a short slide types a space despite the alternative");
    let mut k = Rig::new("see hello");
    k.flick("space", -24.0, 0.0);
    assert_eq!(k.value(), "see hello ", "an exact match without chips gets a space");

    let mut k = Rig::new("see the");
    let (x, y) = k.at("space");
    k.down(1, x, y);
    k.mv(1, x + 28.0, y);
    k.mv(1, x + 10.0, y - 35.0);
    k.up(1, x + 10.0, y - 35.0);
    assert_eq!(k.value(), "see they ", "diagonal wobble over the letters keeps the swipe");
    for (side, neighbor) in [(-1.0, "@"), (1.0, "Send")] {
        let mut k = Rig::new("see the");
        let space = k.key("space");
        let start = x + side * (space.w / 2.0 - 1.0);
        let across = start + side * 10.0;
        k.down(1, start, y);
        k.mv(1, across, y);
        k.mv(1, start + side * 28.0, y);
        k.up(1, across, y);
        assert_eq!(k.value(), "see they ", "crossing onto {neighbor} and lifting there keeps the swipe");
        assert!(!k.take().iter().any(|o| matches!(o, Out::Submit(_))), "a space swipe never sends the draft");
    }
    let mut k = Rig::new("see the");
    let below = k.kb.metrics().total_height + 5.0;
    k.down(1, x, y);
    k.mv(1, x - 28.0, y);
    k.up(1, x, below);
    assert_eq!(k.value(), "see they ", "lifting below the keyboard keeps the swipe");

    let p = Predictor::new();
    let after = p.next_letters("th");
    let e = (b'e' - b'a') as usize;
    assert_eq!(after[e], 1.0, "the likeliest next letter weighs most");
    assert!(after.iter().all(|w| (0.0..=1.0).contains(w)) && after[(b'q' - b'a') as usize] == 0.0, "weights lie in 0..1");
    assert!(p.next_letters("@th").iter().all(|w| *w == 0.0), "none for a name");

    // The border beside the likely letter moves a little; no key's centre changes.
    let k = Rig::new("");
    let (w, e) = (k.key("w"), k.key("e"));
    let border = (w.x + w.w + e.x) / 2.0;
    let y = w.center().1;
    for (draft, near) in [("th", "e"), ("x ", "w")] {
        let mut rig = Rig::new(draft);
        rig.down(1, border - 2.0, y);
        rig.up(1, border - 2.0, y);
        assert_eq!(rig.value()[draft.len()..].to_lowercase(), near, "just left of the border after {draft:?}");
    }
    for key in "qwertyuiop".chars() {
        let mut rig = Rig::new("th");
        rig.tap(&[&key.to_string()]);
        assert_eq!(rig.value(), format!("th{key}"), "a tap in the middle is that key");
    }
}

#[test]
fn keyboard_double_space_ends_sentence_and_auto_shifts() {
    let mut k = Rig::new("");
    k.tap(&["o", "k"]);
    k.take();
    k.twice("space");
    assert_eq!(k.value(), "Ok. ", "the second space ends the sentence");
    assert_eq!(
        k.take().last(),
        Some(&Out::ReplaceRange { start_chars: 2, end_chars: 3, text: ". ".into(), replaced_text: Some(" ".into()) }),
        "the stop takes the first space's place"
    );
    assert_eq!(k.kb.shift(), ShiftState::Once, "and the next sentence starts capital");
    k.tap(&["a"]);
    assert_eq!(k.value(), "Ok. A");

    let mut k = Rig::new("hi");
    k.tap(&["space", "space"]);
    assert_eq!(k.value(), "hi  ", "two slow spaces stay spaces");
    let mut k = Rig::new("hi.");
    k.twice("space");
    assert_eq!(k.value(), "hi.  ", "no second stop after a sentence mark");
    assert_eq!(k.kb.shift(), ShiftState::Once, "a mark and a space start a sentence");
    let mut k = Rig::new("hi\n");
    assert_eq!(k.kb.shift(), ShiftState::Once, "so does a new line");
    k.tap(&["shift"]);
    assert_eq!(k.kb.shift(), ShiftState::Once, "a press on the sentence's own capital keeps it, by hand");
    k.tap(&["shift"]);
    assert_eq!(k.kb.shift(), ShiftState::Off, "and a second turns it off");

    let mut secret = TextInputConfig::default();
    secret.is_secure = true;
    let mut k = Rig::with("ab", secret, ImeVocabulary::default());
    k.twice("space");
    assert_eq!(k.value(), "ab  ", "a password field never rewrites its spaces");
}

#[test]
fn predictor_completes_corrects_mentions_channels_and_backspace_reverts() {
    let words: Vec<&str> = WORDS.split(' ').collect();
    let mut lower: Vec<String> = words.iter().map(|w| w.to_lowercase()).collect();
    lower.sort();
    lower.dedup();
    assert!(
        words.len() >= 2000 && lower.len() == words.len() && words.iter().all(|w| w.bytes().all(|b| b.is_ascii_alphabetic() || b == b'\'')),
        "a few thousand plain words, each once: {}",
        words.len()
    );
    let mut p = Predictor::new();
    assert_eq!(p.base_len(), words.len());
    p.set_vocabulary(
        &vocabulary(&["Neon", "Rik", "Claude Code"], &["main", "design"], &["the zylophone arrived", "teh typo"]),
        7,
    );
    let top = |p: &Predictor, typed: &str, caps: bool| p.suggest(typed, caps).into_iter().next();
    assert_eq!(p.suggest("th", false), vec!["the", "that", "they"], "prefixes, the commonest first");
    for (typed, want) in [
        ("dont", "don't"), ("im", "I'm"), ("cant", "can't"), ("thats", "that's"), ("ive", "I've"), ("teh", "the"), ("yhe", "the"),
        ("wprk", "work"), ("shoudl", "should"), ("becuase", "because"), ("adn", "and"), ("taht", "that"), ("Yhe", "The"),
    ] {
        assert_eq!(top(&p, typed, false).as_deref(), Some(want), "suggests for {typed}");
    }
    assert_eq!(top(&p, "teh", true).as_deref(), Some("THE"), "caps lock keeps capitals");
    assert!(
        p.suggest("its", false).iter().any(|s| s == "it's") && p.correct("its", false, false).is_none() && p.correct("ill", false, false).is_none(),
        "a real word is offered its contraction and never changed to it"
    );
    assert_eq!(p.suggest("@ne", false), vec!["@Neon"], "a mention completes from the town");
    assert_eq!(p.suggest("@", false).len(), 3, "a bare @ offers names");
    assert_eq!(top(&p, "#de", false).as_deref(), Some("#design"), "so does a channel");
    assert_eq!(top(&p, "zylo", false).as_deref(), Some("zylophone"), "words on screen complete");
    assert_eq!(p.correct("teh", false, false).as_deref(), Some("the"), "but a typo on screen is not learned");
    for name in ["Neon", "neon", "claude"] {
        assert_eq!(p.correct(name, false, false), None, "names are left alone: {name}");
    }
    assert_eq!(p.correct("Yhe", true, false).as_deref(), Some("The"), "a sentence's first word keeps its capital");
    assert_eq!(p.correct("Tge", false, false), None, "a capital inside a sentence reads as a name");
    assert_eq!(p.correct("TEH", false, false), None, "so do capitals typed by hand");
    assert_eq!(p.correct("TEH", false, true).as_deref(), Some("THE"), "but not under caps lock");
    for word in ["the", "work", "x", "qzxv", "iOS"] {
        assert_eq!(p.correct(word, false, false), None, "left as it is: {word}");
    }
    assert_eq!(p.correct("i", false, false).as_deref(), Some("I"), "a lone i");

    let mut k = Rig::new("");
    k.tap(&["t", "e", "h", "space"]);
    assert_eq!(k.value(), "The ", "the space corrects");
    k.take();
    k.tap(&["back"]);
    assert_eq!(k.value(), "Teh", "one backspace gives back what was typed");
    assert_eq!(
        k.take(),
        vec![Out::ReplaceRange { start_chars: 0, end_chars: 4, text: "Teh".into(), replaced_text: Some("The ".into()) }],
        "as one edit the host can check"
    );
    k.tap(&["space"]);
    assert_eq!(k.value(), "Teh ", "and it stays");
    k.tap(&["i", "m", "space"]);
    assert_eq!(k.value(), "Teh I'm ", "a contraction");
    k.tap(&["w", "p", "r", "k"]);
    k.twice("space");
    assert_eq!(k.value(), "Teh I'm work. ", "a correction, then the second space ends the sentence");
    k.tap(&["back"]);
    assert_eq!(k.value(), "Teh I'm work.", "after which a backspace only deletes");
    k.tap(&["space", "w", "o", "r"]);
    assert!(k.kb.suggestions().iter().any(|s| s == "Work"), "suggestions follow the caret and its capital: {:?}", k.kb.suggestions());
    let out = k.kb.choose_suggestion("Work");
    assert_eq!(k.value(), "Teh I'm work. Work ", "a chosen word replaces the one being typed");
    assert!(matches!(out.as_slice(), [Out::ReplaceRange { text, .. }] if text == "Work "));
    assert!(k.kb.suggestions().is_empty(), "nothing to suggest after a space");

    let mut moved = Rig::new("x ");
    moved.tap(&["t", "e", "h", "space"]);
    assert_eq!(moved.value(), "x the ");
    moved.sync("x the ", 1, 1);
    moved.sync("x the ", 6, 6);
    moved.tap(&["back"]);
    assert_eq!(moved.value(), "x the", "once the caret has left, a backspace is only a backspace");
}

#[test]
fn emoji_panel_switches_categories_inserts_deletes_and_returns_to_abc() {
    let all: Vec<&str> = EMOJI_CATEGORIES.iter().flat_map(|c| c.emojis.iter().copied()).collect();
    let mut unique = all.clone();
    unique.sort();
    unique.dedup();
    assert!((60..=140).contains(&all.len()) && unique.len() == all.len(), "a short list, each once: {}", all.len());
    assert_eq!(EMOJI_CATEGORIES.len(), 4, "four pages");

    let mut k = Rig::new("hi ");
    assert_eq!(k.kb.panel(), PanelMode::Keys, "closed at first");
    k.flick("123", 40.0, 0.0);
    assert_eq!(k.kb.panel(), PanelMode::Emoji { category: 0, scroll_y: 0 }, "a flick right opens it on the first page");
    let layout = k.kb.emoji_layout();
    assert_eq!(layout.tabs.len(), EMOJI_CATEGORIES.len(), "a tab a page");
    let cell = |k: &Rig, i: usize| k.kb.emoji_layout().cell_rect(i, 0.0);
    k.tap_rect(cell(&k, 0));
    k.tap_rect(layout.tabs[1]);
    assert_eq!(k.kb.panel(), PanelMode::Emoji { category: 1, scroll_y: 0 }, "another page");
    k.tap_rect(cell(&k, 0));
    let (first, second) = (EMOJI_CATEGORIES[0].emojis[0], EMOJI_CATEGORIES[1].emojis[0]);
    assert_eq!(k.value(), format!("hi {first}{second}"), "emoji after emoji");
    assert!(matches!(k.kb.panel(), PanelMode::Emoji { .. }), "the panel stays");
    k.tap_rect(layout.backspace);
    assert_eq!(k.value(), format!("hi {first}"), "backspace takes one whole emoji");

    // A drag on the grid scrolls the page and types nothing.
    let typed = k.value().to_string();
    let start = cell(&k, layout.cols + 1);
    let (x, y) = (start.x + start.w / 2.0, start.y + start.h / 2.0);
    k.down(50, x, y);
    k.mv(50, x, y - 30.0);
    k.mv(50, x, y - 2000.0);
    k.up(50, x, y - 2000.0);
    let max = layout.max_scroll(EMOJI_CATEGORIES[1].emojis.len()).round() as i32;
    assert!(max > 0, "a page is taller than its grid");
    assert_eq!(k.kb.panel(), PanelMode::Emoji { category: 1, scroll_y: max }, "a scroll stops at the page's end");
    assert_eq!(k.value(), typed, "a scroll types nothing");

    k.tap_rect(layout.abc);
    assert_eq!((k.kb.panel(), k.kb.layer()), (PanelMode::Keys, Layer::Abc), "ABC leads back to the letters");
    k.flick("123", 40.0, 0.0);
    k.kb.close();
    assert_eq!(k.kb.panel(), PanelMode::Keys, "and the keyboard opens on its keys");
}

#[test]
fn numeric_input_mode_opens_keypad_and_password_disables_predictions() {
    let mut numeric = TextInputConfig::default();
    numeric.soft_keyboard.input_mode = InputMode::Numeric;
    let mut k = Rig::with("", numeric, ImeVocabulary::default());
    assert_eq!(k.kb.layer(), Layer::NumericPad, "a numeric field opens its keypad");
    assert_eq!(k.kb.metrics().suggestion_height, 0.0, "with no suggestion strip");
    assert_eq!(k.kb.shift(), ShiftState::Off, "and no capitals");
    let ret = k.key("send");
    assert_eq!(ret.h, 2.0 * k.kb.metrics().row_height + k.kb.metrics().gap, "Return spans two rows");
    let (rx, _) = ret.center();
    let low = (rx, ret.y + ret.h - 2.0);
    assert!(key_at(k.kb.keys(), k.kb.metrics(), low.0, low.1, None).is_some_and(|i| k.kb.keys()[i].kind == KeyKind::Return), "both rows of it hit it");
    k.tap(&["1", "5", ".", "0"]);
    assert_eq!(k.value(), "15.0", "large digits type");
    k.tap(&["back"]);
    assert_eq!(k.value(), "15.");
    k.tap(&["ABC"]);
    assert_eq!(k.kb.layer(), Layer::Abc, "letters are a tap away");
    k.tap(&["123"]);
    assert_eq!(k.kb.layer(), Layer::NumericPad, "and the menu leads back to the keypad");
    k.take();
    k.tap(&["\u{2304}"]);
    assert_eq!(k.take(), vec![Out::Dismiss], "the keypad's own key hides it");

    for (mode, left) in [(InputMode::Tel, "+"), (InputMode::Decimal, ".")] {
        let mut config = TextInputConfig::default();
        config.soft_keyboard.input_mode = mode;
        let k = Rig::with("", config, ImeVocabulary::default());
        let bottom_left = k.kb.keys().iter().filter(|key| key.row == 3).min_by(|a, b| a.x.total_cmp(&b.x)).unwrap();
        assert!(matches!(bottom_left.kind, KeyKind::Char { value, .. } if value == left), "{mode:?} keeps {left} at the bottom left");
    }

    let mut secret = TextInputConfig::default();
    secret.is_secure = true;
    let mut k = Rig::with("", secret, ImeVocabulary::default());
    assert_eq!(k.kb.shift(), ShiftState::Off, "a password never starts with a capital");
    assert_eq!(k.kb.metrics().suggestion_height, 0.0, "and has no suggestion strip");
    k.tap(&["t", "e", "h"]);
    assert!(k.kb.suggestions().is_empty() && k.kb.inline_offer().is_none(), "nothing is suggested from a password");
    k.tap(&["space"]);
    assert_eq!(k.value(), "teh ", "nor corrected");

    let mut k = Rig::new("");
    k.kb.sync_context(chat(), None, (&ImeVocabulary::default(), 1));
    assert_eq!(k.kb.text(), None, "a field that syncs no text");
    assert_eq!(k.kb.metrics().suggestion_height, 0.0, "has no strip");
    k.tap(&["a"]);
    k.tap(&["back"]);
    assert_eq!(k.take(), vec![Out::InsertText("a".into()), Out::Backspace { word: false }], "but still types");

    let mut email = chat();
    email.soft_keyboard.input_mode = InputMode::Email;
    let mut k = Rig::with("", email, ImeVocabulary::default());
    assert_eq!((k.kb.layer(), k.kb.shift()), (Layer::Abc, ShiftState::Off), "an address opens on the letters, lowercase");
    k.tap(&["m", "e", "@"]);
    k.flick("@", 30.0, 0.0);
    assert_eq!(k.value(), "me@. ", "@ is a tap and . a flick");
}

/// A safe area with a home indicator alone.
fn bottom(bottom: f64) -> SafeAreaInsets {
    SafeAreaInsets { bottom, ..Default::default() }
}

#[test]
fn responsive_metrics_clamp_landscape_height_and_tablet_width() {
    let phone = compute_metrics(390.0, 844.0, bottom(34.0), true);
    assert_eq!((phone.keyboard_width, phone.origin_x, phone.row_height), (390.0, 0.0, 46.0), "a tall phone: full width, rows clamped to 46");
    assert_eq!(phone.suggestion_height, 30.0);
    assert_eq!(phone.total_height, phone.suggestion_height + phone.pad_top + phone.keys_height + phone.pad_bottom);
    assert!(phone.pad_bottom >= 34.0, "the home indicator stays clear");
    assert_eq!(compute_metrics(320.0, 568.0, bottom(0.0), false).row_height, 38.0, "a small phone's rows stay at least 38");
    assert_eq!(compute_metrics(320.0, 568.0, bottom(0.0), false).suggestion_height, 0.0);

    for (w, h) in [(844.0, 390.0), (932.0, 430.0), (667.0, 375.0)] {
        let m = compute_metrics(w, h, bottom(0.0), true);
        assert!((30.0..=38.0).contains(&m.row_height), "landscape rows stay compact: {}", m.row_height);
        assert!(m.total_height <= h * 0.46 + 1e-9, "a landscape keyboard takes at most 46% of {h}: {}", m.total_height);
        assert!(m.keyboard_width <= 680.0 && (m.origin_x * 2.0 + m.keyboard_width - w).abs() < 1e-9, "centred");
    }
    assert_eq!(compute_metrics(568.0, 320.0, bottom(0.0), true).row_height, 30.0, "never below 30 pt rows");

    for (w, h) in [(820.0, 1180.0), (1180.0, 820.0), (1366.0, 1024.0)] {
        let m = compute_metrics(w, h, bottom(20.0), true);
        assert_eq!((m.keyboard_width, m.origin_x), (680.0, (w - 680.0) / 2.0), "a tablet's keys are a centred track");
        assert_eq!(m.row_height, 46.0, "with full rows");
        let keys = layout_layer(&m, Layer::Abc, InputMode::Text, false);
        assert!(keys.iter().all(|k| k.x >= m.origin_x && k.x + k.w <= m.origin_x + 680.0 + 1e-9), "every key within the track");
        assert_eq!(key_at(&keys, &m, m.origin_x - 1.0, m.row_top(1) + 5.0, None), None, "beside the track is no key");
    }

    // Gaps are never dead: every point of the key block hits a key.
    let m = compute_metrics(390.0, 844.0, bottom(0.0), true);
    for layer in [Layer::Abc, Layer::Num, Layer::Sym, Layer::NumericPad] {
        let keys = layout_layer(&m, layer, InputMode::Numeric, false);
        let mut y = m.keys_top() - m.pad_top;
        while y < m.keys_top() + m.keys_height {
            let mut x = 0.0;
            while x < 390.0 {
                assert!(key_at(&keys, &m, x, y, None).is_some(), "{layer:?} has a key at {x},{y}");
                x += 1.5;
            }
            y += 1.5;
        }
        assert_eq!(key_at(&keys, &m, 100.0, m.keys_top() + m.keys_height + 1.0, None), None, "below the keys is the safe area");
    }
    let broken = compute_metrics(f64::NAN, f64::INFINITY, bottom(-3.0), true);
    assert!(broken.total_height.is_finite() && broken.keyboard_width == 0.0, "a broken viewport gives an empty, finite keyboard");
    assert!(matches!(FlickAction::Hide.label(), "\u{2304} Hide"));
}

#[test]
fn landscape_keys_stay_clear_of_the_side_cutouts() {
    // A phone on its side: the camera cutout on one side, the same inset mirrored on the other.
    let safe = SafeAreaInsets { left: 59.0, right: 59.0, bottom: 21.0, top: 0.0 };
    let m = compute_metrics(932.0, 430.0, safe, true);
    assert_eq!((m.keyboard_width, m.origin_x), (680.0, 59.0 + (932.0 - 118.0 - 680.0) / 2.0), "the track is centred in the safe span");
    // A narrower phone: the track fills the span between the cutouts.
    let m = compute_metrics(844.0, 390.0, SafeAreaInsets { left: 47.0, right: 47.0, ..Default::default() }, true);
    assert_eq!((m.keyboard_width, m.origin_x), (680.0, 47.0 + (844.0 - 94.0 - 680.0) / 2.0));
    let m = compute_metrics(740.0, 360.0, SafeAreaInsets { left: 32.0, ..Default::default() }, true);
    assert_eq!((m.keyboard_width, m.origin_x), (680.0, 32.0 + (740.0 - 32.0 - 680.0) / 2.0), "one cutout moves it over");
    let m = compute_metrics(700.0, 360.0, SafeAreaInsets { right: 40.0, ..Default::default() }, true);
    assert_eq!((m.keyboard_width, m.origin_x), (660.0, 0.0), "a span under the widest track is filled from its left edge");
    for layer in [Layer::Abc, Layer::Num, Layer::Sym, Layer::NumericPad] {
        let keys = layout_layer(&m, layer, InputMode::Text, false);
        assert!(keys.iter().all(|k| k.x >= 0.0 && k.x + k.w <= 660.0 + 1e-9), "{layer:?}: no key under the cutout");
    }
    // Insets over the whole width leave an empty, finite keyboard.
    let squeezed = compute_metrics(300.0, 200.0, SafeAreaInsets { left: 250.0, right: 250.0, ..Default::default() }, true);
    assert!(squeezed.keyboard_width == 0.0 && squeezed.origin_x == 250.0 && squeezed.total_height.is_finite());
}

/// A window bent along a horizontal crease from `crease_top` to `segment_top`.
fn tabletop(width: f64, height: f64, crease_top: f64, segment_top: f64) -> Option<FoldHinge> {
    let segment = |y: f64, h: f64| Rect { pos: dvec2(0.0, y), size: dvec2(width, h) };
    FoldHinge::from_posture(DevicePosture::Folded, &[segment(0.0, crease_top), segment(segment_top, height - segment_top)])
}

#[test]
fn tabletop_fold_docks_every_key_below_the_crease_and_reports_the_height_from_it() {
    // A book fold on its side with a home indicator, and a flip phone folded low.
    for (w, h, crease_top, segment_top, safe_bottom) in [(768.0, 1024.0, 500.0, 524.0, 20.0), (390.0, 844.0, 640.0, 652.0, 0.0)] {
        let case = format!("{w} x {h} folded at {crease_top}");
        let dock = KeyboardDock::for_hinge(tabletop(w, h, crease_top, segment_top));
        assert_eq!(dock, KeyboardDock::BelowCrease { crease_top, segment_top }, "{case}");
        let flat = compute_metrics(w, h, bottom(safe_bottom), true);
        let m = compute_docked_metrics(w, h, bottom(safe_bottom), dock, true);
        assert_eq!(m.total_height, h - crease_top, "{case}: the app's content ends at the crease");
        let top = h - m.total_height;
        assert!(top + m.strip_top() >= segment_top, "{case}: the strip is below the crease");
        let below = |y: f64, rect_h: f64| y + top >= segment_top && y + rect_h + top <= h - safe_bottom;
        for (layer, mode) in [(Layer::Abc, InputMode::Text), (Layer::Num, InputMode::Text), (Layer::Sym, InputMode::Text),
            (Layer::NumericPad, InputMode::Numeric)] {
            for k in layout_layer(&m, layer, mode, true) {
                assert!(below(k.y, k.h), "{case}: {:?} on {layer:?} at {}..{} straddles the crease", k.kind, top + k.y, top + k.y + k.h);
            }
        }
        let emoji = layout_emoji_panel(&m, EMOJI_CATEGORIES.len());
        assert!(below(emoji.grid.y, emoji.grid.h) && emoji.tabs.iter().all(|t| below(t.y, t.h)), "{case}: the emoji panel too");
        assert_eq!(m.keys_top() + m.keys_height + m.pad_bottom, m.total_height, "{case}: on the bottom edge");
        if h - segment_top >= flat.total_height {
            assert_eq!(m.row_height, MAX_DOCKED_ROW_HEIGHT, "{case}: keys with room grow to a laptop's");
        } else {
            assert!(m.row_height < flat.row_height, "{case}: keys that do not fit shrink");
        }
    }
    // A fold down the middle, a flat screen, and a crease too low for keys keep to the bottom.
    let flat = compute_metrics(768.0, 1024.0, bottom(0.0), true);
    let book = FoldHinge::from_posture(DevicePosture::Folded, &[Rect { pos: dvec2(0.0, 0.0), size: dvec2(380.0, 1024.0) },
        Rect { pos: dvec2(388.0, 0.0), size: dvec2(380.0, 1024.0) }]);
    assert_eq!(KeyboardDock::for_hinge(book), KeyboardDock::Bottom);
    assert_eq!(KeyboardDock::for_hinge(None), KeyboardDock::Bottom);
    let low = KeyboardDock::for_hinge(tabletop(768.0, 1024.0, 980.0, 990.0));
    assert_eq!(compute_docked_metrics(768.0, 1024.0, bottom(0.0), low, true), flat);
    assert_eq!(compute_docked_metrics(768.0, 1024.0, bottom(0.0), KeyboardDock::Bottom, true), flat);
}

#[test]
fn a_wide_foldable_bent_into_a_laptop_spreads_its_keys_under_the_crease() {
    // An unfolded foldable on its side, bent along the middle, with a home indicator.
    let (w, h, crease) = (880.0, 820.0, 410.0);
    let safe = bottom(20.0);
    let flat = compute_metrics(w, h, safe, true);
    assert_eq!((flat.keyboard_width, flat.row_height), (MAX_KEYBOARD_WIDTH, 46.0), "flat, it keeps a phone's keys");
    let m = compute_docked_metrics(w, h, safe, KeyboardDock::for_hinge(tabletop(w, h, crease, crease)), true);
    assert_eq!((m.keyboard_width, m.origin_x), (MAX_DOCKED_KEYBOARD_WIDTH, (w - MAX_DOCKED_KEYBOARD_WIDTH) / 2.0), "a laptop's span, centred");
    assert_eq!((m.row_height, m.total_height), (MAX_DOCKED_ROW_HEIGHT, h - crease));
    let top = h - m.total_height;
    for (layer, mode) in [(Layer::Abc, InputMode::Text), (Layer::Num, InputMode::Text), (Layer::NumericPad, InputMode::Numeric)] {
        for k in layout_layer(&m, layer, mode, true) {
            assert!(k.x >= m.origin_x - 1e-9 && k.x + k.w <= m.origin_x + m.keyboard_width + 1e-9, "{layer:?}: {:?} in the track", k.kind);
            assert!(top + k.y >= crease && top + k.y + k.h <= h - 20.0, "{layer:?}: {:?} under the crease, over the indicator", k.kind);
        }
    }
    // A shorter segment grows its rows less, never under their flat size, over a track that fills its span.
    let (w, h, crease) = (720.0, 640.0, 320.0);
    let flat = compute_metrics(w, h, bottom(0.0), true);
    let m = compute_docked_metrics(w, h, bottom(0.0), KeyboardDock::for_hinge(tabletop(w, h, crease, crease)), true);
    assert!(m.row_height > flat.row_height && m.row_height < MAX_DOCKED_ROW_HEIGHT, "{} over {}", m.row_height, flat.row_height);
    assert_eq!((m.keyboard_width, m.origin_x), (720.0, 0.0));
    // A camera cutout on one side moves the wide track clear of it.
    let side = SafeAreaInsets { left: 40.0, ..Default::default() };
    let m = compute_docked_metrics(880.0, 820.0, side, KeyboardDock::for_hinge(tabletop(880.0, 820.0, 410.0, 410.0)), true);
    assert_eq!((m.keyboard_width, m.origin_x), (MAX_DOCKED_KEYBOARD_WIDTH, 40.0));
}

/// The keyboard in a window: a text field (or a stand-in editor that never syncs its text)
/// under the `VirtualKeyboard`, routed the way `Window` routes them, on a `Cx` whose event
/// handler is this scene, so what the keyboard queues with `push_synthetic_event` goes out
/// through the platform's own dispatch.
mod renderstack {
    use super::super::{InterceptResult, VirtualKeyboard, VirtualKeyboardAnim};
    use super::{tabletop, FlickAction, FlickDir, KeyKind, KeyRect};
    use crate::makepad_platform::display_context::FoldHinge;
    use crate::makepad_draw::cx_draw::CxDraw;
    use crate::makepad_platform::clipboard_read::{ClipboardContent, ClipboardEvent};
    use crate::makepad_platform::event::{PhysicalKeyboardEvent, SafeAreaInsets, TouchPoint, TouchState, TouchUpdateEvent};
    use std::sync::Arc;
    use crate::makepad_platform::ime::TextInputConfig;
    use crate::makepad_script::script;
    use crate::{makepad_draw::*, widget::*};
    use std::cell::{Cell, RefCell};

    const SIZE: Vec2d = Vec2d { x: 390.0, y: 844.0 };
    const WINDOW: WindowId = WindowId(0, 0);

    struct Scene {
        root: WidgetRef,
        keyboard: VirtualKeyboard,
        pass: DrawPass,
        list: DrawList2d,
        overlay: Overlay,
        /// A widget that shows the IME while it has the key focus but never syncs its text.
        editor: Option<LiveId>,
        /// The window's fold, as `Window` hands it to the keyboard.
        hinge: Option<FoldHinge>,
        seen: Vec<String>,
    }

    thread_local! {
        static CX: RefCell<Option<Box<Cx>>> = const { RefCell::new(None) };
        static SCENE: RefCell<Option<Scene>> = const { RefCell::new(None) };
    }

    impl Scene {
        fn handle(&mut self, cx: &mut Cx, event: &Event) {
            if let Event::Draw(e) = event {
                self.draw(cx, e);
                return;
            }
            match event {
                Event::VirtualKeyboard(VirtualKeyboardEvent::WillShow { height, .. }) => self.seen.push(format!("WillShow {height}")),
                Event::VirtualKeyboard(VirtualKeyboardEvent::DidShow { height, .. }) => self.seen.push(format!("DidShow {height}")),
                Event::VirtualKeyboard(VirtualKeyboardEvent::WillHide { .. }) => self.seen.push("WillHide".into()),
                Event::VirtualKeyboard(VirtualKeyboardEvent::DidHide { .. }) => self.seen.push("DidHide".into()),
                Event::TextInput(e) => self.seen.push(format!("text {}", e.input)),
                Event::KeyDown(e) => self.seen.push(format!("down {:?}", e.key_code)),
                Event::TextRangeReplace(e) => self.seen.push(format!("replace {}..{} {}", e.start, e.end, e.text)),
                Event::ImeAction(e) => self.seen.push(format!("action {:?}", e.action)),
                _ => {}
            }
            let mut scope = Scope::empty();
            match self.keyboard.handle_window_event(cx, event, SIZE, SafeAreaInsets::default(), self.hinge) {
                InterceptResult::Consumed => {}
                InterceptResult::Filtered(event) => self.root.handle_event(cx, &event, &mut scope),
                InterceptResult::NotHandled => self.root.handle_event(cx, event, &mut scope),
            }
        }

        fn draw(&mut self, cx: &mut Cx, event: &DrawEvent) {
            let editor = self.editor.map(|id| self.root.widget(cx, &[id]).area());
            let mut draw = CxDraw::new(cx, event);
            let mut cx2d = Cx2d::new(&mut draw);
            cx2d.begin_pass(&self.pass, None);
            self.list.begin_always(&mut cx2d);
            self.overlay.begin(&mut cx2d);
            cx2d.begin_root_turtle(SIZE, Layout::flow_down());
            self.root.draw_all(&mut cx2d, &mut Scope::empty());
            if let Some(area) = editor.filter(|a| cx2d.has_key_focus(*a)) {
                // A code editor shows the IME from its draw, as a text field does, and syncs nothing.
                cx2d.show_text_ime_with_config(area, Rect::default(), TextInputConfig::default());
            }
            self.keyboard.draw_overlay(&mut cx2d, SIZE, SafeAreaInsets::default(), self.hinge);
            cx2d.end_pass_sized_turtle();
            self.overlay.end(&mut cx2d);
            self.list.end(&mut cx2d);
            cx2d.end_pass(&self.pass);
        }
    }

    /// Runs `f` with a fresh scene of `source` on this thread's routing `Cx`, which handles its
    /// events with the scene, so the keyboard's synthetic events go out as the platform's do.
    fn with_scene(source: fn(&mut ScriptVm) -> ScriptValue, f: impl FnOnce(&mut Rig) + Send + 'static) {
        crate::on_test_cx(move || {
            let mut cx = CX.with(|slot| slot.borrow_mut().take()).unwrap_or_else(|| {
                let mut cx = Box::new(Cx::new(Box::new(|cx, event| {
                    SCENE.with(|scene| {
                        if let Some(scene) = scene.borrow_mut().as_mut() {
                            scene.handle(cx, event);
                        }
                    })
                })));
                cx.init_cx_os();
                cx.with_vm(crate::script_mod);
                let _ = crate::makepad_platform::shader_error::take();
                cx
            });
            cx.fingers = Default::default();
            cx.keyboard = Default::default();
            cx.passes = Default::default();
            cx.draw_lists = Default::default();
            cx.windows = Default::default();
            cx.new_draw_event = Default::default();
            crate::overlay_place::reset_for_test(&mut cx);
            crate::widget_tree::reset_for_test(&mut cx);
            // A touch browser's keyboard path, with the window the KeyboardView measures.
            cx.set_virtual_keyboard_override(Some(true));
            let window = WindowHandle::new(&mut cx);
            cx.windows[window.window_id()].window_geom.inner_size = SIZE;
            let (root, keyboard) = cx.with_vm(|vm| {
                let root = source(vm);
                let keyboard = vm.eval(script! { use mod.widgets.* VirtualKeyboard{} });
                (WidgetRef::script_from_value(vm, root), VirtualKeyboard::script_from_value(vm, keyboard))
            });
            let scene = Scene {
                root,
                keyboard,
                pass: DrawPass::new(&mut cx),
                list: DrawList2d::new(&mut cx),
                overlay: Overlay { draw_list: DrawList::new(&mut cx) },
                editor: None,
                hinge: None,
                seen: Vec::new(),
            };
            scene.pass.set_size(&mut cx, SIZE);
            SCENE.with(|slot| *slot.borrow_mut() = Some(scene));
            let mut rig = Rig { cx, time: Cell::new(10.0) };
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(&mut rig)));
            SCENE.with(|slot| *slot.borrow_mut() = None);
            CX.with(|slot| *slot.borrow_mut() = Some(rig.cx));
            if let Err(payload) = result {
                std::panic::resume_unwind(payload);
            }
        });
    }

    struct Rig {
        cx: Box<Cx>,
        time: Cell<f64>,
    }

    impl Rig {
        fn scene<R>(&self, f: impl FnOnce(&mut Scene) -> R) -> R {
            SCENE.with(|slot| f(slot.borrow_mut().as_mut().unwrap()))
        }

        fn tick(&self, secs: f64) -> f64 {
            self.time.set(self.time.get() + secs);
            self.time.get()
        }

        fn send(&mut self, event: Event) {
            self.cx.dispatch_injected("virtual keyboard test", &event);
            if let Event::TouchUpdate(e) = &event {
                self.cx.fingers.process_touch_update_end(&e.touches);
            }
        }

        fn draw(&mut self) {
            self.send(Event::Draw(DrawEvent::default()));
        }

        /// Runs the slide's frames until it settles.
        fn settle(&mut self) {
            for _ in 0..8 {
                let frame = self.scene(|s| s.keyboard.next_frame);
                let time = self.tick(0.1);
                self.send(Event::NextFrame(NextFrameEvent { frame: 0, time, set: [frame].into_iter().collect() }));
                self.draw();
                if matches!(self.scene(|s| s.keyboard.anim_state), VirtualKeyboardAnim::Open | VirtualKeyboardAnim::Closed) {
                    return;
                }
            }
            panic!("the slide never settled");
        }

        fn touch(&mut self, uid: u64, state: TouchState, abs: Vec2d) {
            let time = self.tick(0.02);
            self.send(Event::TouchUpdate(TouchUpdateEvent {
                time,
                window_id: WINDOW,
                modifiers: KeyModifiers::default(),
                touches: vec![TouchPoint {
                    state,
                    abs,
                    time,
                    uid,
                    rotation_angle: 0.0,
                    force: 1.0,
                    radius: dvec2(1.0, 1.0),
                    handled: Cell::new(Area::Empty),
                    sweep_lock: Cell::new(Area::Empty),
                }],
            }));
        }

        fn tap(&mut self, abs: Vec2d) {
            self.touch(1, TouchState::Start, abs);
            self.touch(1, TouchState::Stop, abs);
            self.draw();
        }

        fn seen(&mut self) -> Vec<String> {
            self.scene(|s| std::mem::take(&mut s.seen))
        }

        /// The middle of the first key that `pick` takes, on the window.
        fn key(&self, pick: impl Fn(&KeyRect) -> bool) -> (KeyRect, Vec2d) {
            self.scene(|s| {
                let top = s.keyboard.rect().pos.y;
                let key = *s.keyboard.engine().keys().iter().find(|k| pick(k)).expect("no such key");
                (key, dvec2(key.x + key.w / 2.0, top + key.y + key.h / 2.0))
            })
        }

        fn letter(&self, letter: &str) -> Vec2d {
            self.key(|k| matches!(k.kind, KeyKind::Char { value, .. } if value == letter)).1
        }

        fn type_letters(&mut self, letters: &str) {
            for c in letters.chars() {
                let at = self.letter(&c.to_string());
                self.tap(at);
            }
        }

        fn field(&self, id: LiveId) -> WidgetRef {
            self.scene(|s| s.root.widget(&self.cx, &[id]))
        }

        fn middle(&self, id: LiveId) -> Vec2d {
            let rect = self.field(id).area().rect(&self.cx);
            assert!(rect.size.y > 0.0, "{id} was not drawn");
            rect.center()
        }

        fn anim(&self) -> VirtualKeyboardAnim {
            self.scene(|s| s.keyboard.anim_state)
        }

        /// Focuses the field with a tap and lets the keyboard slide all the way up.
        fn focus_and_open(&mut self, id: LiveId) {
            self.draw();
            let at = self.middle(id);
            self.tap(at);
            assert_eq!(self.cx.key_focus(), self.field(id).area(), "the tap focuses {id}");
            self.settle();
            assert_eq!(self.anim(), VirtualKeyboardAnim::Open, "the keyboard is up for {id}");
        }
    }

    fn form(vm: &mut ScriptVm) -> ScriptValue {
        vm.eval(script! {
            use mod.prelude.widgets.*
            View{
                width: Fill height: Fill flow: Down
                padding: Inset{top: 40 left: 20 right: 20}
                field := TextInput{width: Fill}
                editor := View{width: 200 height: 40 show_bg: true}
            }
        })
    }

    /// A chat screen: the composer at the bottom of a `KeyboardView` that shrinks for the keyboard.
    fn chat(vm: &mut ScriptVm) -> ScriptValue {
        vm.eval(script! {
            use mod.prelude.widgets.*
            KeyboardView{
                width: Fill height: Fill
                keyboard_resize: true
                flow: Down
                list := View{width: Fill height: Fill}
                composer := TextInput{width: Fill}
            }
        })
    }

    #[test]
    fn window_shows_renderstack_keyboard_on_text_input_focus_and_emits_virtual_keyboard_events() {
        with_scene(form, |rig| {
            rig.draw();
            assert!(!rig.scene(|s| s.keyboard.is_active()), "no field, no keyboard");
            let at = rig.middle(id!(field));
            rig.tap(at);
            let height = rig.scene(|s| s.keyboard.engine().metrics().total_height);
            assert!(height > 150.0, "a portrait keyboard is {height} tall");
            assert_eq!(rig.seen().iter().filter(|e| e.starts_with("Will")).cloned().collect::<Vec<_>>(), [format!("WillShow {height}")],
                "focusing the field slides the keyboard up, announced with its height");
            assert_eq!(rig.cx.keyboard.virtual_keyboard_height(), height, "and KeyboardView's height is noted at once");
            rig.settle();
            assert!(rig.seen().contains(&format!("DidShow {height}")), "the slide's end is announced");
            let rect = rig.scene(|s| s.keyboard.rect());
            assert_eq!((rect.pos.y, rect.size.y), (SIZE.y - height, height), "up, the keyboard sits on the window's bottom edge");
            assert!(rig.scene(|s| s.keyboard.drawn), "it draws into its overlay list");
        });
    }

    #[test]
    fn tapping_keys_types_into_focused_text_input_without_losing_focus() {
        with_scene(form, |rig| {
            rig.focus_and_open(id!(field));
            let field = rig.field(id!(field));
            rig.type_letters("hi");
            assert_eq!(field.text().to_lowercase(), "hi", "the taps type");
            assert_eq!(rig.cx.key_focus(), rig.field(id!(field)).area(), "taps on the keyboard keep the field focused");
            let (_, space) = rig.key(|k| matches!(k.kind, KeyKind::Space));
            rig.tap(space);
            let (_, back) = rig.key(|k| matches!(k.kind, KeyKind::Backspace));
            rig.tap(back);
            assert_eq!(field.text().to_lowercase(), "hi", "space, then backspace takes it back");
            assert_eq!(rig.anim(), VirtualKeyboardAnim::Open, "and the keyboard stays up");
        });
    }

    #[test]
    fn tapping_outside_input_and_keyboard_dismisses_focus_and_hides_keyboard() {
        with_scene(form, |rig| {
            rig.focus_and_open(id!(field));
            rig.seen();
            rig.tap(dvec2(SIZE.x - 10.0, 200.0));
            assert!(rig.cx.key_focus().is_empty(), "a tap on nothing takes the focus from the field");
            rig.settle();
            let seen = rig.seen();
            assert!(seen.contains(&"WillHide".to_string()) && seen.contains(&"DidHide".to_string()), "the keyboard slides away: {seen:?}");
            assert_eq!(rig.anim(), VirtualKeyboardAnim::Closed);
            assert_eq!(rig.scene(|s| s.keyboard.rect()), Rect::default(), "a closed keyboard takes no touches");
            assert_eq!(rig.cx.keyboard.virtual_keyboard_height(), 0.0);
        });
    }

    #[test]
    fn flicking_hide_dismisses_keyboard_and_keeps_it_hidden_until_refocus() {
        with_scene(form, |rig| {
            rig.focus_and_open(id!(field));
            let (menu, at) = rig.key(|k| [FlickDir::Left, FlickDir::Up, FlickDir::Right, FlickDir::Down]
                .iter().any(|d| k.kind.flick_slot(*d) == Some(FlickAction::Hide)));
            let dir = [FlickDir::Left, FlickDir::Up, FlickDir::Right, FlickDir::Down]
                .into_iter().find(|d| menu.kind.flick_slot(*d) == Some(FlickAction::Hide)).unwrap();
            let to = at + match dir {
                FlickDir::Left => dvec2(-40.0, 0.0),
                FlickDir::Right => dvec2(40.0, 0.0),
                FlickDir::Up => dvec2(0.0, -40.0),
                _ => dvec2(0.0, 40.0),
            };
            rig.seen();
            rig.touch(1, TouchState::Start, at);
            rig.draw();
            assert!(rig.scene(|s| s.keyboard.engine().press_views().count()) == 1, "the menu key is held, its wheel up");
            rig.touch(1, TouchState::Move, to);
            rig.touch(1, TouchState::Stop, to);
            assert_eq!(rig.seen(), ["WillHide"], "the flick to Hide puts the keyboard away");
            rig.settle();
            assert_eq!(rig.anim(), VirtualKeyboardAnim::Closed);
            assert_eq!(rig.cx.key_focus(), rig.field(id!(field)).area(), "the field keeps the focus");
            for _ in 0..3 {
                rig.draw();
            }
            assert_eq!(rig.anim(), VirtualKeyboardAnim::Closed, "the focused field's draws do not raise it again");
            let at = rig.middle(id!(field));
            rig.tap(at);
            assert!(rig.seen().iter().any(|e| e.starts_with("WillShow")), "a tap on the field brings it back");
            rig.settle();
            assert_eq!(rig.anim(), VirtualKeyboardAnim::Open);
        });
    }

    #[test]
    fn flicking_paste_reads_the_clipboard_into_the_focused_field_as_a_paste() {
        with_scene(form, |rig| {
            rig.focus_and_open(id!(field));
            let (_, at) = rig.key(|k| k.kind.flick_slot(FlickDir::Left) == Some(FlickAction::Paste));
            rig.touch(1, TouchState::Start, at);
            rig.touch(1, TouchState::Move, at + dvec2(-40.0, 0.0));
            rig.touch(1, TouchState::Stop, at + dvec2(-40.0, 0.0));
            let request = rig.scene(|s| s.keyboard.paste_read);
            assert_ne!(request, 0, "the flick asks for the clipboard in the tap's own turn");
            rig.seen();
            // Another widget's read is not the keyboard's.
            let reply = |request, text: &str| Event::Clipboard(ClipboardEvent {
                request,
                content: Arc::new(ClipboardContent { supported: true, text: Some(text.into()), ..Default::default() }),
            });
            rig.send(reply(request + 1000, "other"));
            assert_eq!(rig.seen(), Vec::<String>::new(), "a read the keyboard did not ask for types nothing");
            rig.send(reply(request, "pasted"));
            assert_eq!(rig.seen(), ["text pasted"], "the clipboard's text goes in as the platform's paste does");
            assert_eq!(rig.field(id!(field)).text(), "pasted");
            assert_eq!(rig.cx.key_focus(), rig.field(id!(field)).area(), "the field keeps the focus");
            rig.send(reply(request, "again"));
            assert_eq!(rig.seen(), Vec::<String>::new(), "one read pastes once");
            assert_eq!(rig.anim(), VirtualKeyboardAnim::Open, "and the keyboard stays up");
            // The injected read's own (empty) answer goes out with the next frame.
            let time = rig.tick(0.1);
            rig.cx.call_next_frame_event(time);
            assert_eq!(rig.field(id!(field)).text(), "pasted");
        });
    }

    #[test]
    fn keyboard_view_shifts_or_resizes_composer_above_renderstack_keyboard() {
        with_scene(chat, |rig| {
            rig.draw();
            let before = rig.field(id!(composer)).area().rect(&rig.cx);
            let gap = SIZE.y - (before.pos.y + before.size.y);
            assert!((0.0..20.0).contains(&gap), "the composer starts at the bottom edge: {before:?}");
            rig.focus_and_open(id!(composer));
            rig.draw();
            let top = rig.scene(|s| s.keyboard.rect().pos.y);
            let after = rig.field(id!(composer)).area().rect(&rig.cx);
            assert!(top < SIZE.y - 150.0, "the keyboard is up");
            assert!((top - (after.pos.y + after.size.y) - gap).abs() < 1.0,
                "the composer sits on the keyboard as it sat on the edge: {after:?} over a keyboard at {top}");
            assert_eq!(after.size, before.size, "the list above it shrank, not the composer");
        });
    }

    #[test]
    fn tabletop_fold_docks_keyboard_below_the_crease_and_keyboard_view_keeps_the_app_above_it() {
        with_scene(chat, |rig| {
            // A flip phone in tabletop: bent along a crease from 400 to 412 down.
            rig.scene(|s| s.hinge = tabletop(SIZE.x, SIZE.y, 400.0, 412.0));
            rig.focus_and_open(id!(composer));
            rig.draw();
            let height = SIZE.y - 400.0;
            let seen = rig.seen();
            assert!(seen.contains(&format!("WillShow {height}")) && seen.contains(&format!("DidShow {height}")),
                "the keyboard reports the height from the crease down: {seen:?}");
            assert_eq!(rig.cx.keyboard.virtual_keyboard_height(), height);
            let rect = rig.scene(|s| s.keyboard.rect());
            assert_eq!((rect.pos.y, rect.size.y), (400.0, height), "its panel covers the crease");
            let keys = rig.scene(|s| s.keyboard.engine().keys().to_vec());
            assert!(keys.iter().all(|k| rect.pos.y + k.y >= 412.0 && rect.pos.y + k.y + k.h <= SIZE.y), "no key in the crease");
            let composer = rig.field(id!(composer)).area().rect(&rig.cx);
            assert!(composer.pos.y + composer.size.y <= 400.0, "the composer sits above the crease: {composer:?}");
            rig.type_letters("hi");
            assert_eq!(rig.field(id!(composer)).text().to_lowercase(), "hi", "the docked keys type");
            // Opened out flat, the keyboard goes back to the bottom edge and says so.
            rig.scene(|s| s.hinge = None);
            rig.draw();
            let flat = rig.scene(|s| s.keyboard.engine().metrics().total_height);
            assert!(flat < height && rig.seen().contains(&format!("DidShow {flat}")), "unfolding announces the new height");
            assert_eq!(rig.scene(|s| s.keyboard.rect().pos.y), SIZE.y - flat);
        });
    }

    #[test]
    fn suggestion_chip_tap_replaces_word_via_text_range_replace() {
        with_scene(form, |rig| {
            rig.focus_and_open(id!(field));
            rig.type_letters("th");
            rig.draw();
            let chips = rig.scene(|s| s.keyboard.chips.clone());
            assert!(rig.cx.is_ime_text_synced(), "the field's redraws keep its text mirror its own");
            assert!(!chips.is_empty(), "a typed word brings up the suggestion strip: text {:?}", rig.field(id!(field)).text());
            let (rect, word) = chips[0].clone();
            let height = rig.scene(|s| s.keyboard.engine().metrics().total_height);
            assert!(rig.seen().contains(&format!("DidShow {height}")), "the strip's height is announced");
            rig.tap(rect.center());
            let seen = rig.seen();
            assert!(seen.contains(&format!("replace 0..2 {word} ")), "the chip replaces the word in place: {seen:?}");
            assert_eq!(rig.field(id!(field)).text(), format!("{word} "));
            assert_eq!(rig.cx.key_focus(), rig.field(id!(field)).area(), "and the field keeps the focus");
        });
    }

    #[test]
    fn physical_keyboard_event_hides_renderstack_keyboard_and_touch_tap_restores_it() {
        with_scene(form, |rig| {
            rig.focus_and_open(id!(field));
            rig.seen();
            // What a backend does on the first hardware key: note it, then tell the app.
            rig.cx.keyboard.set_physical_keyboard_state(true);
            rig.send(Event::PhysicalKeyboard(PhysicalKeyboardEvent { connected: true }));
            rig.draw();
            assert_eq!(rig.seen(), ["WillHide"], "a hardware keyboard slides the soft one away");
            rig.settle();
            assert_eq!(rig.anim(), VirtualKeyboardAnim::Closed);
            assert_eq!(rig.cx.key_focus(), rig.field(id!(field)).area(), "the field keeps the focus for the hardware keys");
            for _ in 0..3 {
                rig.draw();
            }
            assert_eq!(rig.anim(), VirtualKeyboardAnim::Closed, "the focused field's draws do not raise it again");
            let at = rig.middle(id!(field));
            rig.tap(at);
            assert!(!rig.cx.keyboard.has_physical_keyboard(), "a finger's tap on the field takes the hardware keyboard's place");
            assert!(rig.seen().iter().any(|e| e.starts_with("WillShow")), "and brings the soft keyboard back");
            rig.settle();
            assert_eq!(rig.anim(), VirtualKeyboardAnim::Open);
        });
    }

    #[test]
    fn markdown_editor_or_non_synced_widget_receives_text_and_arrows() {
        with_scene(form, |rig| {
            rig.scene(|s| s.editor = Some(id!(editor)));
            rig.draw();
            let editor = rig.field(id!(editor)).area();
            rig.cx.set_key_focus(editor);
            rig.draw();
            rig.draw();
            rig.settle();
            assert_eq!(rig.anim(), VirtualKeyboardAnim::Open, "a widget that shows the IME gets the keyboard too");
            rig.seen();
            rig.type_letters("ok");
            let (_, back) = rig.key(|k| matches!(k.kind, KeyKind::Backspace));
            rig.tap(back);
            let (_, ret) = rig.key(|k| matches!(k.kind, KeyKind::Return));
            rig.tap(ret);
            // Hold space still until the caret moves, then slide right by two steps.
            let (_, space) = rig.key(|k| matches!(k.kind, KeyKind::Space));
            rig.touch(2, TouchState::Start, space);
            let timer = rig.scene(|s| s.keyboard.repeat_timer);
            let time = rig.tick(0.4);
            rig.send(Event::Timer(TimerEvent { timer_id: timer.0, time: Some(time) }));
            rig.touch(2, TouchState::Move, space + dvec2(2.0 * super::super::engine::SCRUB_X + 1.0, 0.0));
            rig.touch(2, TouchState::Stop, space + dvec2(2.0 * super::super::engine::SCRUB_X + 1.0, 0.0));
            assert_eq!(
                rig.seen(),
                ["text o", "text k", "down Backspace", "down ReturnKey", "down ArrowRight", "down ArrowRight"],
                "text, keys and arrows, never a range replace or an IME action"
            );
            assert_eq!(rig.cx.key_focus(), rig.field(id!(editor)).area(), "the editor keeps the focus");
        });
    }
}
