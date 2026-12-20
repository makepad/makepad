#![forbid(unsafe_code)]
//! The highlight pseudo-elements: what `getComputedStyle()` answers, what is painted over the
//! text they cover, and which changes paint it anew.

use makepad_web_net::MockTransport;
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{Color, DisplayItem, DisplayList, FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::time::Duration;

/// A page of 20 px text, 12 px and 24 px to a letter, and `mark(name, node, start, end, priority)`.
fn page(css: &str, body: &str) -> PageSession {
    let html = format!("<!doctype html><style>body{{margin:0;font-size:20px}}{css}</style>{body}<script>\
        function range(n, a, b) {{ const r = new Range; r.setStart(n, a); r.setEnd(n, b); return r }}\
        function mark(name, n, a, b, priority = 0) {{ const h = new Highlight(range(n, a, b)); h.priority = priority;\
            CSS.highlights.set(name, h); return h }}\
        const style = (pseudo, key, n = t) => getComputedStyle(n, pseudo)[key];</script>");
    let mut page = PageSession::with_transport(Size::new(400., 300.), RuntimeConfig::default(), MockTransport::default());
    page.handle_command(PageCommand::LoadHtml { base_url: "https://example.test/".into(), html }, &mut FixedTextMeasurer);
    page
}

/// What `script` answers, and the frame after it when there is one.
fn turn(page: &mut PageSession, script: &str) -> (String, bool) {
    let mut events = page.handle_command(PageCommand::EvalJs { id: 1, source: script.into() }, &mut FixedTextMeasurer);
    events.extend(page.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer));
    let framed = events.iter().any(|e| matches!(e, RuntimeEvent::Page(PageEvent::Frame(_))));
    let value = events.into_iter().find_map(|e| match e {
        RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => {
            assert!(ok, "script threw {value}: {script}");
            Some(value)
        }
        _ => None,
    });
    (value.expect("script result"), framed)
}

fn eval(page: &mut PageSession, script: &str) -> String { turn(page, script).0 }

fn list(page: &PageSession) -> &DisplayList { page.display_list().expect("a frame") }

/// Where the rectangles filled with `color` start and end in x, to the pixel, in order.
fn filled(page: &PageSession, color: Color) -> Vec<(i32, i32)> {
    list(page).items.iter().filter_map(|item| match item {
        DisplayItem::FillRect { rect, color: c, .. } if *c == color && rect.width > 0. => {
            Some((rect.x.round() as i32, rect.right().round() as i32))
        }
        _ => None,
    }).collect()
}

/// The text in sight and its colours, in order.
fn texts(page: &PageSession) -> Vec<(String, Color)> {
    let list = list(page);
    list.items.iter().filter_map(|item| match item {
        DisplayItem::TextRun { span, color, .. } if color.a > 0 => Some((list.text(*span).to_owned(), *color)),
        _ => None,
    }).collect()
}

fn text(s: &str, color: Color) -> (String, Color) { (s.to_owned(), color) }

const RED: Color = Color { r: 255, g: 0, b: 0, a: 255 };
const LIME: Color = Color { r: 0, g: 255, b: 0, a: 255 };
const BLUE: Color = Color { r: 0, g: 0, b: 255, a: 255 };
const BLACK: Color = Color { r: 0, g: 0, b: 0, a: 255 };

