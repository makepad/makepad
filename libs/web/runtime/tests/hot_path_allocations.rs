//! Script calls that take or give a long text copy it at most once.

use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

thread_local! {
    /// Bytes this thread has asked the heap for.
    static ASKED: Cell<usize> = const { Cell::new(0) };
}

struct CountingAlloc;

fn count(bytes: usize) {
    let _ = ASKED.try_with(|asked| asked.set(asked.get() + bytes));
}

// SAFETY: every call goes unchanged to the system allocator.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count(layout.size());
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        count(size.saturating_sub(layout.size()));
        unsafe { System.realloc(ptr, layout, size) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAlloc = CountingAlloc;

fn eval(page: &mut PageSession, source: &str) -> String {
    let events = page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
    events.into_iter().find_map(|event| match event {
        RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => {
            assert!(ok, "{value} while evaluating {source}");
            Some(value)
        }
        _ => None,
    }).expect("a script result")
}

#[test]
fn long_texts_are_copied_at_most_once_a_call() {
    const LEN: usize = 1 << 16;
    const CALLS: usize = 16;
    let mut page = PageSession::new(Size::new(400., 300.), RuntimeConfig::default());
    let html = "<select id=s><option id=o>x</select><input id=i>".into();
    page.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html }, &mut FixedTextMeasurer);
    eval(&mut page, &format!("var long = 'x'.repeat({LEN}), other = 'y'.repeat({LEN}), params = new URLSearchParams('a=1'), held = new URLSearchParams([[long, 'v']]);
        history.replaceState({{ long }}, ''); i.setCustomValidity(long); o.id = long; performance.mark(long)"));
    let mut over = Vec::new();
    // Each call, what it gives, and the most copies of the text it may make.
    for (call, gives, copies) in [
        ("history.state.long.length", LEN.to_string(), 0.),
        ("params.has(long)", "false".into(), 0.),
        ("held.has(long)", "true".into(), 0.),
        ("performance.getEntriesByName(other).length", "0".into(), 0.),
        ("performance.getEntriesByName(long).length", "1".into(), 0.),
        ("s.namedItem(other)", "null".into(), 0.),
        ("s.namedItem(long).text", "x".into(), 0.),
        ("i.validationMessage.length", LEN.to_string(), 1.),
    ] {
        // The first call may fill what later ones reuse.
        assert_eq!(eval(&mut page, &format!("String({call})")), gives, "{call}");
        let before = ASKED.get();
        let got = eval(&mut page, &format!("var got; for (let n = 0; n < {CALLS}; n++) got = {call}; String(got)"));
        let made = (ASKED.get() - before) as f64 / (LEN * CALLS) as f64;
        assert_eq!(got, gives, "{call}");
        if made > copies + 0.5 { over.push(format!("{call}: {made:.2} copies")); }
    }
    assert!(over.is_empty(), "{over:?}");
}

#[test]
fn reading_the_history_state_again_allocates_nothing() {
    let mut page = PageSession::new(Size::new(400., 300.), RuntimeConfig::default());
    page.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: "<p>x".into() }, &mut FixedTextMeasurer);
    eval(&mut page, "history.replaceState({ a: 1 }, ''); var first = history.state;
        function reads(calls) { let same = 0; for (let n = 0; n < calls; n++) same += history.state === first; return same }");
    let mut asked = |calls: usize| {
        let before = ASKED.get();
        assert_eq!(eval(&mut page, &format!("reads({calls})")), calls.to_string());
        ASKED.get() - before
    };
    asked(9000);
    let (few, many) = (asked(1000), asked(9000));
    assert_eq!(few, many, "8000 more reads");
}
