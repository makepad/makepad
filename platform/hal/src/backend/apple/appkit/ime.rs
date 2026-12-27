use makepad_apple_sys::NSRange;
use std::collections::HashMap;
use std::ops::Range;

/// A copy of the shown text field's text, since AppKit asks for it (e.g., for dictation) and can't
/// wait for the app. All ranges count UTF-16 units from the start of the text, like AppKit's.
pub(super) struct ImeText {
    text: Vec<u16>,
    pub(super) selection: Range<usize>,
    /// The part that's still being composed, which AppKit calls the marked text.
    pub(super) composition: Option<Range<usize>>,
}

impl ImeText {
    /// The ranges are those of `ImeSync`, in chars.
    pub(super) fn new(text: &str, selection: [u32; 2], composition: [u32; 2]) -> Self {
        let to_utf16 = |chars: u32| text.chars().take(chars as usize).map(char::len_utf16).sum::<usize>();
        ImeText {
            text: text.encode_utf16().collect(),
            selection: to_utf16(selection[0])..to_utf16(selection[1]),
            composition: (composition[0] != composition[1]).then(|| to_utf16(composition[0])..to_utf16(composition[1])),
        }
    }

    /// The part of `range` that's within the text, and what it says.
    pub(super) fn part(&self, range: Range<usize>) -> (Range<usize>, String) {
        let range = self.clamp(range);
        (range.clone(), String::from_utf16_lossy(&self.text[range]))
    }

    fn clamp(&self, range: Range<usize>) -> Range<usize> {
        let end = range.end.min(self.text.len());
        range.start.min(end)..end
    }

    /// Replaces `range`, or else the composition or the selection, with `text`, which is still being
    /// composed if it has a `selection`. Returns the `start` and `end` for `COMMIT_RANGE` if it needs them.
    pub(super) fn replace(&mut self, range: Option<Range<usize>>, text: &str, selection: Option<Range<usize>>) -> Option<[u32; 2]> {
        // The field replaces this by itself, and then its caret goes after `text`, unlike with other ranges.
        let default = self.composition.clone().or((!text.is_empty()).then(|| self.selection.clone()));
        let range = range.filter(|range| Some(range) != default.as_ref());
        let has_range = range.is_some();
        let Range { start, end } = self.clamp(range.or(default)?);
        let count_chars = |end: usize| char::decode_utf16(self.text[..end].iter().copied()).count() as u32;
        let caret = self.composition.as_ref().unwrap_or(&self.selection).start;
        let chars = has_range.then(|| [start, end].map(|index| count_chars(index).wrapping_sub(count_chars(caret))));
        self.text.splice(start..end, text.encode_utf16());
        let new_len = text.encode_utf16().count();
        let index_after_edit = |index: usize| match index {
            _ if index <= start => index,
            _ if index >= end => index - end + start + new_len,
            _ => start + new_len,
        };
        self.selection = match &selection {
            Some(selection) => start + selection.start.min(new_len)..start + selection.end.min(new_len),
            None if has_range => index_after_edit(self.selection.start)..index_after_edit(self.selection.end),
            None => start + new_len..start + new_len,
        };
        self.composition = selection.map(|_| start..start + new_len);
        chars
    }
}

/// `None` if AppKit means no specific range.
pub(super) fn from_ns_range(range: NSRange) -> Option<Range<usize>> {
    let (start, length) = (range.location as usize, range.length as usize);
    (start < isize::MAX as usize).then(|| start..start.saturating_add(length))
}

pub(super) fn to_ns_range(range: Range<usize>) -> NSRange {
    NSRange { location: range.start as u64, length: range.len() as u64 }
}

#[derive(Default)]
struct ImeKeyEvent {
    view: Option<usize>,
    composition: bool,
    handled: bool,
    command: bool,
    cancel: bool,
}

impl ImeKeyEvent {
    fn consumed(&self) -> bool {
        self.composition
            && (self.handled || self.cancel)
            && (!self.command || self.cancel)
    }
}

#[derive(Default)]
pub(crate) struct ImeKeyboard {
    // AppKit can dispatch another event synchronously from an input callback.
    events: Vec<ImeKeyEvent>,
    // Whether the initial physical press reached Makepad. Keep its release paired
    // even if composition starts or ends during key repeat.
    presses: HashMap<u16, bool>,
}

impl ImeKeyboard {
    pub(crate) fn begin_key_down(&mut self) {
        self.events.push(ImeKeyEvent::default());
    }