#[test]
fn a_highlight_is_styled_by_its_name_and_inherits_from_that_of_the_parent() {
    let mut page = page("#p::highlight(a){color:lime;background-color:blue;text-shadow:1em 0 red}\
        #t{font-size:40px;color:red} #t::highlight(a){text-decoration-line:underline;display:none;width:9px} ::highlight(*){opacity:.5}\
        ::highlight(b){color:currentcolor;background-color:red} .c::highlight(b){background-color:blue} ::highlight(b){background-color:lime}\
        #p::selection{background-color:lime}", "<div id=p><p id=t class=c>text</p></div>");
    for (script, expected) in [
        ("style('::highlight(a)', 'color')", "rgb(0, 255, 0)"),
        ("style('::highlight(a)', 'backgroundColor')", "rgb(0, 0, 255)"),
        ("style('::highlight(a)', 'textShadow')", "rgb(255, 0, 0) 20px 0px 0px"),
        ("style('::highlight(a)', 'textDecorationLine')", "underline"),
        ("style('::highlight(a)', 'fontSize')", "40px"),
        ("style('::highlight(a)', 'opacity')", "0.5"),
        ("style('::highlight(a)', 'backgroundColor', p.parentNode)", "rgba(0, 0, 0, 0)"),
        ("style('::highlight(b)', 'color')", "rgb(255, 0, 0)"),
        ("style('::highlight(b)', 'backgroundColor')", "rgb(0, 0, 255)"),
        ("style('::highlight(c)', 'color')", "rgb(255, 0, 0)"),
        ("style('::selection', 'backgroundColor')", "rgb(0, 255, 0)"),
        ("style(':highlight(a)', 'backgroundColor')", ""),
    ] {
        assert_eq!(eval(&mut page, script), expected, "{script}");
    }
}

#[test]
fn highlights_are_painted_under_the_text_and_recolour_it() {
    let mut page = page("::highlight(a){background-color:red;color:lime} ::highlight(b){background-color:blue}", "<p id=t style='margin:0'>one two three</p>");
    assert_eq!(texts(&page), [text("one two three", BLACK)]);
    let count = list(&page).items.len();
    assert!(turn(&mut page, "mark('a', t.firstChild, 4, 7); 0").1);
    assert_eq!(filled(&page, RED), [(48, 84)]);
    assert_eq!(texts(&page), [text("one ", BLACK), text(" three", BLACK), text("two", LIME)]);
    // Over it by when it was registered, then by its priority.
    eval(&mut page, "mark('b', t.firstChild, 2, 6); 0");
    let order = |page: &PageSession| list(page).items.iter().filter_map(|item| match item {
        DisplayItem::FillRect { color, .. } if [RED, BLUE].contains(color) => Some(*color),
        _ => None,
    }).collect::<Vec<_>>();
    assert_eq!(order(&page), [RED, BLUE]);
    eval(&mut page, "CSS.highlights.get('a').priority = 1");
    assert_eq!(order(&page), [BLUE, RED]);
    assert_eq!(texts(&page).iter().filter(|t| t.1 == LIME).map(|t| t.0.as_str()).collect::<String>(), "two");
    assert!(!turn(&mut page, "0").1, "nothing changed");
    eval(&mut page, "CSS.highlights.clear()");
    assert_eq!((texts(&page), list(&page).items.len()), (vec![text("one two three", BLACK)], count));
}

#[test]
fn a_change_of_a_range_the_text_or_a_class_paints_it_anew() {
    let mut page = page("::highlight(a){background-color:red} .on::highlight(a){background-color:blue}", "<p id=t style='margin:0'>one two</p>");
    eval(&mut page, "var h = mark('a', t.firstChild, 0, 3); 0");
    assert_eq!(filled(&page, RED), [(0, 36)]);
    eval(&mut page, "[...h][0].setEnd(t.firstChild, 5)");
    assert_eq!(filled(&page, RED), [(0, 60)]);
    eval(&mut page, "t.firstChild.deleteData(0, 2)");
    assert_eq!(filled(&page, RED), [(0, 36)]);
    eval(&mut page, "t.className = 'on'");
    assert_eq!((filled(&page, RED), filled(&page, BLUE)), (vec![], vec![(0, 36)]));
    eval(&mut page, "h.clear(); h.add(new StaticRange({startContainer: t.firstChild, startOffset: 4, endContainer: t, endOffset: 1})); 0");
    assert_eq!(filled(&page, BLUE), [(48, 60)]);
}

#[test]
fn a_decoration_of_a_highlight_has_its_own_colour_beside_that_of_the_text() {
    let mut page = page("#t{margin:0;text-decoration:underline} ::highlight(a){color:lime;text-decoration:line-through blue}", "<p id=t>one two</p>");
    eval(&mut page, "mark('a', t.firstChild, 0, 3); 0");
    let lines: Vec<(bool, bool, Color)> = list(&page).items.iter().filter_map(|item| match item {
        DisplayItem::TextRun { decoration: Some(d), .. } => Some((d.underline, d.line_through, d.color)),
        _ => None,
    }).filter(|l| l.0 || l.1).collect();
    assert_eq!(lines, [(true, false, BLACK), (true, false, LIME), (false, true, BLUE)]);
}

