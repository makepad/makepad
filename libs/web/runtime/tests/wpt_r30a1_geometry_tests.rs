//! DOM geometry of fragmented boxes (CSSOM View §6-7 over CSS Fragmentation 3), the
//! `VisualViewport` interface (CSSOM View §8) and the table border presentational hints
//! (HTML §15.3.8).

use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};

fn eval(html: &str, source: &str) -> String {
    let mut page = PageSession::new(Size::new(800.0, 600.0), RuntimeConfig::default());
    page.handle_command(
        PageCommand::LoadHtml {
            base_url: "https://geometry.test/".into(),
            html: format!("<!DOCTYPE html><style>body{{margin:0}}</style><body>{html}</body>").into(),
        },
        &mut FixedTextMeasurer,
    );
    let events = page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
    for event in events {
        if let RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) = event {
            assert!(ok, "script threw: {value}\n{source}");
            return value;
        }
    }
    panic!("no result for {source}");
}

#[test]
fn a_box_split_across_columns_has_a_rect_per_fragment() {
    let got = eval(
        "<div style='columns:3;column-gap:10px;column-fill:auto;width:320px;height:50px'>\
            <div id=b style='height:120px'></div></div>",
        "[Array.from(b.getClientRects(), r => [r.left, r.top, r.width, r.height].join(' ')).join(', '),
            b.offsetWidth, b.offsetHeight, b.offsetLeft, b.offsetTop,
            document.elementFromPoint(150, 25) === b, document.elementsFromPoint(250, 10)[0] === b].join(' | ')",
    );
    // Each column holds 50px of the box; offset sizes span all the fragments, and a point in
    // a later fragment hits the box.
    assert_eq!(got, "0 0 100 50, 110 0 100 50, 220 0 100 20 | 320 | 50 | 0 | 0 | true | true");
}

#[test]
fn an_inline_split_across_columns_has_a_rect_per_line() {
    // Four 84px words at 6px per character, one per 100px line, two 20px lines per column.
    let got = eval(
        "<div style='columns:2;column-gap:10px;column-fill:auto;width:210px;height:40px;font:10px/20px monospace'>\
            <span id=s>aaaaaaaaaaaaaa bbbbbbbbbbbbbb cccccccccccccc dddddddddddddd</span></div>",
        "[Array.from(s.getClientRects(), r => r.left + ' ' + r.top).join(', '), s.offsetWidth, s.offsetHeight].join(' | ')",
    );
    assert_eq!(got, "0 5, 0 25, 110 5, 110 25 | 194 | 30");
}

#[test]
fn table_border_attributes_map_to_outset_frames_and_inset_cells() {
    let got = eval(
        "<table id=t1 border=2><tr><td id=c1></td></tr></table>\
         <table id=t2 border=0 rules=groups frame=box><tbody><tr><td></td></tr></tbody></table>\
         <table id=t3 border=10 frame=hsides style='border-right-style:solid'><tr><td></td></tr></table>\
         <table id=t4 border=yes rules=all><tr><td id=c4></td></tr></table>\
         <table id=t5 border=3 frame=void><tr><td></td></tr></table>",
        r#"const s = (e, side) => { const c = getComputedStyle(e);
                return ['Width', 'Style', 'Color'].map(p => c['border' + side + p]).join(' '); };
            [s(t1, 'Left'), s(c1, 'Top'), s(t2, 'Left'), s(t3, 'Left'), s(t3, 'Top'), s(t3, 'Right'),
             s(c4, 'Top'), s(t5, 'Top')].join(' | ')"#,
    );
    assert_eq!(got, "2px outset rgb(128, 128, 128) | 1px inset rgb(128, 128, 128) | 1px outset rgb(0, 0, 0) \
        | 0px hidden rgb(128, 128, 128) | 10px outset rgb(128, 128, 128) | 10px solid rgb(128, 128, 128) \
        | 1px solid rgb(128, 128, 128) | 0px hidden rgb(128, 128, 128)");
}

#[test]
fn a_changed_table_border_attribute_restyles_the_table() {
    let got = eval(
        "<table id=t><tr><td id=c></td></tr></table>",
        r#"const before = getComputedStyle(t).borderTopStyle;
            t.setAttribute('border', '4');
            [before, getComputedStyle(t).borderTopWidth, getComputedStyle(t).borderTopStyle,
             getComputedStyle(c).borderTopStyle].join(' ')"#,
    );
    assert_eq!(got, "none 4px outset inset");
}

#[test]
fn the_visual_viewport_is_an_event_target_interface() {
    let got = eval(
        "",
        r#"const throws = f => { try { f(); return 'no'; } catch (e) { return e.name; } };
            const before = visualViewport.onscroll;
            visualViewport.onscroll = () => {};
            [typeof VisualViewport, visualViewport instanceof VisualViewport, Object.getPrototypeOf(VisualViewport) === EventTarget,
             VisualViewport.length, throws(() => new VisualViewport()), throws(() => VisualViewport.prototype.width),
             visualViewport.width, visualViewport.scale, before, typeof visualViewport.onscroll].join()"#,
    );
    assert_eq!(got, "function,true,true,0,TypeError,TypeError,800,1,,function");
}
