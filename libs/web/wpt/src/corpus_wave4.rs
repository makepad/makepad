//! The built-in corpus, part five (Wave 4): radial and conic gradients,
//! `space` and `round` tiling, per-axis `overflow: clip`, the collapsed
//! border edge grid, container queries, counters and `::marker`,
//! `clip-path`, `filter` and `backdrop-filter`, the `aspect-ratio` matrix,
//! sticky table parts, text decoration styles, soft hyphens and
//! `text-wrap: balance`.
//!
//! As in parts one to four, every expectation is what the specifications
//! (and so the major engines) give; each group names its source. Filter
//! references are sRGB values computed from the Filter Effects 1 matrices
//! and compared with a fuzz of 2. Where a specification leaves a detail to
//! the UA (the gap of a `double` line), the case says so.
#![forbid(unsafe_code)]
use crate::corpus_core::Builder;

pub(crate) fn add(b: &mut Builder) {
    b.shared_ref("w4-solid-underline", &deco("text-decoration:underline solid green 4px;text-underline-offset:2px"));
    css2(b);
    backgrounds(b);
    cascade(b);
    selectors(b);
    sizing(b);
    grid_flex(b);
    position(b);
    tables(b);
    contain(b);
    lists(b);
    masking(b);
    filters(b);
    text_decor(b);
    text(b);
}

/// `cs(id, prop)` reads a computed value, `sup(prop, value)` is
/// `CSS.supports`, `g(id, prop)` says whether `prop` (default `color`) is
/// green, and `m(id, selector)` is `Element.matches`.
const JS: &str = "<script>function cs(id, p) { return getComputedStyle(document.getElementById(id))[p]; }
function sup(p, v) { return CSS.supports(p, v); }
function g(id, p) { return cs(id, p || 'color') === 'rgb(0, 128, 0)'; }
function m(id, s) { return document.getElementById(id).matches(s); }</script>\n";

fn h(b: &mut Builder, name: &str, body: &str) {
    b.harness(name, &format!("{JS}{body}"));
}

/// Absolutely placed rectangles `(x, y, w, h, colour)`: reference drawings.
fn rects(list: &[(i32, i32, i32, i32, &str)]) -> String {
    list.iter().map(|(x, y, w, h, c)| format!(
        "<div style=\"position:absolute;left:{x}px;top:{y}px;width:{w}px;height:{h}px;background:{c}\"></div>")).collect()
}