#[test]
fn a_piece_keeps_the_line_over_its_spaces_and_lies_over_the_letter_spacing_it_holds() {
    let mut page = page("#t{margin:0;text-decoration:underline} #u{letter-spacing:4px} ::highlight(a){background-color:red} i{font-style:normal}\
        i::highlight(a){background-color:blue}", "<p id=t>one two</p><p id=u style='margin:0'>ab<i>cd</i>e</p>");
    eval(&mut page, "mark('a', t.firstChild, 0, 3); 0");
    let underlined = |page: &PageSession| list(page).items.iter().filter_map(|item| match item {
        DisplayItem::TextRun { pos, max_width, decoration: Some(d), .. } if d.underline => Some((pos.x.round() as i32, max_width.round() as i32)),
        _ => None,
    }).collect::<Vec<_>>();
    assert_eq!(underlined(&page), [(36, 48), (0, 36)]);
    eval(&mut page, "CSS.highlights.get('a').clear(); mark('a', u.firstChild, 0, 1); 0");
    assert_eq!(filled(&page, RED), [(0, 12)], "a highlighted letter alone");
    eval(&mut page, "mark('a', u, 0, 3); 0");
    assert_eq!((filled(&page, RED), filled(&page, BLUE)), (vec![(0, 32), (64, 76), (60, 64)], vec![(32, 60)]), "the space between two elements is their parent's");
}

#[test]
fn no_line_goes_over_the_white_space_at_the_ends_of_a_line() {
    let mut page = page("#t{margin:0;white-space:pre;text-decoration:underline} ::highlight(a){background-color:red;text-decoration:overline lime}", "<p id=t>  ab  </p>");
    let lines = |page: &PageSession| list(page).items.iter().filter_map(|item| match item {
        DisplayItem::TextRun { pos, max_width, decoration: Some(d), .. } if d.underline || d.overline => {
            Some((d.underline, pos.x.round() as i32, max_width.round() as i32))
        }
        _ => None,
    }).collect::<Vec<_>>();
    assert_eq!(lines(&page), [(true, 24, 24)]);
    eval(&mut page, "mark('a', t.firstChild, 0, 6); 0");
    assert_eq!((lines(&page), filled(&page, RED)), (vec![(true, 24, 24), (false, 24, 24)], vec![(0, 72)]));
    eval(&mut page, "mark('a', t.firstChild, 0, 1); 0");
    assert_eq!((lines(&page), filled(&page, RED)), (vec![(true, 24, 24)], vec![(0, 12)]));
}

#[test]
fn a_range_finds_its_letters_in_text_that_is_cut_or_in_another_case() {
    let mut page = page("p{margin:0} #t{width:60px;overflow:hidden;white-space:nowrap;text-overflow:ellipsis} #u{text-transform:uppercase}\
        ::highlight(a){background-color:red}", "<p id=t>abcdefgh</p><p id=u>a\u{DF}b\u{3AC}c</p>");
    eval(&mut page, "mark('a', t.firstChild, 2, 4); 0");
    assert_eq!(filled(&page, RED), [(24, 48)]);
    eval(&mut page, "mark('a', t.firstChild, 2, 5); 0");
    assert_eq!(filled(&page, RED), [(24, 48), (48, 60)], "the ellipsis stands for the text that is cut");
    for (from, to, shown) in [(1, 2, (12, 36)), (2, 3, (36, 48)), (4, 5, (60, 72))] {
        eval(&mut page, &format!("mark('a', u.firstChild, {from}, {to}); 0"));
        assert_eq!(filled(&page, RED), [shown], "{from}..{to}");
    }
}