    pub(crate) fn begin_input_context(&mut self, view: usize, marked: bool) {
        if let Some(event) = self.events.last_mut() {
            *event = ImeKeyEvent {
                view: Some(view),
                composition: marked,
                ..Default::default()
            };
        }
    }

    fn event_for_view(&mut self, view: usize) -> Option<&mut ImeKeyEvent> {
        self.events.last_mut().filter(|event| event.view == Some(view))
    }

    pub(crate) fn composition_changed(&mut self, view: usize) {
        if let Some(event) = self.event_for_view(view) {
            event.composition = true;
        }
    }

    pub(crate) fn command(&mut self, view: usize, cancel: bool) {
        if let Some(event) = self.event_for_view(view) {
            event.command = true;
            event.cancel |= cancel;
        }
    }

    pub(crate) fn end_input_context(&mut self, view: usize, handled: bool, marked: bool) {
        if let Some(event) = self.event_for_view(view) {
            event.handled = handled;
            event.composition |= marked;
        }
    }

    pub(crate) fn end_key_down(&mut self, key: u16, repeat: bool) -> bool {
        let consumed = self.events.pop().unwrap_or_default().consumed();
        let forwarded = if repeat {
            *self.presses.entry(key).or_insert(!consumed)
        } else {
            self.presses.insert(key, !consumed);
            !consumed
        };
        forwarded && !consumed
    }

    pub(crate) fn key_up(&mut self, key: u16) -> bool {
        self.presses.remove(&key).unwrap_or(true)
    }
}

#[cfg(test)]
mod tests {
    use super::ImeKeyboard;

    const VIEW: usize = 1;
    const RETURN: u16 = 36;
    const ESCAPE: u16 = 53;
    const BACKSPACE: u16 = 51;

    fn begin(ime: &mut ImeKeyboard, marked: bool) {
        ime.begin_key_down();
        ime.begin_input_context(VIEW, marked);
    }

    #[test]
    fn inactive_or_other_views_do_not_consume_keys() {
        let mut ime = ImeKeyboard::default();
        ime.begin_key_down();
        ime.composition_changed(VIEW);
        assert!(ime.end_key_down(RETURN, false));
        assert!(ime.key_up(RETURN));

        begin(&mut ime, false);
        ime.composition_changed(VIEW + 1);
        ime.end_input_context(VIEW, true, false);
        assert!(ime.end_key_down(RETURN, false));
    }

    #[test]
    fn ordinary_text_and_unhandled_shortcuts_are_forwarded() {
        let mut ime = ImeKeyboard::default();
        begin(&mut ime, false);
        ime.end_input_context(VIEW, true, false);
        assert!(ime.end_key_down(0, false));
        assert!(ime.key_up(0));

        begin(&mut ime, true);
        ime.end_input_context(VIEW, false, true);
        assert!(ime.end_key_down(9, false));
        assert!(ime.key_up(9));
    }

    #[test]
    fn unhandled_shortcut_can_commit_pending_composition() {
        let mut ime = ImeKeyboard::default();
        begin(&mut ime, true);
        ime.composition_changed(VIEW);
        ime.end_input_context(VIEW, false, false);
        assert!(ime.end_key_down(9, false));
        assert!(ime.key_up(9));
    }

    #[test]
    fn candidate_commit_consumes_return_but_next_press_submits() {
        let mut ime = ImeKeyboard::default();
        begin(&mut ime, true);
        ime.composition_changed(VIEW);
        ime.end_input_context(VIEW, true, false);
        assert!(!ime.end_key_down(RETURN, false));
        assert!(!ime.key_up(RETURN));

        begin(&mut ime, false);
        ime.command(VIEW, false);
        ime.end_input_context(VIEW, true, false);
        assert!(ime.end_key_down(RETURN, false));
        assert!(ime.key_up(RETURN));
    }

    #[test]
    fn deleting_last_preedit_character_does_not_delete_committed_text() {
        let mut ime = ImeKeyboard::default();
        begin(&mut ime, true);
        ime.composition_changed(VIEW);
        ime.end_input_context(VIEW, true, false);
        assert!(!ime.end_key_down(BACKSPACE, false));
        assert!(!ime.key_up(BACKSPACE));

        begin(&mut ime, false);
        ime.command(VIEW, false);
        ime.end_input_context(VIEW, true, false);
        assert!(ime.end_key_down(BACKSPACE, false));
    }