/// A script that runs `js` in an animation frame and lets the snapshot
/// happen a frame later.
fn after_frame(js: &str) -> String {
    format!("<script>document.documentElement.className = 'reftest-wait';
requestAnimationFrame(function () {{ {js}; requestAnimationFrame(function () {{ document.documentElement.className = ''; }}); }});</script>")
}

/// The 100x100 `overflow:hidden` scroller `#s`, scrolled to `top` in a frame.
fn scrolled(inner: &str, top: i32) -> String {
    format!(r#"<div id=s style="width:100px;height:100px;overflow:hidden">{inner}</div>{}"#,
        after_frame(&format!("document.getElementById('s').scrollTop = {top}")))
}

/// One 50x20 swatch per `(background, filter)`, compared with a fuzz of 2.
fn filtered(list: &[(&str, &str)]) -> String {
    let mut s = String::from("<meta name=fuzzy content=\"0-2;0-10000\">");
    for (bg, f) in list {
        s.push_str(&format!("<div style=\"width:50px;height:20px;background:{bg};filter:{f}\"></div>"));
    }
    s
}

/// One 50x20 swatch per colour: the reference of [`filtered`].
fn swatches(colors: &[&str]) -> String {
    colors.iter().map(|c| format!("<div style=\"width:50px;height:20px;background:{c}\"></div>")).collect()
}

/// Five Ahem glyphs in a 40px line: the em box is `y` 10 to 30, the
/// baseline is at 26, and only the decoration is visible.
fn deco(style: &str) -> String {
    format!(r#"<div style="font:20px/2 Ahem;color:transparent;text-decoration-color:green;text-decoration-skip-ink:none;{style}">XXXXX</div>"#)
}

/// A layout test that shows `content` in the `::before` of every `[w]`
/// mark as 20px Ahem glyphs, so the mark's width `w` counts its characters.
/// `lower-roman` gives each small value its own length (3 `iii`, 8 `viii`,
/// 18 `xviii`).
fn counted(b: &mut Builder, name: &str, css: &str, body: &str) {
    let body = body.replace('[', "<span class=\"n test\" data-expected-width=").replace(']', "></span>");
    b.layout(name, &format!("<style>body {{ font: 20px/1 Ahem }} ol, ul {{ list-style: none; margin: 0; padding: 0 }} {css}</style>{body}"));
}

fn css2(b: &mut Builder) {
    b.module("CSS2/box");
    // CSS 2.1 Appendix E.2 step 10 and CSS UI 4 §3: an outline paints above
    // the in-flow content of its stacking context, inside its ancestors' clips.
    b.same_as("w4-outline-paints-above-a-later-sibling-background", "green-100",
        r#"<div style="margin:10px 10px 0;width:80px;height:80px;background:green;outline:10px solid green"></div><div style="width:100px;height:10px;background:red"></div>"#);
    b.same_as("w4-outline-stays-inside-an-ancestor-clip-above-its-content", "green-100",
        r#"<div style="width:100px;height:100px;overflow:hidden"><div style="height:50px;background:green;outline:50px solid green"></div><div style="height:50px;background:red"></div></div>"#);

    b.module("CSS2/normal-flow");
    // CSS 2.1 §17.6.2, as CSS Tables 3 and the engines size it: the table's
    // border and each cell's are half the collapsed border.
    b.layout("w4-collapsed-table-box-holds-the-outer-half-borders",
        r#"<table class=test style="border-collapse:collapse;border:10px solid" data-expected-width=120 data-expected-height=70><tr><td class=test style="padding:0;border:10px solid" data-expected-width=110 data-expected-height=60><div style="width:100px;height:50px"></div></td></tr></table>"#);
    // CSS Text 3 §6.1: U+00AD is invisible unless the line breaks there.
    b.layout("w4-soft-hyphen-is-an-invisible-break-opportunity",
        r#"<div style="font:20px/1 Ahem"><span class=test data-expected-width=80>XX&shy;XX</span>
<div class=test style="width:100px" data-expected-height=40>XXXX&shy;XXXX</div>
<div class=test style="width:200px" data-expected-height=20>XXXX&shy;XXXX</div></div>"#);
    // CSS 2.1 §12.4 and CSS Lists 3 §4: each `ol` resets `list-item`, and
    // an element without a box increments nothing.
    let item = ".n::before { content: counter(list-item, lower-roman) }";
    counted(b, "w4-nested-ol-numbers-from-one-again", item, "<ol><li>[20]<li>[40]<ol><li>[20]<li>[40]<li>[60]</ol><li>[60]</ol>");
    counted(b, "w4-display-none-item-is-not-numbered", item, r#"<ol><li>[20]<li style="display:none">X<li>[40]</ol>"#);

    b.module("CSS2/positioning");
    // CSS Positioned Layout 3 (sticky positioning): a sticky box moves to stay inside the
    // scrollport, and never leaves its containing block.
    b.reftest("w4-sticky-bottom-lifts-into-view",
        r#"<div style="width:100px;height:100px;overflow:hidden"><div style="height:300px"><div style="height:200px"></div><div style="position:sticky;bottom:0;height:50px;background:green"></div></div></div>"#,
        &rects(&[(0, 50, 100, 50, "green")]));
    b.reftest("w4-sticky-bottom-is-held-by-its-block-start",
        &scrolled(r#"<div style="height:150px"></div><div style="height:100px"><div style="height:60px"></div><div style="position:sticky;bottom:0;height:40px;background:green"></div></div><div style="height:300px"></div>"#, 80),
        &rects(&[(0, 70, 100, 30, "green")]));
}

fn backgrounds(b: &mut Builder) {
    b.module("css-backgrounds");
    let boxes = |list: &[&str]| -> String {
        list.iter().map(|g| format!(r#"<div style="width:90px;height:120px;margin-bottom:4px;background:{g}"></div>"#)).collect()
    };
    // CSS Images 3 §3.2.1: the ending shape of each extent keyword, centred
    // at (30, 40) in a 90x120 box so every radius is a whole number.
    b.reftest("w4-radial-circle-extents",
        &boxes(&["radial-gradient(circle closest-side at 30px 40px, red, blue)", "radial-gradient(circle farthest-side at 30px 40px, red, blue)",
            "radial-gradient(circle closest-corner at 30px 40px, red, blue)", "radial-gradient(circle farthest-corner at 30px 40px, red, blue)"]),
        &boxes(&["radial-gradient(circle 30px at 30px 40px, red, blue)", "radial-gradient(circle 80px at 30px 40px, red, blue)",
            "radial-gradient(circle 50px at 30px 40px, red, blue)", "radial-gradient(circle 100px at 30px 40px, red, blue)"]));
    // An ellipse to a corner keeps the ratio of the side radii (times √2);
    // the default is `ellipse farthest-corner at center`.
    b.reftest("w4-radial-ellipse-extents-and-default",
        &format!("<meta name=fuzzy content=\"0-1;0-3000\">{}", boxes(&["radial-gradient(ellipse closest-side at 30px 40px, red, blue)",
            "radial-gradient(ellipse farthest-side at 30px 40px, red, blue)", "radial-gradient(ellipse farthest-corner at 30px 40px, red, blue)", "radial-gradient(red, blue)"])),
        &boxes(&["radial-gradient(30px 40px at 30px 40px, red, blue)", "radial-gradient(60px 80px at 30px 40px, red, blue)",
            "radial-gradient(84.853px 113.137px at 30px 40px, red, blue)", "radial-gradient(63.640px 84.853px at 45px 60px, red, blue)"]));
    // A hard stop at the radius is a disc; only its edge pixels may differ
    // from an antialiased one.
    b.reftest("w4-radial-hard-stop-is-a-disc",
        r#"<meta name=fuzzy content="0-255;0-400"><div style="width:100px;height:100px;background:radial-gradient(circle 40px at 50px 50px, green 40px, transparent 40px)"></div>"#,
        r#"<div style="margin:10px;width:80px;height:80px;border-radius:40px;background:green"></div>"#);
    // CSS Images 3 §3.3: the stops of a repeating gradient repeat past the last one.
    b.reftest("w4-repeating-radial-rings",
        r#"<div style="width:100px;height:100px;background:repeating-radial-gradient(circle at 50px 50px, green 0 10px, white 10px 20px)"></div>"#,
        r#"<div style="width:100px;height:100px;background:radial-gradient(circle 80px at 50px 50px, green 0 10px, white 10px 20px, green 20px 30px, white 30px 40px, green 40px 50px, white 50px 60px, green 60px 70px, white 70px 80px)"></div>"#);
    // CSS Images 4 §3.3: a conic gradient starts at the top and turns clockwise; `from` rotates it, `at` moves its centre.
    b.reftest("w4-conic-hard-stops-are-quadrants",
        r#"<div style="width:100px;height:100px;background:conic-gradient(green 0 25%, blue 25% 50%, yellow 50% 75%, red 75%)"></div>"#,
        &rects(&[(50, 0, 50, 50, "green"), (50, 50, 50, 50, "blue"), (0, 50, 50, 50, "yellow"), (0, 0, 50, 50, "red")]));
    b.reftest("w4-conic-from-and-at",
        r#"<div style="width:100px;height:100px;background:conic-gradient(from 90deg at 25px 75px, green 0deg 180deg, blue 180deg)"></div>"#,
        &rects(&[(0, 0, 100, 75, "blue"), (0, 75, 100, 25, "green")]));
    b.reftest("w4-repeating-conic-tiles-a-checkerboard",
        r#"<div style="width:100px;height:50px;background:repeating-conic-gradient(green 0 25%, blue 25% 50%) 0 0 / 50px 50px"></div>"#,
        &rects(&(0..8).map(|i| (i % 4 * 25, i / 4 * 25, 25, 25, if (i % 4 + i / 4) % 2 == 0 { "blue" } else { "green" })).collect::<Vec<_>>()));
    // CSS Backgrounds 3 §3.4: tiling has no limit. The far corner of an
    // 8px grid on a 3000x3000 box (140 625 tiles), and of 750 stripe periods.
    let far = |style: &str| format!(r#"<div style="width:40px;height:40px;overflow:hidden"><div style="position:relative;left:-2960px;top:-2960px;width:3000px;height:3000px;{style}"></div></div>"#);
    let mut grid: Vec<_> = (0..5).map(|j| (0, j * 8, 40, 4, "blue")).collect();
    grid.extend((0..5).map(|i| (i * 8, 0, 4, 40, "green")));
    b.reftest("w4-fine-grid-tiles-reach-the-far-corner",
        &far("background:linear-gradient(90deg, green 4px, transparent 4px) 0 0 / 8px 8px, linear-gradient(blue 4px, white 4px) 0 0 / 8px 8px"), &rects(&grid));
    b.reftest("w4-fine-repeating-stripes-on-a-large-box",
        &far("background:repeating-linear-gradient(90deg, green 0 2px, white 2px 4px)"), &rects(&(0..10).map(|i| (i * 4, 0, 2, 40, "green")).collect::<Vec<_>>()));
    // `space` spreads the whole tiles that fit and places a lone tile by
    // `background-position`; `round` rescales the tile to fit a whole number of times.
    b.reftest("w4-background-repeat-space",
        r#"<div style="width:100px;height:40px;background:linear-gradient(green, green) 0 0 / 30px 40px space"></div><div style="width:50px;height:40px;background:linear-gradient(green, green) 100% 0 / 30px 40px space"></div>"#,
        &rects(&[(0, 0, 30, 40, "green"), (35, 0, 30, 40, "green"), (70, 0, 30, 40, "green"), (20, 40, 30, 40, "green")]));
    b.reftest("w4-background-repeat-round",
        r#"<div style="width:120px;height:40px;background:linear-gradient(90deg, green 50%, white 50%) 0 0 / 50px 20px round"></div>"#,
        &rects(&[(0, 0, 30, 40, "green"), (60, 0, 30, 40, "green")]));
    // CSSOM §6.7.2 with CSS Images 3 §3.2 and Images 4 §3.3: computed
    // gradients serialize in their grammar's order.
    h(b, "w4-gradient-serialization-and-validity", r#"<div id=a style="background-image:radial-gradient(circle at 10px 20px, red, blue)"></div><div id=b style="background-image:radial-gradient(20px 30px at 10px 20px, red, blue)"></div>
<div id=c style="background-image:conic-gradient(from 90deg at 10px 20px, red, blue)"></div><div id=d style="background-image:repeating-radial-gradient(circle closest-side at 10px 20px, red, blue 5px)"></div>
<script>
test(function () { assert_equals(cs('a', 'backgroundImage'), 'radial-gradient(circle at 10px 20px, rgb(255, 0, 0), rgb(0, 0, 255))'); assert_equals(cs('b', 'backgroundImage'), 'radial-gradient(20px 30px at 10px 20px, rgb(255, 0, 0), rgb(0, 0, 255))'); }, 'radial');
test(function () { assert_equals(cs('c', 'backgroundImage'), 'conic-gradient(from 90deg at 10px 20px, rgb(255, 0, 0), rgb(0, 0, 255))'); }, 'conic');
test(function () { assert_equals(cs('d', 'backgroundImage'), 'repeating-radial-gradient(circle closest-side at 10px 20px, rgb(255, 0, 0), rgb(0, 0, 255) 5px)'); }, 'repeating radial');
test(function () { assert_true(sup('background-image', 'conic-gradient(red 0deg, blue 1turn)')); assert_true(sup('background-image', 'radial-gradient(ellipse 10px 20px, red, blue)')); assert_false(sup('background-image', 'radial-gradient(circle 10px 20px, red, blue)')); assert_false(sup('background-image', 'conic-gradient(from 10px, red, blue)')); assert_false(sup('background-image', 'radial-gradient(circle -5px, red, blue)')); }, 'validity');
</script>"#);
}

fn cascade(b: &mut Builder) {
    b.module("css-cascade");
    // CSS Overflow 3 §3.1: `clip` beside `visible` clips one axis only;
    // beside a scrolling value it stays `clip` (CSSWG #5572).
    let big = |style: &str| format!(r#"<div style="width:100px;height:100px;{style}"><div style="width:200px;height:200px;background:green"></div></div>"#);
    b.reftest("w4-overflow-x-clip-leaves-y-visible", &big("overflow-x:clip"), &rects(&[(0, 0, 100, 200, "green")]));
    b.reftest("w4-overflow-y-clip-leaves-x-visible", &big("overflow-y:clip"), &rects(&[(0, 0, 200, 100, "green")]));
    h(b, "w4-overflow-clip-computed-pairs", r#"<div id=a style="overflow-y:clip"></div><div id=b style="overflow-x:hidden;overflow-y:clip"></div><div id=c style="overflow:clip"></div>
<script>
test(function () { assert_equals(cs('a', 'overflowX'), 'visible'); assert_equals(cs('a', 'overflowY'), 'clip'); }, 'visible beside clip stays visible');
test(function () { assert_equals(cs('b', 'overflowX'), 'hidden'); assert_equals(cs('b', 'overflowY'), 'clip'); }, 'clip beside hidden stays clip');
test(function () { assert_equals(cs('c', 'overflowX'), 'clip'); assert_equals(cs('c', 'overflowY'), 'clip'); }, 'clip on both axes');
</script>"#);
    // CSS Nesting 1: a sheet whose nested selectors double 31 times
    // still styles the page; the rules around it apply.
    h(b, "w4-nesting-bomb-leaves-the-sheet-working", &format!(r#"<style>#a {{ color: rgb(0, 128, 0) }} .x, .y {{ {} color: red; {} }} #b {{ color: rgb(0, 128, 0) }}</style><div id=a></div><div id=b></div>
<script>test(function () {{ assert_true(g('a')); assert_true(g('b')); }}, 'the rules before and after the nest apply');</script>"#, "& & { ".repeat(31), "}".repeat(31)));
    // CSS 2.1 §4.2: a declaration whose value has a component left
    // over is invalid and dropped, so the earlier one stays.
    h(b, "w4-leftover-components-make-a-declaration-invalid", r#"<div id=t style="font-style:italic;font-style:italic bold;cursor:pointer;cursor:pointer wait;text-decoration-line:underline;text-decoration-line:underline underline"></div>
<script>
test(function () { assert_equals(cs('t', 'fontStyle'), 'italic'); assert_equals(cs('t', 'cursor'), 'pointer'); assert_equals(cs('t', 'textDecorationLine'), 'underline'); }, 'the earlier valid declaration stays');
test(function () { assert_false(sup('border-top-left-radius', '1px 2px 3px')); assert_false(sup('box-shadow', '1px 1px red blue')); assert_false(sup('box-shadow', 'inset 1px 1px inset')); assert_false(sup('font-family', 'serif,')); assert_false(sup('align-items', 'center start')); }, 'leftover or repeated components');
test(function () { assert_true(sup('border-top-left-radius', '1px 2px')); assert_true(sup('box-shadow', 'inset 1px 1px red')); assert_true(sup('font-family', '"A B", serif')); assert_true(sup('text-decoration-line', 'underline overline')); }, 'the full grammar is still accepted');
</script>"#);
}

fn selectors(b: &mut Builder) {
    b.module("css-selectors");
    // Selectors 4 §4.5: `:has()` looks at every descendant, however many.
    h(b, "w4-has-sees-past-4096-descendants", &format!(r#"<style>#t:has(.x) {{ color: rgb(0, 128, 0) }} #u:has(.x) {{ color: rgb(0, 128, 0) }}</style><div id=t>{}<b class=x></b></div><div id=u><i></i></div>
<script>test(function () {{ assert_true(g('t')); assert_false(g('u')); }}, 'the 4201st descendant is found');</script>"#, "<i></i>".repeat(4200)));
    // Selectors 4 (`:nth-child()`): `of S` counts only the siblings that match S.
    h(b, "w4-nth-child-of-selector", r#"<style>li:nth-child(2 of .a) { color: rgb(0, 128, 0) } li:nth-last-child(1 of .a) { background-color: rgb(0, 128, 0) }</style>
<ul><li id=p class=a><li id=q><li id=r class=a><li id=s class=a><li id=t></ul>
<script>
test(function () { assert_true(g('r')); assert_false(g('p')); assert_false(g('q')); assert_false(g('s')); }, 'the second .a');
test(function () { assert_true(g('s', 'backgroundColor')); assert_false(g('t', 'backgroundColor')); assert_false(g('r', 'backgroundColor')); }, 'the last .a');
</script>"#);
    // Selectors 4 §17: `:is()` takes its most specific argument, `:where()` takes none.
    h(b, "w4-is-takes-its-most-specific-argument-where-takes-none", r#"<style>.a :is(.b, #nope) { color: rgb(0, 128, 0) } .a .b.b { color: rgb(255, 0, 0) } p { color: rgb(0, 128, 0) } :where(#w) { color: rgb(255, 0, 0) }</style>
<div class=a><span class=b id=t></span></div><p id=w></p>
<script>test(function () { assert_true(g('t')); }, ':is(.b, #id) outranks two classes'); test(function () { assert_true(g('w')); }, ':where(#id) loses to a type selector');</script>"#);
    // CSS Conditional 4 §2: `selector()` asks whether a selector parses.
    h(b, "w4-supports-selector-function", r#"<style>@supports selector(:has(> a)) { #t { color: rgb(0, 128, 0) } } @supports selector(:bogus(a)) { #t { color: rgb(255, 0, 0) } } @supports not selector(a::nope) { #u { color: rgb(0, 128, 0) } }</style>
<div id=t></div><div id=u></div>
<script>
test(function () { assert_true(g('t')); assert_true(g('u')); }, '@supports selector()');
test(function () { assert_true(CSS.supports('selector(:is(a, b))')); assert_false(CSS.supports('selector(a >> b)')); }, 'CSS.supports with selector()');
</script>"#);
    // Selectors 4 (the input pseudo-classes) and HTML §4.16.3: the form state pseudo-classes come from the attributes.
    h(b, "w4-required-and-optional", r#"<input id=a required><input id=b><select id=c required></select><textarea id=d></textarea><div id=e></div>
<script>
test(function () { assert_true(m('a', ':required')); assert_false(m('a', ':optional')); assert_true(m('c', ':required')); }, ':required');
test(function () { assert_true(m('b', ':optional')); assert_false(m('b', ':required')); assert_true(m('d', ':optional')); }, ':optional');
test(function () { assert_false(m('e', ':required')); assert_false(m('e', ':optional')); }, 'a div is neither');
</script>"#);
    h(b, "w4-read-only-and-read-write", r#"<input id=a><input id=b readonly><textarea id=c></textarea><textarea id=d readonly></textarea><div id=e></div><input id=f disabled>
<script>
test(function () { assert_true(m('a', ':read-write')); assert_false(m('a', ':read-only')); assert_true(m('c', ':read-write')); }, ':read-write');
test(function () { assert_true(m('b', ':read-only')); assert_true(m('d', ':read-only')); assert_true(m('e', ':read-only')); assert_true(m('f', ':read-only')); assert_false(m('b', ':read-write')); }, ':read-only');
</script>"#);
}

fn sizing(b: &mut Builder) {
    b.module("css-sizing");
    // CSS Sizing 4 §5: a definite minimum or maximum transfers through
    // the ratio to an automatic size on the other axis, never to a set one.
    b.layout("w4-ratio-max-height-caps-an-auto-width",
        r#"<div style="width:300px"><div class=test style="aspect-ratio:2/1;max-height:50px" data-expected-width=100 data-expected-height=50></div></div>"#);
    b.layout("w4-ratio-min-height-floors-an-auto-width",
        r#"<div style="width:100px"><div class=test style="aspect-ratio:2/1;min-height:100px" data-expected-width=200 data-expected-height=100></div></div>"#);
    b.layout("w4-ratio-set-width-is-not-capped-by-max-height",
        r#"<div class=test style="width:200px;aspect-ratio:2/1;max-height:50px" data-expected-width=200 data-expected-height=50></div>"#);
    // §5: the automatic minimum height is the content's, unless it is
    // set to zero or the box scrolls.
    b.layout("w4-ratio-content-grows-the-height-unless-told-not-to",
        r#"<div class=test style="width:100px;aspect-ratio:2/1" data-expected-height=80><div style="height:80px"></div></div>
<div class=test style="width:100px;aspect-ratio:2/1;min-height:0" data-expected-height=50><div style="height:80px"></div></div>
<div class=test style="width:100px;aspect-ratio:2/1;overflow:hidden" data-expected-height=50><div style="height:80px"></div></div>"#);
    // §5: the ratio is of the box that `box-sizing` names.
    b.layout("w4-ratio-follows-box-sizing",
        r#"<div class=test style="width:100px;padding:10px;aspect-ratio:2/1" data-expected-width=120 data-expected-height=70></div>
<div class=test style="box-sizing:border-box;width:100px;padding-left:20px;aspect-ratio:1/1" data-expected-width=100 data-expected-height=100></div>"#);
    // CSS Positioned Layout 3 (absolute sizing): an axis fixed by both insets gives the other through the ratio.
    b.layout("w4-ratio-abspos-height-from-inset-width",
        r#"<div style="position:relative;width:200px;height:300px"><div class=test style="position:absolute;left:20px;right:30px;top:10px;aspect-ratio:3/1" data-expected-width=150 data-expected-height=50></div></div>"#);
    b.layout("w4-ratio-abspos-width-from-inset-height",
        r#"<div style="position:relative;width:400px;height:300px"><div class=test style="position:absolute;left:0;top:0;bottom:0;aspect-ratio:1/2" data-expected-width=150 data-expected-height=300></div></div>"#);
    // §5: `auto <ratio>` prefers a replaced box's natural ratio; a bare ratio replaces it.
    b.layout("w4-ratio-auto-prefers-the-natural-ratio",
        r#"<canvas class=test width=100 height=50 style="display:block;width:60px;aspect-ratio:auto 1/1" data-expected-height=30></canvas><canvas class=test width=100 height=50 style="display:block;width:60px;aspect-ratio:1/1" data-expected-height=60></canvas>"#);
}

fn grid_flex(b: &mut Builder) {
    b.module("css-grid");
    // CSS Grid 2 (`grid-auto-flow`): `dense` restarts the search at the start of the
    // grid; without it the cursor only moves forward.
    b.layout("w4-grid-row-dense-backfills",
        r#"<div style="display:grid;grid-template-columns:repeat(3,50px);grid-auto-rows:20px;grid-auto-flow:row dense"><div style="grid-column:span 2"></div><div style="grid-column:span 2"></div><div class=test data-offset-x=100 data-offset-y=0></div></div>
<div style="display:grid;grid-template-columns:repeat(3,50px);grid-auto-rows:20px"><div style="grid-column:span 2"></div><div style="grid-column:span 2"></div><div class=test data-offset-x=100 data-offset-y=60></div></div>"#);
    b.layout("w4-grid-column-dense-backfills",
        r#"<div style="display:grid;grid-template-rows:repeat(3,20px);grid-auto-columns:50px;grid-auto-flow:column dense;width:200px"><div style="grid-row:span 2"></div><div style="grid-row:span 2"></div><div class=test data-offset-x=0 data-offset-y=40></div></div>"#);
    // CSS Grid 2 §6.2: an item stretched on one axis takes the other from its ratio.
    b.layout("w4-grid-item-ratio-follows-the-stretched-axis",
        r#"<div style="display:grid;grid-template-columns:300px;grid-template-rows:50px"><div class=test style="aspect-ratio:2/1;justify-self:start" data-expected-width=100 data-expected-height=50></div></div>
<div style="display:grid;grid-template-columns:100px"><div class=test style="aspect-ratio:2/1;align-self:start" data-expected-width=100 data-expected-height=50></div></div>"#);

    b.module("css-flexbox");
    // Flexbox 1 §4.5: with a ratio and a definite cross size the automatic
    // minimum is the transferred size, so the item does not shrink below it.
    b.layout("w4-flex-ratio-item-keeps-its-transferred-minimum",
        r#"<div style="display:flex;width:60px"><div class=test style="height:50px;aspect-ratio:2/1" data-expected-width=100></div></div>
<div style="display:flex;width:60px"><div class=test style="height:50px;aspect-ratio:2/1;min-width:0" data-expected-width=60></div></div>"#);
    b.layout("w4-flex-column-ratio-is-capped-by-max-height",
        r#"<div style="display:flex;flex-direction:column;align-items:flex-start;width:200px"><div class=test style="width:100px;aspect-ratio:1/1;max-height:60px" data-expected-width=100 data-expected-height=60></div></div>"#);
    // Flexbox 1 §9.2 step 3B: the flex base size comes from a definite
    // cross size, a stretched one in a definite single line included.
    b.layout("w4-flex-base-size-from-a-definite-cross-size",
        r#"<div style="display:flex;width:300px"><div class=test style="height:40px;aspect-ratio:3/1" data-expected-width=120></div></div>
<div style="display:flex;width:300px;height:80px"><div class=test style="aspect-ratio:1/1" data-expected-width=80 data-expected-height=80></div></div>"#);
}

fn position(b: &mut Builder) {
    b.module("css-position");
    // CSS Positioned Layout 3 (sticky positioning): a sticky table part is held by the
    // table, not by its row; only a scroll container is a scrollport.
    b.reftest("w4-sticky-th-stays-in-view-within-its-table",
        &scrolled(r#"<table style="border-spacing:0;width:100px"><thead><tr><th style="position:sticky;top:0;height:20px;padding:0;background:green"></th></tr></thead><tbody><tr><td style="height:400px;padding:0"></td></tr></tbody></table>"#, 150),
        &rects(&[(0, 0, 100, 20, "green")]));
    b.reftest("w4-sticky-top-offset-in-a-scroller",
        &scrolled(r#"<div style="height:50px"></div><div style="position:sticky;top:10px;height:20px;background:green"></div><div style="height:400px"></div>"#, 80),
        &rects(&[(0, 10, 100, 20, "green")]));
    b.reftest("w4-sticky-under-overflow-clip-follows-the-scroller",
        &scrolled(r#"<div style="overflow:clip;height:300px"><div style="height:50px"></div><div style="position:sticky;top:0;height:20px;background:green"></div></div><div style="height:300px"></div>"#, 290),
        &rects(&[(0, 0, 100, 10, "green")]));
}

fn tables(b: &mut Builder) {
    b.module("css-tables");
    // CSS 2.1 §17.6.2 and §17.6.2.1: every edge of the cell grid resolves
    // by itself (hidden, then width, then style, then cell over row over
    // row group over table) and is centred on its grid line.
    let t = |style: &str, rows: &str| format!(r#"<table style="border-collapse:collapse;{style}">{rows}</table>"#);
    let c = |w: i32, hh: i32, style: &str| format!(r#"<td style="padding:0;{style}"><div style="width:{w}px;height:{hh}px"></div></td>"#);
    b.reftest("w4-collapse-row-border",
        &t("", &format!(r#"<tr style="border-bottom:10px solid green">{}</tr><tr>{}</tr>"#, c(100, 40, ""), c(100, 40, ""))), &rects(&[(0, 40, 100, 10, "green")]));
    b.reftest("w4-collapse-row-group-border",
        &t("", &format!(r#"<tbody><tr>{}</tr></tbody><tbody style="border-top:6px solid green"><tr>{}</tr></tbody>"#, c(100, 40, ""), c(100, 40, ""))), &rects(&[(0, 40, 100, 6, "green")]));
    b.reftest("w4-collapse-rowspan-leaves-no-edge-inside-the-cell",
        &t("", &format!(r#"<tr><td rowspan=2 style="padding:0"><div style="width:50px;height:20px"></div></td>{}</tr><tr>{}</tr>"#, c(50, 20, "border-bottom:4px solid green"), c(50, 20, ""))),
        &rects(&[(50, 20, 50, 4, "green")]));
    b.reftest("w4-collapse-colspan-leaves-no-edge-inside-the-cell",
        &t("", &format!(r#"<tr><td colspan=2 style="padding:0"><div style="width:100px;height:20px"></div></td></tr><tr>{}{}</tr>"#, c(50, 20, "border-right:4px solid green"), c(50, 20, ""))),
        &rects(&[(50, 20, 4, 20, "green")]));
    let fill = |style: &str| format!(r#"<td style="padding:0;{style}"><div style="width:100px;height:50px;background:green"></div></td>"#);
    b.same_as("w4-collapse-hidden-on-a-row-wins-and-takes-no-space", "green-100",
        &t("", &format!(r#"<tr style="border-bottom:hidden">{}</tr><tr>{}</tr>"#, fill(""), fill("border-top:10px solid red"))));
    b.reftest("w4-collapse-style-width-and-origin-rank",
        &format!("{}{}{}", t("", &format!("<tr>{}{}</tr>", c(50, 20, "border-right:6px dotted red"), c(50, 20, "border-left:6px solid green"))),
            t("", &format!("<tr>{}{}</tr>", c(50, 20, "border-right:2px solid red"), c(50, 20, "border-left:6px solid green"))),
            t("", &format!(r#"<tr style="border-bottom:6px solid red">{}</tr><tr>{}</tr>"#, c(100, 20, "border-bottom:6px solid green"), c(100, 20, "")))),
        &rects(&[(50, 0, 6, 20, "green"), (50, 20, 6, 20, "green"), (0, 60, 100, 6, "green")]));
    b.reftest("w4-collapse-outer-border-lies-inside-the-table-box",
        &format!(r#"{}<div style="width:120px;height:30px;background:green"></div>"#, t("border:10px solid green", &format!("<tr>{}</tr>", c(100, 50, "border:10px solid green")))),
        r#"<div style="width:100px;height:50px;border:10px solid green"></div><div style="width:120px;height:30px;background:green"></div>"#);
}

fn contain(b: &mut Builder) {
    b.module("css-contain");
    // CSS Containment 3 (container queries): `@container` tests the content box of
    // the nearest ancestor container that has the name and can answer the
    // queried axes; an unknown size is false.
    h(b, "w4-cq-min-width-uses-the-content-box", r#"<style>.c { container-type: inline-size; width: 300px; padding: 0 50px } @container (min-width: 300px) { #t { color: rgb(0, 128, 0) } } @container (min-width: 301px) { #u { color: rgb(0, 128, 0) } }</style>
<div class=c><p id=t></p><p id=u></p></div>
<script>test(function () { assert_true(g('t')); assert_false(g('u')); }, 'min-width is inclusive and of the content box');</script>"#);
    h(b, "w4-cq-max-width", r#"<style>.c { container-type: inline-size; width: 300px } @container (max-width: 300px) { #t { color: rgb(0, 128, 0) } } @container (max-width: 299px) { #u { color: rgb(0, 128, 0) } }</style>
<div class=c><p id=t></p><p id=u></p></div>
<script>test(function () { assert_true(g('t')); assert_false(g('u')); }, 'max-width is inclusive');</script>"#);
    h(b, "w4-cq-range-syntax", r#"<style>.c { container-type: inline-size; width: 300px } @container (width >= 300px) { #t { color: rgb(0, 128, 0) } } @container (200px < width <= 300px) { #u { color: rgb(0, 128, 0) } }
@container (width > 300px) { #v { color: rgb(0, 128, 0) } } @container (inline-size < 400px) { #w { color: rgb(0, 128, 0) } }</style>
<div class=c><p id=t></p><p id=u></p><p id=v></p><p id=w></p></div>
<script>test(function () { assert_true(g('t')); assert_true(g('u')); assert_false(g('v')); assert_true(g('w')); }, 'ranges');</script>"#);
    h(b, "w4-cq-named-container", r#"<style>.o { container: sidebar / inline-size; width: 400px } .i { container-type: inline-size; width: 100px }
@container sidebar (min-width: 300px) { #t { color: rgb(0, 128, 0) } } @container (min-width: 300px) { #u { color: rgb(0, 128, 0) } } @container nope (min-width: 0px) { #v { color: rgb(0, 128, 0) } }</style>
<div class=o id=o><div class=i><p id=t></p><p id=u></p><p id=v></p></div></div>
<script>
test(function () { assert_true(g('t')); assert_false(g('u')); assert_false(g('v')); }, 'a name skips nearer containers; an unknown name matches nothing');
test(function () { assert_equals(cs('o', 'containerName'), 'sidebar'); assert_equals(cs('o', 'containerType'), 'inline-size'); }, 'the container shorthand');
</script>"#);
    h(b, "w4-cq-nested-containers-and-nested-rules", r#"<style>.o { container: outer / inline-size; width: 400px } .i { container-type: inline-size; width: 200px }
@container (min-width: 300px) { .i { color: rgb(0, 128, 0) } } @container (min-width: 150px) { .o { background-color: rgb(0, 128, 0) } }
@container outer (min-width: 300px) { @container (max-width: 250px) { #t { background-color: rgb(0, 128, 0) } } @container (min-width: 250px) { #u { background-color: rgb(0, 128, 0) } } }</style>
<div class=o id=o><div class=i id=i><p id=t></p><p id=u></p></div></div>
<script>
test(function () { assert_true(g('i')); assert_false(g('o', 'backgroundColor')); }, 'a container is queried by its descendants, not by itself');
test(function () { assert_true(g('t', 'backgroundColor')); assert_false(g('u', 'backgroundColor')); }, 'each nested condition finds its own container');
</script>"#);
    h(b, "w4-cq-inline-size-cannot-answer-height", r#"<style>.a { container-type: inline-size; width: 300px; height: 200px } .s { container-type: size; width: 300px; height: 200px } @container (min-height: 100px) { p { color: rgb(0, 128, 0) } }</style>
<div class=a><p id=t></p></div><div class=s><p id=u></p><div class=a><p id=v></p></div></div>
<script>test(function () { assert_false(g('t')); assert_true(g('u')); assert_true(g('v')); }, 'a height query passes over inline-size containers');</script>"#);
    b.layout("w4-cq-container-is-sized-as-if-empty",
        r#"<div class=test style="float:left;container-type:inline-size" data-expected-width=0><div style="width:200px;height:10px"></div></div>
<div style="clear:both"></div><div class=test style="container-type:size" data-expected-height=0><div style="height:50px"></div></div>
<div class=test style="container-type:inline-size" data-expected-height=50><div style="height:50px"></div></div>"#);
    b.same_as("w4-cq-resize-re-evaluates", "green-100", &format!(r#"<style>#c {{ container-type: inline-size; width: 300px }} #t {{ width: 100px; height: 100px; background: red }} @container (max-width: 150px) {{ #t {{ background: green }} }}</style>
<div id=c><div id=t></div></div>{}"#, after_frame("document.getElementById('c').style.width = '100px'")));
    h(b, "w4-cq-orientation-and-aspect-ratio", r#"<style>.c { container-type: size; width: 200px; height: 100px } @container (orientation: landscape) { #t { color: rgb(0, 128, 0) } } @container (orientation: portrait) { #u { color: rgb(0, 128, 0) } }
@container (aspect-ratio > 1/1) { #v { color: rgb(0, 128, 0) } } @container (min-aspect-ratio: 3/1) { #w { color: rgb(0, 128, 0) } } @container (aspect-ratio: 2/1) { #x { color: rgb(0, 128, 0) } }</style>
<div class=c><p id=t></p><p id=u></p><p id=v></p><p id=w></p><p id=x></p></div>
<script>test(function () { assert_true(g('t')); assert_false(g('u')); assert_true(g('v')); assert_false(g('w')); assert_true(g('x')); }, 'orientation and aspect-ratio');</script>"#);
    h(b, "w4-cq-boolean-logic-and-block-size", r#"<style>.c { container-type: size; width: 200px; height: 100px } @container (width > 100px) and (height > 50px) { #t { color: rgb(0, 128, 0) } } @container not (width > 1000px) { #u { color: rgb(0, 128, 0) } }
@container (width > 1000px) or (block-size >= 100px) { #v { color: rgb(0, 128, 0) } } @container (height: 100px) { #w { color: rgb(0, 128, 0) } } @container (width > 100px) and (height > 500px) { #x { color: rgb(0, 128, 0) } }</style>
<div class=c><p id=t></p><p id=u></p><p id=v></p><p id=w></p><p id=x></p></div>
<script>test(function () { assert_true(g('t')); assert_true(g('u')); assert_true(g('v')); assert_true(g('w')); assert_false(g('x')); }, 'and, not, or, block-size and height');</script>"#);
}

fn lists(b: &mut Builder) {
    b.module("css-lists");
    // CSS Lists 3 §4: a counter is reset, then incremented, then set; its
    // scope is its element, the element's descendants and following
    // siblings, and their descendants.
    let roman = ".n::before { content: counter(c, lower-roman) }";
    let list = ".l { counter-reset: c } .m { counter-increment: c }";
    counted(b, "w4-counter-reset-and-increment", &format!("{list} {roman}"),
        "<div class=l><div class=m>[20]</div><div class=m>[40]</div><div class=m>[60]</div></div><div class=l><div class=m>[20]</div></div>");
    // A value outside lower-roman's range (1 to 3999) falls back to decimal (CSS Counter Styles 3).
    counted(b, "w4-counter-increment-steps", &format!(".l {{ counter-reset: c 6 }} .m {{ counter-increment: c 2 }} .k {{ counter-reset: c 1 }} .k .m {{ counter-increment: c -5 }} {roman}"),
        "<div class=l><div class=m>[80]</div><div class=m>[20]</div><div class=m>[60]</div></div><div class=k><div class=m>[40]</div><div class=m>[40]</div><div class=m>[60]</div></div>");
    counted(b, "w4-counter-set-applies-after-the-increment", &format!("{list} .s {{ counter-set: c 18 }} {roman}"),
        r#"<div class=l><div class=m>[20]</div><div class="m s">[100]</div><div class=m>[60]</div></div>"#);
    counted(b, "w4-counters-joins-the-nested-scopes", &format!("{list} .n::before {{ content: counters(c, '.', lower-roman) }}"),
        "<div class=l><div class=m>[20]</div><div class=m>[40]<div class=l><div class=m>[80]</div><div class=m>[100]</div></div></div><div class=m>[60]</div></div>");
    counted(b, "w4-counter-scope-reaches-later-siblings-only", &format!(".r {{ counter-reset: c 7 }} .i {{ counter-increment: c }} {roman}"),
        "<div><div class=r></div><div>[60]</div><div class=i>[80]</div></div><div><div class=i>[20]</div><div class=i>[40]</div></div><div><div><div class=r></div></div><div>[20]</div></div>");
    // HTML §15.3.7 and §4.4.5/§4.4.8: `start` and `value` set `list-item`.
    let item = ".n::before { content: counter(list-item, lower-roman) }";
    counted(b, "w4-ol-start", item, "<ol start=7><li>[60]<li>[80]<li>[40]</ol>");
    counted(b, "w4-li-value", item, "<ol><li>[20]<li value=18>[100]<li>[60]</ol>");
    // CSS Lists 3 §3: `::marker` takes `color` and `content`; an outside
    // marker ends where its list item's box begins.
    let ol = "font: 20px/1 Ahem; margin: 0; padding-left: 100px";
    b.reftest("w4-marker-colour", &format!("<style>ol {{ {ol} }} li::marker {{ color: green }}</style><ol><li>X<li>X</ol>"),
        &format!("<style>ol {{ {ol}; color: green }} span {{ color: black }}</style><ol><li><span>X</span><li><span>X</span></ol>"));
    b.reftest("w4-marker-content-replaces-the-marker-string",
        &format!("<style>ul {{ {ol}; color: green }} li::marker {{ content: counter(list-item, lower-roman) }}</style><ul><li>X<li>X<li>X</ul>"),
        &rects(&[(80, 0, 40, 20, "green"), (60, 20, 60, 20, "green"), (40, 40, 80, 20, "green")]));
}

fn masking(b: &mut Builder) {
    b.module("css-masking");
    // CSS Masking 1 §5.1 with the basic shapes of CSS Shapes 1 §3.1; the
    // reference box is the border box.
    let clip = |size: &str, path: &str| format!(r#"<div style="{size};background:green;clip-path:{path}"></div>"#);
    b.reftest("w4-clip-path-inset",
        &format!("{}{}", clip("width:200px;height:200px", "inset(10px 20px 30px 40px)"), clip("width:200px;height:100px", "inset(10% 25%)")),
        &rects(&[(40, 10, 140, 160, "green"), (50, 210, 100, 80, "green")]));
    b.reftest("w4-clip-path-inset-round",
        &format!("<meta name=fuzzy content=\"0-64;0-120\">{}", clip("width:100px;height:100px", "inset(10px round 20px)")),
        r#"<div style="margin:10px;width:80px;height:80px;border-radius:20px;background:green"></div>"#);
    b.reftest("w4-clip-path-circle",
        &format!("<meta name=fuzzy content=\"0-64;0-300\">{}{}", clip("width:100px;height:100px", "circle(40px at 50px 50px)"), clip("width:100px;height:60px", "circle(closest-side at 30px 30px)")),
        r#"<div style="margin:10px;width:80px;height:80px;border-radius:40px;background:green"></div><div style="width:60px;height:60px;border-radius:30px;background:green"></div>"#);
    // An ellipse against the hard edge of the same ellipse as a gradient: only edge pixels may differ.
    b.reftest("w4-clip-path-ellipse",
        &format!("<meta name=fuzzy content=\"0-255;0-260\">{}", clip("width:100px;height:100px", "ellipse(40px 20px at 50px 50px)")),
        r#"<div style="width:100px;height:100px;background:radial-gradient(ellipse 40px 20px at 50px 50px, green 100%, transparent 100%)"></div>"#);
    // Two squares that share a corner and wind the same way: `nonzero`
    // fills both, `evenodd` leaves their overlap out.
    let twice = "0 0, 100px 0, 100px 100px, 0 100px, 0 0, 60px 0, 60px 60px, 0 60px";
    b.reftest("w4-clip-path-polygon-nonzero",
        &format!("{}{}", clip("width:100px;height:100px", "polygon(0 0, 100% 0, 100% 50%, 50% 50%, 50% 100%, 0 100%)"), clip("width:100px;height:100px", &format!("polygon(nonzero, {twice})"))),
        &rects(&[(0, 0, 100, 50, "green"), (0, 50, 50, 50, "green"), (0, 100, 100, 100, "green")]));
    b.reftest("w4-clip-path-polygon-evenodd", &clip("width:100px;height:100px", &format!("polygon(evenodd, {twice})")),
        &rects(&[(60, 0, 40, 100, "green"), (0, 60, 60, 40, "green")]));
}

fn filters(b: &mut Builder) {
    b.module("filter-effects");
    // Filter Effects 1 §5: each function with the `feColorMatrix` or
    // `feComponentTransfer` equivalent it names, applied in sRGB.
    b.reftest("w4-filter-grayscale-sepia-saturate",
        &filtered(&[("rgb(255, 0, 0)", "grayscale(1)"), ("rgb(0, 128, 0)", "grayscale(100%)"), ("rgb(0, 0, 255)", "grayscale(0.5)"),
            ("rgb(255, 0, 0)", "sepia(1)"), ("rgb(255, 0, 0)", "saturate(0)"), ("rgb(200, 100, 100)", "saturate(2)")]),
        &swatches(&["rgb(54, 54, 54)", "rgb(92, 92, 92)", "rgb(9, 9, 137)", "rgb(100, 89, 69)", "rgb(54, 54, 54)", "rgb(255, 79, 79)"]));
    b.reftest("w4-filter-invert-opacity-brightness-contrast",
        &filtered(&[("rgb(255, 0, 0)", "invert(1)"), ("rgb(200, 100, 50)", "invert(0.5)"), ("rgb(0, 128, 0)", "opacity(0.5)"), ("rgb(200, 100, 50)", "brightness(0.5)"),
            ("rgb(100, 50, 200)", "brightness(2)"), ("rgb(100, 150, 200)", "contrast(2)"), ("rgb(100, 150, 200)", "contrast(0)")]),
        &swatches(&["rgb(0, 255, 255)", "rgb(128, 128, 128)", "rgb(128, 192, 128)", "rgb(100, 50, 25)", "rgb(200, 100, 255)", "rgb(73, 173, 255)", "rgb(128, 128, 128)"]));
    // A filter list applies left to right.
    b.reftest("w4-filter-hue-rotate-and-list-order",
        &filtered(&[("rgb(255, 0, 0)", "hue-rotate(180deg)"), ("rgb(255, 0, 0)", "hue-rotate(90deg)"), ("rgb(100, 100, 100)", "brightness(2) invert(1)"),
            ("rgb(100, 100, 100)", "invert(1) brightness(2)"), ("rgb(0, 128, 0)", "none")]),
        &swatches(&["rgb(0, 109, 109)", "rgb(0, 91, 0)", "rgb(55, 55, 55)", "rgb(255, 255, 255)", "rgb(0, 128, 0)"]));
    // A blur leaves a flat area alone, `blur(0)` changes nothing, and the
    // blurred edge reaches past the box.
    b.same_as("w4-blur-leaves-a-flat-interior-unchanged", "green-200x100",
        r#"<div style="float:left;width:100px;height:100px;overflow:hidden"><div style="position:relative;left:-100px;top:-100px;width:300px;height:300px;background:green;filter:blur(5px)"></div></div><div style="float:left;width:100px;height:100px;background:green;filter:blur(0px)"></div>"#);
    b.differs("w4-blur-spreads-past-the-box-edge", "blank",
        r#"<div style="margin-left:100px;width:10px;height:100px;overflow:hidden"><div style="position:relative;left:-100px;width:100px;height:100px;background:green;filter:blur(5px)"></div></div>"#);
    b.reftest("w4-drop-shadow-offsets-a-copy-under-the-box",
        r#"<div style="width:50px;height:50px;background:green;filter:drop-shadow(20px 10px 0 blue)"></div>"#, &rects(&[(20, 10, 50, 50, "blue"), (0, 0, 50, 50, "green")]));
    // Filter Effects 2 §2: `backdrop-filter` filters what is painted behind the box.
    b.reftest("w4-backdrop-filter-filters-what-is-behind",
        r#"<div style="width:100px;height:100px;background:rgb(255, 0, 0)"></div><div style="position:absolute;left:0;top:0;width:50px;height:50px;backdrop-filter:invert(1)"></div><div style="position:absolute;left:0;top:50px;width:50px;height:50px;-webkit-backdrop-filter:invert(1)"></div>"#,
        &rects(&[(0, 0, 100, 100, "rgb(255, 0, 0)"), (0, 0, 50, 100, "rgb(0, 255, 255)")]));
    // Filter Effects 1 §5: a filter makes its box the containing block of
    // absolutely and fixed positioned descendants.
    b.reftest("w4-filter-contains-absolute-and-fixed-descendants",
        r#"<div style="margin:50px 0 0 50px;width:100px;height:100px;filter:brightness(1)"><div style="position:absolute;left:0;top:0;width:50px;height:50px;background:green"></div><div style="position:fixed;right:0;bottom:0;width:20px;height:20px;background:blue"></div></div>"#,
        &rects(&[(50, 50, 50, 50, "green"), (130, 130, 20, 20, "blue")]));
}

fn text_decor(b: &mut Builder) {
    b.module("css-text-decor");
    // CSS Text Decoration 4 §2: a set thickness and offset
    // place the underline exactly; a thicker overline grows up from the edge it has at `auto`.
    b.reftest("w4-underline-and-overline-thickness-and-offset",
        &format!("{}{}", deco("text-decoration-line:underline;text-decoration-thickness:4px;text-underline-offset:2px"), deco("text-decoration-line:overline;text-decoration-thickness:4px")),
        &rects(&[(0, 28, 100, 4, "green"), (0, 48, 100, 4, "green")]));
    // A percentage thickness is of 1em; the shorthand takes the thickness.
    b.reftest("w4-decoration-thickness-percent-and-em-offset",
        &deco("text-decoration:underline green 10%;text-underline-offset:0.2em"), &rects(&[(0, 30, 100, 2, "green")]));
    h(b, "w4-decoration-longhands-computed", r#"<div id=t style="text-decoration:underline wavy rgb(0, 128, 0) 3px;text-underline-offset:5px"></div><div id=u style="text-decoration:overline"></div>
<script>
test(function () { assert_equals(cs('t', 'textDecorationLine'), 'underline'); assert_equals(cs('t', 'textDecorationStyle'), 'wavy'); assert_equals(cs('t', 'textDecorationColor'), 'rgb(0, 128, 0)'); assert_equals(cs('t', 'textDecorationThickness'), '3px'); assert_equals(cs('t', 'textUnderlineOffset'), '5px'); }, 'the shorthand sets four longhands');
test(function () { assert_equals(cs('u', 'textDecorationLine'), 'overline'); assert_equals(cs('u', 'textDecorationStyle'), 'solid'); assert_equals(cs('u', 'textDecorationThickness'), 'auto'); assert_equals(cs('u', 'textUnderlineOffset'), 'auto'); }, 'omitted parts are initial');
test(function () { ['solid', 'double', 'dotted', 'dashed', 'wavy'].forEach(function (s) { assert_true(sup('text-decoration-style', s), s); }); assert_false(sup('text-decoration-style', 'zigzag')); assert_true(sup('text-decoration-thickness', 'from-font')); }, 'validity');
</script>"#);
    // `text-decoration-style: double` is two lines. Their gap is the UA's choice; here it is one thickness, as in Gecko.
    b.reftest("w4-double-underline-is-two-lines",
        &deco("text-decoration:underline double green 4px;text-underline-offset:2px"), &rects(&[(0, 28, 100, 4, "green"), (0, 36, 100, 4, "green")]));
    // `dotted` and `wavy` are not solid lines (their pattern is the UA's).
    b.differs("w4-dotted-underline-is-not-solid", "w4-solid-underline",
        &deco("text-decoration:underline dotted green 4px;text-underline-offset:2px"));
    b.differs("w4-wavy-underline-is-not-solid", "w4-solid-underline", &deco("text-decoration:underline wavy green 4px;text-underline-offset:2px"));
}

fn text(b: &mut Builder) {
    b.module("css-text");
    let txt = |style: &str, body: &str| format!(r#"<div style="font:20px/1 Ahem;color:green;width:200px;{style}">{body}</div>"#);
    // CSS Text 4 (`text-wrap`): `balance` evens the lines without adding one, and
    // each line still aligns in the full line box.
    b.reftest("w4-text-wrap-balance-evens-two-lines", &txt("text-wrap:balance", "XX XX XX XX"), &txt("", "XX XX<br>XX XX"));
    b.reftest("w4-balance-aligns-within-the-full-line-box", &txt("text-wrap:balance;text-align:right", "XX XX XX XX"), &txt("text-align:right", "XX XX<br>XX XX"));
    b.layout("w4-text-wrap-nowrap",
        r#"<div class=test style="font:20px/1 Ahem;width:100px;text-wrap:nowrap" data-expected-height=20>XX XX XX XX</div><div class=test style="font:20px/1 Ahem;width:100px" data-expected-height=40>XX XX XX XX</div>"#);
    h(b, "w4-text-wrap-and-hyphens-computed", r#"<div id=p style="text-wrap:balance;hyphens:none"><span id=c></span></div><div id=d></div>
<script>
test(function () { assert_equals(cs('c', 'textWrap'), 'balance'); assert_equals(cs('c', 'hyphens'), 'none'); }, 'both inherit');
test(function () { assert_equals(cs('d', 'textWrap'), 'wrap'); assert_equals(cs('d', 'hyphens'), 'manual'); }, 'initial values');
test(function () { assert_true(sup('text-wrap', 'nowrap')); assert_true(sup('hyphens', 'auto')); assert_false(sup('hyphens', 'sometimes')); }, 'validity');
</script>"#);
    // CSS Text 3 §6.1: `manual` breaks at U+00AD and shows a hyphen, which
    // must fit (the second block breaks at its space instead); `none`
    // takes the opportunity away.
    b.reftest("w4-hyphens-manual-breaks-at-a-soft-hyphen",
        &format!("{}{}", txt("width:100px;hyphens:manual", "XXXX&shy;XXXX"), txt("width:100px;hyphens:manual", "X XXX&shy;XX")),
        &rects(&[(0, 0, 100, 20, "green"), (0, 20, 80, 20, "green"), (0, 40, 20, 20, "green"), (0, 60, 100, 20, "green")]));
    b.reftest("w4-hyphens-none-ignores-a-soft-hyphen", &txt("width:100px;hyphens:none", "XXXX&shy;XXXX"), &rects(&[(0, 0, 160, 20, "green")]));
}