#[test]
fn a_block_caret_stands_over_the_character_after_it() {
    let mut page = page("#t{margin:0;outline:none;caret-shape:block;caret-color:lime}", "<p id=t contenteditable>one</p>");
    assert_eq!(filled(&page, LIME), []);
    eval(&mut page, "t.focus()");
    assert_eq!((filled(&page, LIME), texts(&page)), (vec![(0, 12)], vec![text("ne", BLACK), text("o", BLACK)]));
    eval(&mut page, "t.style.caretColor = 'lime red'; getSelection().collapse(t.firstChild, 1)");
    assert_eq!((filled(&page, LIME), texts(&page)), (vec![(12, 24)], vec![text("o", BLACK), text("e", BLACK), text("n", RED)]));
    for script in ["getSelection().collapse(t.firstChild, 3)", "getSelection().setBaseAndExtent(t.firstChild, 0, t.firstChild, 1)", "t.blur()"] {
        eval(&mut page, script);
        assert_eq!(filled(&page, LIME), [], "{script}");
    }
}

#[test]
fn a_selection_is_painted_where_it_can_be_selected() {
    let mut page = page("::selection{background-color:red;color:lime} i{font-style:normal;user-select:none}", "<p id=t style='margin:0'>one <i>two</i> three</p>");
    eval(&mut page, "getSelection().selectAllChildren(t)");
    assert_eq!(filled(&page, RED), [(0, 48), (84, 156)]);
    assert!(list(&page).items.iter().all(|i| !matches!(i, DisplayItem::FillRect { rect, color: RED, .. } if rect.height != 24.)), "as tall as the line");
    assert_eq!(texts(&page), [text("one ", LIME), text("two", BLACK), text(" three", LIME)]);
    eval(&mut page, "getSelection().removeAllRanges()");
    assert_eq!(filled(&page, RED), []);
}

#[test]
fn the_selection_of_a_textarea_shows_while_it_is_focused() {
    let mut page = page("textarea{margin:0;border:0;padding:0;font:20px sans-serif;width:200px} ::selection{background-color:red;color:lime}", "<textarea id=t>one two</textarea>");
    eval(&mut page, "t.focus(); t.setSelectionRange(2, 5)");
    assert_eq!(filled(&page, RED), [(24, 60)]);
    assert_eq!(texts(&page).into_iter().filter(|t| t.1 == LIME).map(|t| t.0).collect::<String>(), "e t");
    eval(&mut page, "t.blur()");
    assert_eq!(filled(&page, RED), []);
}

#[test]
fn a_frame_has_highlights_of_its_own() {
    let mut page = page("iframe{border:0;width:200px;height:50px}", "<iframe id=f srcdoc=\"<style>body{margin:0;font-size:20px}\
        ::highlight(a){background-color:red}</style><p id=t style='margin:0'>one two</p>\"></iframe>");
    eval(&mut page, "var w = f.contentWindow, n = w.document.getElementById('t').firstChild, r = w.document.createRange();\
        r.setStart(n, 4); r.setEnd(n, 7); w.CSS.highlights.set('a', new w.Highlight(r)); 0");
    assert_eq!(filled(&page, RED), [(48, 84)]);
    assert_eq!(eval(&mut page, "w.getComputedStyle(n.parentNode, '::highlight(a)').backgroundColor"), "rgb(255, 0, 0)");
    eval(&mut page, "f.remove()");
    assert_eq!(filled(&page, RED), []);
}

#[test]
fn the_text_an_address_names_is_highlighted_and_scrolled_to() {
    let mut page = page("::target-text{background-color:red;color:lime} :target{z-index:3}", "<div style='height:2000px'></div><p id=t style='margin:0'>find <b>me</b> here</p><p id=u>x</p>");
    eval(&mut page, "location.hash = '#:~:text=find%20ME'; 0");
    assert_eq!(texts(&page).into_iter().filter(|t| t.1 == LIME).map(|t| t.0).collect::<String>(), "find me");
    assert_eq!(eval(&mut page, "[scrollY > 1000, style(null, 'zIndex')].join()"), "true,3");
    eval(&mut page, "location.hash = '#u:~:text=nowhere'; 0");
    assert_eq!((filled(&page, RED), eval(&mut page, "style(null, 'zIndex', u)")), (vec![], "3".to_owned()));
}