    #[test]
    fn composition_begin_update_and_same_event_end_are_consumed() {
        for (before, after) in [(false, true), (true, true), (false, false)] {
            let mut ime = ImeKeyboard::default();
            begin(&mut ime, before);
            ime.composition_changed(VIEW);
            ime.end_input_context(VIEW, true, after);
            assert!(!ime.end_key_down(0, false));
            assert!(!ime.key_up(0));
        }
    }

    #[test]
    fn korean_commit_still_forwards_requested_editing_command() {
        let mut ime = ImeKeyboard::default();
        begin(&mut ime, true);
        ime.composition_changed(VIEW);
        ime.command(VIEW, false);
        ime.end_input_context(VIEW, true, false);
        assert!(ime.end_key_down(RETURN, false));
        assert!(ime.key_up(RETURN));
    }

    #[test]
    fn commands_during_composition_reach_application_handlers() {
        let mut ime = ImeKeyboard::default();
        begin(&mut ime, true);
        ime.command(VIEW, false);
        ime.end_input_context(VIEW, true, true);
        assert!(ime.end_key_down(9, false));
        assert!(ime.key_up(9));
    }

    #[test]
    fn escape_cancels_composition_without_dismissing_modal() {
        for command in [false, true] {
            let mut ime = ImeKeyboard::default();
            begin(&mut ime, true);
            if command {
                ime.command(VIEW, true);
            }
            ime.composition_changed(VIEW);
            ime.end_input_context(VIEW, true, false);
            assert!(!ime.end_key_down(ESCAPE, false));
            assert!(!ime.key_up(ESCAPE));

            begin(&mut ime, false);
            ime.command(VIEW, true);
            ime.end_input_context(VIEW, true, false);
            assert!(ime.end_key_down(ESCAPE, false));
            assert!(ime.key_up(ESCAPE));
        }
    }

    #[test]
    fn cancellation_handled_by_the_view_consumes_the_key() {
        let mut ime = ImeKeyboard::default();
        begin(&mut ime, true);
        ime.command(VIEW, true);
        ime.composition_changed(VIEW);
        ime.end_input_context(VIEW, false, false);
        assert!(!ime.end_key_down(ESCAPE, false));
        assert!(!ime.key_up(ESCAPE));
    }

    #[test]
    fn holding_commit_or_escape_does_not_leak_repeats_or_release() {
        for key in [RETURN, ESCAPE] {
            let mut ime = ImeKeyboard::default();
            begin(&mut ime, true);
            ime.composition_changed(VIEW);
            ime.end_input_context(VIEW, true, false);
            assert!(!ime.end_key_down(key, false));

            begin(&mut ime, false);
            ime.command(VIEW, key == ESCAPE);
            ime.end_input_context(VIEW, true, false);
            assert!(!ime.end_key_down(key, true));
            assert!(!ime.key_up(key));
        }
    }

    #[test]
    fn forwarded_press_keeps_release_when_repeat_enters_composition() {
        let mut ime = ImeKeyboard::default();
        begin(&mut ime, false);
        ime.end_input_context(VIEW, true, false);
        assert!(ime.end_key_down(0, false));

        begin(&mut ime, false);
        ime.composition_changed(VIEW);
        ime.end_input_context(VIEW, true, true);
        assert!(!ime.end_key_down(0, true));
        assert!(ime.key_up(0));
    }

    #[test]
    fn nested_events_keep_their_own_composition_and_key_release() {
        let mut ime = ImeKeyboard::default();
        begin(&mut ime, true);
        ime.composition_changed(VIEW);

        ime.begin_key_down();
        ime.begin_input_context(VIEW + 1, false);
        ime.command(VIEW + 1, false);
        ime.end_input_context(VIEW + 1, true, false);
        assert!(ime.end_key_down(RETURN, false));

        ime.end_input_context(VIEW, true, false);
        assert!(!ime.end_key_down(ESCAPE, false));
        assert!(ime.key_up(RETURN));
        assert!(!ime.key_up(ESCAPE));
    }

    #[test]
    fn fresh_press_replaces_suppression_if_release_was_not_received() {
        let mut ime = ImeKeyboard::default();
        begin(&mut ime, true);
        ime.end_input_context(VIEW, true, true);
        assert!(!ime.end_key_down(ESCAPE, false));

        begin(&mut ime, false);
        ime.end_input_context(VIEW, false, false);
        assert!(ime.end_key_down(ESCAPE, false));
        assert!(ime.key_up(ESCAPE));
        assert!(ime.key_up(RETURN));
    }
}
