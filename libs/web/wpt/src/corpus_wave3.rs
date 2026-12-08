//! The built-in corpus, part four (Wave 3): CSS Nesting, Media Queries 4
//! ranges, the Values 4 math functions, Color 4 and 5, multi-layer
//! backgrounds, `object-fit`, `outline`, `overflow: clip`, used grid tracks,
//! stacking contexts that capture out-of-flow boxes from above, collapsed
//! table borders and text overflow.
//!
//! As in parts one to three, every expectation is what the specifications
//! (and so the major engines) give. Colour references are sRGB values
//! computed in f64 from the Color 4 matrices and compared with a fuzz of 2.
#![forbid(unsafe_code)]
use crate::corpus_core::Builder;

pub(crate) fn add(b: &mut Builder) {
    css2(b);
    cascade(b);
    selectors(b);
    values(b);
    sizing(b);
    grid(b);
    flexbox(b);
    display(b);
    backgrounds(b);
    color(b);
    position(b);
    transforms(b);
    tables(b);
}

/// `cs(id, prop)` reads a computed value; `sup(prop, value)` is `CSS.supports`.
const JS: &str = "<script>function cs(id, p) { return getComputedStyle(document.getElementById(id))[p]; }
function sup(p, v) { return CSS.supports(p, v); }</script>\n";

fn h(b: &mut Builder, name: &str, body: &str) {
    b.harness(name, &format!("{JS}{body}"));
}

/// Absolutely placed rectangles `(x, y, w, h, colour)`: reference drawings.
fn rects(list: &[(i32, i32, i32, i32, &str)]) -> String {
    list.iter().map(|(x, y, w, h, c)| format!(
        "<div style=\"position:absolute;left:{x}px;top:{y}px;width:{w}px;height:{h}px;background:{c}\"></div>")).collect()
}

/// One 50x20 swatch per colour, stacked.
fn swatches(colors: &[&str]) -> String {
    let mut s = String::from("<meta name=fuzzy content=\"0-2;0-10000\">");
    for c in colors {
        s.push_str(&format!("<div style=\"width:50px;height:20px;background:{c}\"></div>"));
    }
    s
}

/// A page that scrolls the 100x100 `overflow:hidden` scroller `#s` in an
/// animation frame, then lets the snapshot happen a frame later.
fn scrolled(inner: &str, js: &str) -> String {
    format!(r#"<div id=s style="width:100px;height:100px;overflow:hidden">{inner}</div><script>document.documentElement.className = 'reftest-wait';
requestAnimationFrame(function () {{ {js}; requestAnimationFrame(function () {{ document.documentElement.className = ''; }}); }});</script>"#)
}

fn css2(b: &mut Builder) {
    b.module("CSS2/box");
    b.layout("outline-takes-no-space",
        r#"<div style="height:50px;outline:10px solid blue"></div><div class=test style="height:10px;outline:5px solid blue;outline-offset:20px" data-offset-y=50 data-expected-height=10 data-expected-width=800></div>"#);
    b.reftest("outline-offset-leaves-a-gap",
        r#"<div style="margin:20px;width:60px;height:60px;background:green;outline:10px solid green;outline-offset:10px"></div>"#,
        r#"<div style="width:80px;height:80px;border:10px solid green;position:relative"><div style="position:absolute;left:10px;top:10px;width:60px;height:60px;background:green"></div></div>"#);
    h(b, "logical-border-shorthands", r#"<div id=t style="border-inline:3px solid rgb(0, 128, 0);border-block-style:dashed;border-block-width:2px"></div>
<script>
test(function () { assert_equals(cs('t', 'borderLeftWidth'), '3px'); assert_equals(cs('t', 'borderRightColor'), 'rgb(0, 128, 0)'); assert_equals(cs('t', 'borderRightStyle'), 'solid'); }, 'border-inline sets left and right');
test(function () { assert_equals(cs('t', 'borderTopWidth'), '2px'); assert_equals(cs('t', 'borderBottomStyle'), 'dashed'); }, 'border-block longhands set top and bottom');
</script>"#);
    b.layout("logical-borders-in-border-box",
        r#"<div class=test style="box-sizing:border-box;width:100px;height:100px;border-inline:10px solid;border-block:5px solid" data-expected-client-width=80 data-expected-client-height=90></div>"#);

    b.module("CSS2/floats");
    b.layout("float-aspect-ratio-transfers-min-height",
        r#"<div style="width:300px"><div class=test style="float:left;aspect-ratio:1/1;min-height:80px" data-expected-width=80 data-expected-height=80></div></div>"#);
    b.layout("overflow-x-clip-does-not-avoid-floats",
        r#"<div style="width:100px"><div style="float:left;width:50px;height:50px"></div><div class=test style="overflow-x:clip;height:20px" data-expected-width=100 data-offset-x=0></div></div>"#);

    b.module("CSS2/margin-collapsing");
    b.layout("isolation-still-collapses",
        r#"<div class=test style="isolation:isolate" data-offset-y=20 data-expected-height=10><div style="margin-top:20px;height:10px"></div></div>"#);
    b.layout("overflow-clip-still-collapses",
        r#"<div class=test style="overflow:clip" data-offset-y=20 data-expected-height=10><div style="margin-top:20px;height:10px"></div></div>"#);

    b.module("CSS2/normal-flow");
    b.reftest("text-overflow-ellipsis",
        r#"<div style="font:10px/10px Ahem;color:green;width:45px;overflow:hidden;white-space:nowrap;text-overflow:ellipsis">XXXXXXXX</div>"#,
        r#"<div style="width:40px;height:10px;background:green"></div>"#);
    b.layout("keep-all-holds-cjk-together",
        r#"<div class=test style="font:10px/10px Ahem;width:25px;word-break:keep-all" data-expected-height=10>日本語日本</div><div class=test style="font:10px/10px Ahem;width:25px" data-expected-height=30>日本語日本</div>"#);
    b.layout("break-spaces-wraps-trailing-spaces",
        "<div class=test style=\"font:10px/10px Ahem;width:30px;white-space:break-spaces\" data-expected-height=20>X    </div><div class=test style=\"font:10px/10px Ahem;width:30px;white-space:pre-wrap\" data-expected-height=10>X    </div>");
    b.layout("outline-on-inline-block-takes-no-space",
        r#"<div style="font:10px/10px Ahem"><span style="display:inline-block;width:20px;height:10px;outline:5px solid blue"></span><span class=test style="display:inline-block;width:20px;height:10px" data-offset-x=20></span></div>"#);

    b.module("CSS2/positioning");
    b.reftest("sticky-ignores-overflow-x-clip",
        &scrolled(r#"<div style="overflow-x:clip"><div style="height:50px"></div><div style="position:sticky;top:0;height:50px;background:green"></div><div style="height:500px"></div></div>"#,
            "document.getElementById('s').scrollTop = 100"),
        r#"<div style="width:100px;height:50px;background:green"></div>"#);
    b.same_as("static-opacity-captures-negative-z", "green-100",
        r#"<meta name=fuzzy content="0-2;0-10000"><div style="opacity:0.999;width:100px;height:100px;background:red"><div style="position:absolute;z-index:-1;width:100px;height:100px;background:green"></div></div>"#);
    b.same_as("isolation-captures-negative-z", "green-100",
        r#"<div style="isolation:isolate;width:100px;height:100px;background:red"><div style="position:absolute;z-index:-1;width:100px;height:100px;background:green"></div></div>"#);
    b.same_as("fixed-negative-z-in-positioned-context", "green-100",
        r#"<div style="position:relative;z-index:1;width:100px;height:100px;background:red"><div style="position:fixed;z-index:-1;left:0;top:0;width:100px;height:100px;background:green"></div></div>"#);
}

fn cascade(b: &mut Builder) {
    b.module("css-cascade");
    h(b, "nesting-descendant", r#"<style>.p { color: rgb(255, 0, 0); & .c { color: rgb(0, 128, 0) } }</style>
<div class=p id=p><span class=c id=t></span></div>
<script>test(function () { assert_equals(cs('t', 'color'), 'rgb(0, 128, 0)'); assert_equals(cs('p', 'color'), 'rgb(255, 0, 0)'); }, '& .c');</script>"#);
    h(b, "nesting-compound-and-trailing", r#"<style>.p { &.q { color: rgb(0, 128, 0) } .dark & { color: rgb(0, 0, 255) } }</style>
<div class="p q" id=t></div><div class=dark><div class=p id=u></div></div><div class=p id=v></div>
<script>test(function () { assert_equals(cs('t', 'color'), 'rgb(0, 128, 0)'); assert_equals(cs('u', 'color'), 'rgb(0, 0, 255)'); assert_equals(cs('v', 'color'), 'rgb(0, 0, 0)'); }, '&.q and .dark &');</script>"#);
    h(b, "nesting-double-ampersand", r#"<style>.p { && { color: rgb(0, 128, 0) } } .p { color: rgb(255, 0, 0) }</style><div class=p id=t></div>
<script>test(function () { assert_equals(cs('t', 'color'), 'rgb(0, 128, 0)'); }, '&& doubles the specificity');</script>"#);
    h(b, "nesting-relative-selectors", r#"<style>.a { .b { color: rgb(0, 128, 0) } > .c { color: rgb(0, 0, 255) } }</style>
<div class=a><div><i class=b id=t></i><i class=c id=u></i></div><i class=c id=v></i></div>
<script>test(function () { assert_equals(cs('t', 'color'), 'rgb(0, 128, 0)'); assert_equals(cs('u', 'color'), 'rgb(0, 0, 0)'); assert_equals(cs('v', 'color'), 'rgb(0, 0, 255)'); }, 'implied descendant and child combinators');</script>"#);
    h(b, "nesting-media", r#"<style>#t { @media (min-width: 100px) { color: rgb(0, 128, 0) } @media (max-width: 100px) { background-color: rgb(255, 0, 0) } }</style><div id=t></div>
<script>test(function () { assert_equals(cs('t', 'color'), 'rgb(0, 128, 0)'); assert_equals(cs('t', 'backgroundColor'), 'rgba(0, 0, 0, 0)'); }, 'nested @media');</script>"#);
    h(b, "nesting-supports", r#"<style>#t { @supports (display: grid) { color: rgb(0, 128, 0) } @supports (display: bogus) { background-color: rgb(255, 0, 0) } }</style><div id=t></div>
<script>test(function () { assert_equals(cs('t', 'color'), 'rgb(0, 128, 0)'); assert_equals(cs('t', 'backgroundColor'), 'rgba(0, 0, 0, 0)'); }, 'nested @supports');</script>"#);
    h(b, "nesting-layer", r#"<style>#t { color: rgb(0, 128, 0); @layer a { color: rgb(255, 0, 0); background-color: rgb(0, 0, 255) } }</style><div id=t></div>
<script>test(function () { assert_equals(cs('t', 'color'), 'rgb(0, 128, 0)'); assert_equals(cs('t', 'backgroundColor'), 'rgb(0, 0, 255)'); }, 'nested @layer declarations are layered');</script>"#);
    h(b, "nesting-interleaved-declarations", r#"<style>#t { color: rgb(255, 0, 0); & { color: rgb(0, 0, 255) } color: rgb(0, 128, 0) }</style><div id=t></div>
<script>test(function () { assert_equals(cs('t', 'color'), 'rgb(0, 128, 0)'); }, 'declarations after a nested rule come after it');</script>"#);
    h(b, "custom-property-revert-layer", r#"<style>@layer a { #t { --c: rgb(0, 128, 0) } } @layer b { #t { --c: revert-layer } } #t { color: var(--c) }</style><div id=t></div>
<script>test(function () { assert_equals(cs('t', 'color'), 'rgb(0, 128, 0)'); }, 'revert-layer on a custom property');</script>"#);
    h(b, "media-range-double-sided", r#"<style>@media (400px <= width <= 1000px) { #t { color: rgb(0, 128, 0) } }
@media (800px >= width > 400px) { #u { color: rgb(0, 128, 0) } }
@media (1000px < width <= 2000px) { #v { color: rgb(255, 0, 0) } }</style><div id=t></div><div id=u></div><div id=v></div>
<script>test(function () { assert_equals(cs('t', 'color'), 'rgb(0, 128, 0)'); assert_equals(cs('u', 'color'), 'rgb(0, 128, 0)'); assert_equals(cs('v', 'color'), 'rgb(0, 0, 0)'); }, 'an 800px viewport');</script>"#);
    h(b, "media-range-mixed-directions-invalid", r#"<style>@media (400px < width > 300px) { #t { color: rgb(255, 0, 0) } }
@media (100px = width < 900px) { #t { background-color: rgb(255, 0, 0) } }</style><div id=t></div>
<script>test(function () { assert_equals(cs('t', 'color'), 'rgb(0, 0, 0)'); assert_equals(cs('t', 'backgroundColor'), 'rgba(0, 0, 0, 0)'); }, 'mixed or equal ranges never match');</script>"#);
    h(b, "overflow-clip-computed", r#"<div id=a style="overflow-x:clip"></div><div id=b style="overflow-x:hidden"></div><div id=c style="overflow-x:clip;overflow-y:scroll"></div>
<script>
test(function () { assert_equals(cs('a', 'overflowY'), 'visible'); }, 'visible beside clip stays visible');
test(function () { assert_equals(cs('b', 'overflowY'), 'auto'); assert_equals(cs('c', 'overflowX'), 'clip'); }, 'beside a scroller: visible to auto, clip stays clip');
</script>"#);
}

fn selectors(b: &mut Builder) {
    b.module("css-selectors");
    h(b, "nesting-inside-not", r#"<style>.a { :not(&) > span { color: rgb(0, 128, 0) } }</style>
<div class=a><span id=t></span></div><div class=b><span id=u></span></div>
<script>test(function () { assert_equals(cs('t', 'color'), 'rgb(0, 0, 0)'); assert_equals(cs('u', 'color'), 'rgb(0, 128, 0)'); }, ':not(&)');</script>"#);
    h(b, "nesting-inside-is", r#"<style>.a { :is(&, .x) > i { color: rgb(0, 128, 0) } }</style>
<div class=a><i id=t></i></div><div class=x><i id=u></i></div><div><i id=v></i></div>
<script>test(function () { assert_equals(cs('t', 'color'), 'rgb(0, 128, 0)'); assert_equals(cs('u', 'color'), 'rgb(0, 128, 0)'); assert_equals(cs('v', 'color'), 'rgb(0, 0, 0)'); }, ':is(&, .x)');</script>"#);
    h(b, "nesting-inside-has", r#"<style>.c { :has(> &) { background-color: rgb(0, 128, 0) } }</style>
<div id=t><p class=c></p></div><div id=u><p></p></div>
<script>test(function () { assert_equals(cs('t', 'backgroundColor'), 'rgb(0, 128, 0)'); assert_equals(cs('u', 'backgroundColor'), 'rgba(0, 0, 0, 0)'); }, ':has(> &)');</script>"#);
    h(b, "nesting-list-parent-takes-max-specificity", r#"<style>#a, .b { & span { color: rgb(0, 128, 0) } } .b span.x { color: rgb(255, 0, 0) }</style>
<div class=b><span class=x id=t></span></div>
<script>test(function () { assert_equals(cs('t', 'color'), 'rgb(0, 128, 0)'); }, ':is(#a, .b) span beats .b span.x');</script>"#);
    h(b, "nesting-invalid-rule-dropped", r#"<style>#t { &:bogus-pseudo { color: rgb(255, 0, 0) } & { background-color: rgb(0, 128, 0) } }</style><div id=t></div>
<script>test(function () { assert_equals(cs('t', 'color'), 'rgb(0, 0, 0)'); assert_equals(cs('t', 'backgroundColor'), 'rgb(0, 128, 0)'); }, 'an invalid nested rule is dropped alone');</script>"#);
    h(b, "supports-logical-properties", r#"<script>
test(function () { assert_true(sup('border-inline', '1px solid red')); assert_true(sup('border-block-color', 'red')); assert_true(sup('border-inline-start-width', '2px')); assert_true(sup('overflow-inline', 'clip')); assert_true(sup('overflow-block', 'hidden')); }, 'supported');
test(function () { assert_false(sup('border-inline', '1px solid red 2px')); assert_false(sup('overflow-inline', 'bogus')); }, 'invalid values');
</script>"#);
}

fn values(b: &mut Builder) {
    b.module("css-values");
    h(b, "abs-and-sign", r#"<div id=t style="width:abs(-30px);margin-left:calc(10px * sign(-3));height:calc(20px * sign(5))"></div>
<script>test(function () { assert_equals(cs('t', 'width'), '30px'); assert_equals(cs('t', 'marginLeft'), '-10px'); assert_equals(cs('t', 'height'), '20px'); }, 'abs and sign');</script>"#);
    h(b, "round-strategies", r#"<div id=a style="width:round(13px, 5px)"></div><div id=b style="width:round(up, 11px, 5px)"></div><div id=c style="width:round(down, 14px, 5px)"></div><div id=d style="margin-left:round(to-zero, -14px, 5px)"></div>
<script>test(function () { assert_equals(cs('a', 'width'), '15px'); assert_equals(cs('b', 'width'), '15px'); assert_equals(cs('c', 'width'), '10px'); assert_equals(cs('d', 'marginLeft'), '-10px'); }, 'nearest, up, down, to-zero');</script>"#);
    h(b, "mod-and-rem-signs", r#"<div id=a style="margin-left:mod(-7px, 5px)"></div><div id=b style="margin-left:rem(-7px, 5px)"></div><div id=c style="margin-left:mod(7px, -5px)"></div>
<script>test(function () { assert_equals(cs('a', 'marginLeft'), '3px'); assert_equals(cs('b', 'marginLeft'), '-2px'); assert_equals(cs('c', 'marginLeft'), '-3px'); }, 'mod takes the sign of the divisor, rem of the dividend');</script>"#);
    h(b, "sqrt-pow-hypot", r#"<div id=a style="width:calc(sqrt(16) * 10px)"></div><div id=b style="width:calc(pow(2, 3) * 1px)"></div><div id=c style="width:hypot(30px, 40px)"></div>
<script>test(function () { assert_equals(cs('a', 'width'), '40px'); assert_equals(cs('b', 'width'), '8px'); assert_equals(cs('c', 'width'), '50px'); }, 'sqrt, pow, hypot');</script>"#);
    h(b, "log-and-exp", r#"<div id=a style="width:calc(log(100, 10) * 10px)"></div><div id=b style="width:calc(exp(0) * 7px)"></div><div id=c style="width:calc(log(e) * 5px)"></div>
<script>test(function () { assert_equals(cs('a', 'width'), '20px'); assert_equals(cs('b', 'width'), '7px'); assert_equals(cs('c', 'width'), '5px'); }, 'log and exp');</script>"#);
    h(b, "trig-and-constants", r#"<div id=a style="width:calc(sin(90deg) * 10px)"></div><div id=b style="width:calc(cos(pi) * -10px)"></div><div id=c style="width:calc(sin(30deg) * 20px)"></div><div id=d style="width:calc(cos(0) * 6px)"></div>
<script>test(function () { assert_equals(cs('a', 'width'), '10px'); assert_equals(cs('b', 'width'), '10px'); assert_equals(cs('c', 'width'), '10px'); assert_equals(cs('d', 'width'), '6px'); }, 'sin and cos, pi, unitless radians');</script>"#);
    h(b, "inverse-trig-angles", r#"<div id=a style="color:hsl(calc(asin(1) + 30deg) 100% 50%)"></div><div id=b style="color:hsl(acos(-1) 100% 50%)"></div><div id=c style="color:hsl(calc(atan2(1px, 0px) + 150deg) 100% 50%)"></div><div id=d style="color:hsl(atan(0) 100% 50%)"></div>
<script>test(function () { assert_equals(cs('a', 'color'), 'rgb(0, 255, 0)'); assert_equals(cs('b', 'color'), 'rgb(0, 255, 255)'); assert_equals(cs('c', 'color'), 'rgb(0, 0, 255)'); assert_equals(cs('d', 'color'), 'rgb(255, 0, 0)'); }, 'asin, acos, atan2, atan give angles');</script>"#);
    h(b, "same-unit-division", r#"<div id=a style="width:calc(100px / 25px * 10px)"></div><div id=b style="width:calc(1px * (90deg / 1deg))"></div>
<script>test(function () { assert_equals(cs('a', 'width'), '40px'); assert_equals(cs('b', 'width'), '90px'); }, 'a length over a length is a number');</script>"#);
    b.reftest("calc-angle-in-gradient",
        r#"<meta name=fuzzy content="0-2;0-200"><div style="width:100px;height:100px;background:linear-gradient(calc(45deg + 45deg), green 50%, blue 50%)"></div>"#,
        &rects(&[(0, 0, 50, 100, "green"), (50, 0, 50, 100, "blue")]));
    h(b, "negative-calc-clamped", r#"<div id=t style="padding-left:calc(0px - 4px);width:calc(10px - 30px)"></div>
<script>test(function () { assert_equals(cs('t', 'paddingLeft'), '0px'); assert_equals(cs('t', 'width'), '0px'); }, 'non-negative properties clamp a negative calc()');</script>"#);
    h(b, "integer-calc-rounds", r#"<div id=a style="position:relative;z-index:calc(1.5)"></div><div id=b style="position:relative;z-index:calc(-1.5)"></div><div id=c style="order:calc(2.4)"></div>
<script>test(function () { assert_equals(cs('a', 'zIndex'), '2'); assert_equals(cs('b', 'zIndex'), '-1'); assert_equals(cs('c', 'order'), '2'); }, 'integers round half toward positive infinity');</script>"#);
    h(b, "calc-unit-checked-in-colors", r#"<script>
test(function () { assert_false(sup('color', 'rgb(calc(0px) 0 0)')); assert_false(sup('color', 'rgb(calc(50% + 0px) 0 0)')); assert_false(sup('color', 'hsl(calc(10px) 50% 50%)')); }, 'a length is no colour channel');
test(function () { assert_true(sup('color', 'rgb(calc(255) 0 0)')); assert_true(sup('color', 'rgb(calc(50% + 10%) 0 0)')); assert_true(sup('color', 'hsl(calc(0.5turn) 50% 50%)')); }, 'numbers, percentages and angles are');
</script>"#);
}

/// Four 25x50 stripes on every `<canvas>`: green, blue, lime, navy.
const STRIPES: &str = "<script>var cv = document.getElementsByTagName('canvas'); for (var i = 0; i < cv.length; i++) { var x = cv[i].getContext('2d');
['green', 'blue', 'lime', 'navy'].forEach(function (k, j) { x.fillStyle = k; x.fillRect(j * 25, 0, 25, 50); }); }</script>";

fn fit(b: &mut Builder, name: &str, style: &str, fuzz: &str, reference: &[(i32, i32, i32, i32, &str)]) {
    b.reftest(name, &format!("<meta name=fuzzy content=\"{fuzz}\"><canvas width=100 height=50 style=\"display:block;{style}\"></canvas>{STRIPES}"), &rects(reference));
}

fn sizing(b: &mut Builder) {
    b.module("css-sizing");
    let s4 = |x0: i32, y: i32, w: i32, hh: i32| -> Vec<(i32, i32, i32, i32, &'static str)> {
        ["green", "blue", "lime", "navy"].iter().enumerate().map(|(j, c)| (x0 + j as i32 * w, y, w, hh, *c)).collect()
    };
    fit(b, "object-fit-fill", "width:100px;height:100px;object-fit:fill", "0-2;0-400", &s4(0, 0, 25, 100));
    fit(b, "object-fit-contain", "width:100px;height:100px;object-fit:contain", "0-2;0-400", &s4(0, 25, 25, 50));
    fit(b, "object-fit-cover", "width:100px;height:100px;object-fit:cover", "0-255;0-400", &[(0, 0, 50, 100, "blue"), (50, 0, 50, 100, "lime")]);
    fit(b, "object-fit-none", "width:60px;height:60px;object-fit:none", "0-2;0-200",
        &[(0, 5, 5, 50, "green"), (5, 5, 25, 50, "blue"), (30, 5, 25, 50, "lime"), (55, 5, 5, 50, "navy")]);
    fit(b, "object-fit-scale-down", "width:60px;height:60px;object-fit:scale-down", "0-255;0-400", &s4(0, 15, 15, 30));
    fit(b, "object-position-top-left", "width:100px;height:100px;object-fit:contain;object-position:0% 0%", "0-2;0-400", &s4(0, 0, 25, 50));
    fit(b, "object-position-edge-offsets", "width:60px;height:60px;object-fit:none;object-position:right 10px bottom 5px", "0-2;0-200",
        &[(0, 5, 25, 50, "lime"), (25, 5, 25, 50, "navy")]);
    h(b, "object-fit-and-position-computed", r#"<div id=a></div><div id=b style="object-fit:scale-down;object-position:left 10px"></div>
<script>
test(function () { assert_equals(cs('a', 'objectFit'), 'fill'); assert_equals(cs('a', 'objectPosition'), '50% 50%'); assert_equals(cs('b', 'objectFit'), 'scale-down'); }, 'computed');
test(function () { assert_true(sup('object-position', 'right 10px bottom 5px')); assert_false(sup('object-fit', 'contain cover')); assert_false(sup('object-position', 'left right')); assert_false(sup('object-position', '1px 2px 3px')); }, 'grammar');
</script>"#);
    b.layout("aspect-ratio-column-flex-item",
        r#"<div style="display:flex;flex-direction:column;width:200px;align-items:flex-start"><div class=test style="width:100px;aspect-ratio:2/1" data-expected-width=100 data-expected-height=50></div></div>"#);
    b.layout("aspect-ratio-fit-content-transfers-max-height",
        r#"<div style="float:left"><div class=test style="float:left;aspect-ratio:2/1;min-height:30px;max-height:40px" data-expected-width=60 data-expected-height=30></div></div>"#);
}

fn grid(b: &mut Builder) {
    b.module("css-grid");
    b.layout("replaced-item-normal-keeps-natural-size",
        r#"<div style="display:grid;width:500px;height:552px"><canvas class=test data-expected-width=300 data-expected-height=150></canvas></div>"#);
    b.layout("replaced-item-explicit-stretch",
        r#"<div style="display:grid;width:500px;height:552px;justify-items:stretch;align-items:stretch"><canvas class=test data-expected-width=500 data-expected-height=552></canvas></div>"#);
    h(b, "alignment-defaults-are-normal", r#"<div id=g style="display:grid"><div id=i></div></div>
<script>test(function () { assert_equals(cs('g', 'alignItems'), 'normal'); assert_equals(cs('g', 'justifyItems'), 'normal'); assert_equals(cs('i', 'alignSelf'), 'auto'); assert_equals(cs('i', 'justifySelf'), 'auto'); }, 'initial values');</script>"#);
    let tracks = |b: &mut Builder, name: &str, grid: &str, items: &str, prop: &str, want: &str| {
        h(b, name, &format!(r#"<div id=g style="display:grid;{grid}">{items}</div>
<script>test(function () {{ assert_equals(cs('g', '{prop}'), '{want}'); }}, 'used track sizes');</script>"#));
    };
    tracks(b, "used-tracks-auto-and-min-content", "width:300px;grid-template-columns:auto min-content",
        r#"<div style="width:50px"></div><div style="font:10px/1 Ahem">XX XXX</div>"#, "gridTemplateColumns", "270px 30px");
    tracks(b, "used-tracks-auto-fit-collapses-empty", "width:400px;grid-template-columns:repeat(auto-fit, 100px)",
        "<div></div><div></div>", "gridTemplateColumns", "100px 100px 0px 0px");
    tracks(b, "used-tracks-fixed-before-auto-fill", "width:200px;grid-template-columns:30px repeat(auto-fill, 50px)",
        "<div></div>", "gridTemplateColumns", "30px 50px 50px 50px");
    tracks(b, "used-tracks-repeat-before-auto-fill", "width:230px;grid-template-columns:repeat(2, 50px) repeat(auto-fill, 50px)",
        "<div></div>", "gridTemplateColumns", "50px 50px 50px 50px");
    tracks(b, "used-tracks-auto-rows", "grid-template-rows:auto auto",
        r#"<div style="height:40px"></div><div style="height:60px"></div>"#, "gridTemplateRows", "40px 60px");
    b.layout("auto-flow-column-fills-explicit-rows",
        r#"<div class=test style="display:grid;grid-template-rows:20px 20px;grid-auto-flow:column;grid-auto-columns:30px"><div></div><div></div><div data-offset-x=30 data-offset-y=0 data-expected-width=30 data-expected-height=20></div></div>"#);
    b.layout("aspect-ratio-grid-item",
        r#"<div style="display:grid;grid-template-columns:100px"><div class=test style="aspect-ratio:2/1" data-expected-width=100 data-expected-height=50></div></div>"#);
}

fn flexbox(b: &mut Builder) {
    b.module("css-flexbox");
    b.layout("column-item-aspect-ratio-from-width",
        r#"<div style="display:flex;flex-direction:column;width:200px"><div class=test style="width:100px;aspect-ratio:4/1" data-expected-height=25></div></div>"#);
    b.layout("align-items-normal-stretches",
        r#"<div style="display:flex;height:100px;align-items:normal"><div class=test style="width:10px" data-expected-height=100></div></div>"#);
    h(b, "align-self-normal-vs-stretch", r#"<div style="display:flex;flex-direction:column;width:120px"><div id=a style="align-self:normal;height:5px"></div><div id=b style="align-self:stretch;height:5px"></div></div>
<script>test(function () { assert_equals(cs('a', 'alignSelf'), 'normal'); assert_equals(cs('b', 'alignSelf'), 'stretch'); assert_equals(document.getElementById('a').offsetWidth, 120); assert_equals(document.getElementById('b').offsetWidth, 120); }, 'both stretch, each keeps its keyword');</script>"#);
    b.reftest("min-width-zero-item-ellipsis",
        r#"<div style="display:flex;width:45px"><div style="min-width:0;font:10px/10px Ahem;color:green;overflow:hidden;white-space:nowrap;text-overflow:ellipsis">XXXXXXXX</div></div>"#,
        r#"<div style="width:40px;height:10px;background:green"></div>"#);
    b.same_as("isolated-container-captures-negative-z", "green-100",
        r#"<div style="display:flex;isolation:isolate;width:100px;height:100px;background:red"><div style="position:absolute;z-index:-1;width:100px;height:100px;background:green"></div></div>"#);
    b.layout("calc-and-max-flex-basis",
        r#"<div style="display:flex;width:200px"><div class=test style="flex:0 0 calc(50% - 10px);height:5px" data-expected-width=90></div><div class=test style="flex:0 0 max(30px, 10%);height:5px" data-expected-width=30></div></div>"#);
}

fn display(b: &mut Builder) {
    b.module("css-display");
    b.layout("outline-shifts-nothing",
        r#"<div style="display:flex"><div style="width:30px;height:10px;outline:8px solid blue"></div><div class=test style="width:30px;height:10px" data-offset-x=30 data-offset-y=0></div></div>"#);
    b.same_as("contents-cannot-isolate", "green-100",
        r#"<div style="width:100px;height:100px;background:green"><div style="display:contents;isolation:isolate"><div style="position:absolute;z-index:-1;left:0;top:0;width:100px;height:100px;background:red"></div></div></div>"#);
    b.layout("flow-root-with-overflow-x-clip-contains-floats",
        r#"<div class=test style="display:flow-root;overflow-x:clip" data-expected-height=50><div style="float:left;width:10px;height:50px"></div></div>"#);
    h(b, "inline-grid-used-tracks", r#"<div id=g style="display:inline-grid;grid-template-columns:auto auto"><div style="width:30px"></div><div style="width:20px"></div></div>
<script>test(function () { assert_equals(cs('g', 'gridTemplateColumns'), '30px 20px'); }, 'inline-grid reports used tracks');</script>"#);
}

fn backgrounds(b: &mut Builder) {
    b.module("css-backgrounds");
    let bg = |b: &mut Builder, name: &str, style: &str, reference: &[(i32, i32, i32, i32, &str)]| {
        b.reftest(name, &format!("<meta name=fuzzy content=\"0-2;0-400\"><div style=\"width:100px;height:100px;{style}\"></div>"), &rects(reference));
    };
    bg(b, "layers-paint-back-to-front", "background:linear-gradient(green, green) 0 0 / 50px 100px no-repeat, linear-gradient(blue, blue)",
        &[(0, 0, 50, 100, "green"), (50, 0, 50, 100, "blue")]);
    bg(b, "repeating-gradient-stripes", "background:repeating-linear-gradient(90deg, green 0 25px, blue 25px 50px)",
        &[(0, 0, 25, 100, "green"), (25, 0, 25, 100, "blue"), (50, 0, 25, 100, "green"), (75, 0, 25, 100, "blue")]);
    bg(b, "gradient-length-stops", "background:linear-gradient(90deg, green 30px, blue 30px)", &[(0, 0, 30, 100, "green"), (30, 0, 70, 100, "blue")]);
    bg(b, "gradient-double-position-stops", "background:linear-gradient(to right, green 0% 50%, blue 50% 100%)",
        &[(0, 0, 50, 100, "green"), (50, 0, 50, 100, "blue")]);
    bg(b, "gradient-hint-at-the-ends", "background:linear-gradient(90deg, blue, 0%, green) 0 0 / 100% 50% no-repeat, linear-gradient(90deg, green, 100%, blue) 0 50px / 100% 50% no-repeat",
        &[(0, 0, 100, 100, "green")]);
    bg(b, "size-in-pixels-no-repeat", "background:linear-gradient(green, green) no-repeat;background-size:50px 50px", &[(0, 0, 50, 50, "green")]);
    bg(b, "size-percent-position-right-top", "background:linear-gradient(green, green) right top / 50% 100% no-repeat", &[(50, 0, 50, 100, "green")]);
    b.same_as("cover-and-contain-fill-the-area", "green-100",
        r#"<div style="width:100px;height:50px;background:linear-gradient(green, green) no-repeat;background-size:cover"></div><div style="width:100px;height:50px;background:linear-gradient(green, green) no-repeat;background-size:contain"></div>"#);
    bg(b, "repeat-x-tiles", "background:linear-gradient(90deg, green 50%, transparent 50%) 0 0 / 50px 50px repeat-x",
        &[(0, 0, 25, 50, "green"), (50, 0, 25, 50, "green")]);
    bg(b, "repeat-y-tiles", "background:linear-gradient(green 50%, transparent 50%) 0 0 / 50px 50px repeat-y",
        &[(0, 0, 50, 25, "green"), (0, 50, 50, 25, "green")]);
    b.reftest("origin-content-box",
        r#"<div style="width:60px;height:60px;padding:20px;background:linear-gradient(green, green) no-repeat;background-origin:content-box;background-size:100% 100%"></div>"#,
        &rects(&[(20, 20, 60, 60, "green")]));
    bg(b, "position-edge-offsets", "background:linear-gradient(green, green) no-repeat;background-size:30px 30px;background-position:right 10px bottom 20px",
        &[(60, 50, 30, 30, "green")]);
    h(b, "shorthand-position-size-origin-clip", r#"<div id=t style="background:linear-gradient(green, green) right 10px top / 20px 30px no-repeat content-box padding-box rgb(255, 0, 0)"></div><div id=u style="background:linear-gradient(green, green), none"></div>
<script>
test(function () { assert_equals(cs('t', 'backgroundPosition'), 'calc(100% - 10px) 0%'); assert_equals(cs('t', 'backgroundSize'), '20px 30px'); assert_equals(cs('t', 'backgroundRepeat'), 'no-repeat'); }, 'position, size, repeat');
test(function () { assert_equals(cs('t', 'backgroundOrigin'), 'content-box'); assert_equals(cs('t', 'backgroundClip'), 'padding-box'); assert_equals(cs('t', 'backgroundColor'), 'rgb(255, 0, 0)'); }, 'origin, clip, colour');
test(function () { assert_equals(cs('u', 'backgroundSize'), 'auto, auto'); assert_equals(cs('u', 'backgroundOrigin'), 'padding-box, padding-box'); }, 'one value per layer');
</script>"#);
    b.reftest("outline-with-offset",
        r#"<div style="margin:15px;width:70px;height:70px;outline:10px solid green;outline-offset:5px"></div>"#,
        &rects(&[(0, 0, 100, 10, "green"), (0, 90, 100, 10, "green"), (0, 10, 10, 80, "green"), (90, 10, 10, 80, "green")]));
}

fn color(b: &mut Builder) {
    b.module("css-color");
    let sw = |b: &mut Builder, name: &str, test: &[&str], reference: &[&str]| {
        b.reftest(name, &swatches(test), &swatches(reference));
    };
    sw(b, "oklab", &["oklab(0.5 -0.1 0.1)", "oklab(0.7 0.05 -0.05)", "oklab(60% 25% 25%)"], &["rgb(60, 116, 10)", "rgb(175, 145, 189)", "rgb(195, 96, 46)"]);
    sw(b, "oklch", &["oklch(0.6 0.15 150)", "oklch(0.7 0.1 250deg)", "oklch(0.6 0.1 60)"], &["rgb(37, 152, 77)", "rgb(109, 163, 218)", "rgb(172, 113, 62)"]);
    sw(b, "lab-d50", &["lab(50 -40 30)", "lab(70 20 -30)"], &["rgb(44, 136, 64)", "rgb(187, 160, 226)"]);
    sw(b, "lch-d50", &["lch(50 50 140)", "lch(60 40 300)"], &["rgb(53, 135, 60)", "rgb(156, 134, 206)"]);
    sw(b, "color-srgb", &["color(srgb 0 0.5 0)", "color(srgb 100% 0% 50% / 0.5)"], &["rgb(0, 128, 0)", "rgba(255, 0, 128, 0.5)"]);
    sw(b, "color-srgb-linear", &["color(srgb-linear 0 0.2 0)", "color(srgb-linear 1 1 1)"], &["rgb(0, 124, 0)", "white"]);
    sw(b, "color-display-p3", &["color(display-p3 0.2 0.6 0.3)", "color(display-p3 1 1 1)"], &["rgb(0, 156, 66)", "white"]);
    sw(b, "color-xyz", &["color(xyz-d65 0.2 0.3 0.1)", "color(xyz 0.2 0.3 0.1)", "color(xyz-d50 0.2 0.3 0.1)"], &["rgb(104, 164, 67)", "rgb(104, 164, 67)", "rgb(86, 166, 83)"]);
    sw(b, "color-mix-srgb-weights", &["color-mix(in srgb, rgb(100, 0, 0), rgb(0, 0, 200))", "color-mix(in srgb, black 25%, rgb(200, 200, 200))",
        "color-mix(in srgb, rgb(0, 128, 0) 30%, rgb(0, 128, 0) 20%)", "color-mix(in srgb, rgb(0, 0, 200) 75%, black 75%)"],
        &["rgb(50, 0, 100)", "rgb(150, 150, 150)", "rgba(0, 128, 0, 0.5)", "rgb(0, 0, 100)"]);
    sw(b, "color-mix-oklch-hue-methods", &["color-mix(in oklch, oklch(0.6 0.1 30), oklch(0.6 0.1 90))", "color-mix(in oklch longer hue, oklch(0.6 0.1 30), oklch(0.6 0.1 90))",
        "color-mix(in oklch increasing hue, oklch(0.6 0.1 30), oklch(0.6 0.1 90))", "color-mix(in oklch decreasing hue, oklch(0.6 0.1 30), oklch(0.6 0.1 90))"],
        &["rgb(172, 113, 62)", "rgb(65, 136, 182)", "rgb(172, 113, 62)", "rgb(65, 136, 182)"]);
    sw(b, "color-mix-with-transparent", &["color-mix(in oklab, rgb(0, 128, 0) 50%, transparent)", "color-mix(in srgb, transparent, blue)"], &["rgba(0, 128, 0, 0.5)", "rgba(0, 0, 255, 0.5)"]);
    b.same_as("color-mix-in-gradient", "green-100",
        r#"<meta name=fuzzy content="0-2;0-10000"><div style="width:100px;height:100px;background:linear-gradient(color-mix(in srgb, green, green), color-mix(in oklab, green 50%, green))"></div>"#);
    b.same_as("light-dark-picks-light", "green-100",
        r#"<div style="width:100px;height:100px;background:light-dark(green, red)"></div>"#);
    h(b, "color-4-5-grammar", r#"<script>
test(function () { ['oklch(0.5 0.1 30deg)', 'lab(50 0 0 / 50%)', 'color(display-p3 1 0 0)', 'color-mix(in srgb, red, blue)', 'color-mix(in srgb, red 0%, blue 0%)', 'color-mix(in oklch longer hue, red, blue)', 'light-dark(red, blue)'].forEach(function (v) { assert_true(sup('color', v), v); }); }, 'valid');
test(function () { ['color-mix(in bogus, red, blue)', 'color-mix(in srgb, red -10%, blue)', 'color-mix(in srgb longer hue, red, blue)', 'color(bogus 0 0 0)', 'light-dark(red)', 'oklab(0.5 0.1)'].forEach(function (v) { assert_false(sup('color', v), v); }); }, 'invalid');
</script>"#);
}

fn position(b: &mut Builder) {
    b.module("css-position");
    let wide = |inner: &str| format!(r#"<meta name=fuzzy content="0-2;0-20000">{inner}"#);
    b.same_as("opacity-without-position-captures-negative-z", "green-200x100",
        &wide(r#"<div style="opacity:0.999;width:200px;height:100px;background:red"><div style="position:absolute;z-index:-1;top:0;width:200px;height:100px;background:green"></div></div>"#));
    b.same_as("isolate-captures-negative-z-from-above", "green-200x100",
        r#"<div style="position:relative"><div style="isolation:isolate;width:200px;height:100px;background:red"><div style="position:absolute;z-index:-1;left:0;top:0;width:200px;height:100px;background:green"></div></div></div>"#);
    b.same_as("fixed-negative-z-stays-in-its-context", "green-200x100",
        r#"<div style="position:relative;z-index:1;width:200px;height:100px;background:red"><div style="position:fixed;z-index:-1;left:0;top:0;width:200px;height:100px;background:green"></div></div><div style="position:relative;z-index:0;width:200px;height:100px;margin-top:-100px;background:red"></div>"#);
    b.reftest("sticky-through-clip-ancestor",
        &scrolled(r#"<div style="overflow-x:clip"><div style="height:150px"></div><div style="position:sticky;top:0;height:30px;background:green"></div><div style="height:500px"></div></div>"#,
            "document.getElementById('s').scrollTop = 200"),
        r#"<div style="width:100px;height:30px;background:green"></div>"#);
    b.reftest("sticky-bottom",
        r#"<div style="width:100px;height:100px;overflow:hidden"><div style="height:200px"></div><div style="position:sticky;bottom:0;height:50px;background:green"></div></div>"#,
        &rects(&[(0, 50, 100, 50, "green")]));
    b.reftest("sticky-left-horizontal-scroll",
        &scrolled(r#"<div style="width:1000px;height:100px"><div style="position:sticky;left:0;width:40px;height:100px;background:green"></div></div>"#,
            "document.getElementById('s').scrollLeft = 300"),
        r#"<div style="width:40px;height:100px;background:green"></div>"#);
    b.same_as("flex-item-z-index-captures-negative-z", "green-100",
        r#"<div style="display:flex"><div style="z-index:1;width:100px;height:100px;background:red"><div style="position:absolute;z-index:-1;width:100px;height:100px;background:green"></div></div></div>"#);
    h(b, "isolation-computed-and-supports", r#"<div id=a></div><div id=b style="isolation:isolate"></div>
<script>
test(function () { assert_equals(cs('a', 'isolation'), 'auto'); assert_equals(cs('b', 'isolation'), 'isolate'); }, 'computed');
test(function () { assert_true(sup('isolation', 'isolate')); assert_false(sup('isolation', 'none')); assert_false(sup('isolation', 'isolate auto')); }, 'grammar');
</script>"#);
}

fn transforms(b: &mut Builder) {
    b.module("css-transforms");
    b.reftest("rotate-calc-angle",
        r#"<meta name=fuzzy content="0-2;0-400"><div style="margin:50px;width:100px;height:50px;background:green;transform:rotate(calc(45deg * 2))"></div>"#,
        &rects(&[(75, 25, 50, 100, "green")]));
    b.reftest("translate-calc-mixed",
        r#"<div style="width:100px;height:100px;background:green;transform:translate(calc(10% + 20px), calc(50% - 10px))"></div>"#,
        &rects(&[(30, 40, 100, 100, "green")]));
    b.reftest("scale-calc-ratio",
        r#"<meta name=fuzzy content="0-2;0-400"><div style="width:200px;height:200px;background:green;transform:scale(calc(1 / 2))"></div>"#,
        &rects(&[(50, 50, 100, 100, "green")]));
    b.reftest("skew-calc-angle",
        r#"<div style="margin:50px;width:100px;height:100px;background:green;transform:skewX(calc(90deg / 2))"></div>"#,
        r#"<div style="margin:50px;width:100px;height:100px;background:green;transform:skewX(45deg)"></div>"#);
}

fn tables(b: &mut Builder) {
    b.module("css-tables");
    let table = |cells: [&str; 2], outer: &str| format!(
        "<table style=\"border-collapse:collapse;{outer}\"><tr><td style=\"padding:0;width:40px;height:40px;background:lime;{}\"></td><td style=\"padding:0;width:40px;height:40px;background:lime;{}\"></td></tr></table>",
        cells[0], cells[1]);
    b.reftest("collapse-wider-border-wins",
        &table(["border-right:20px solid green", "border-left:4px solid red"], ""),
        &table(["border-right:20px solid green", ""], ""));
    b.reftest("collapse-hidden-suppresses-neighbour",
        &table(["border-right:10px hidden", "border-left:10px solid red"], ""),
        &table(["", ""], ""));
    b.reftest("collapse-style-then-cell-order",
        &format!("{}{}", table(["border-right:6px solid red", "border-left:6px double green"], ""), table(["border-right:6px solid green", "border-left:6px solid red"], "")),
        &format!("{}{}", table(["border-right:6px double green", ""], ""), table(["border-right:6px solid green", ""], "")));
    b.reftest("collapse-outer-table-border-wins",
        &table(["border:2px solid red;border-right:none", "border:2px solid red;border-left:none"], "border:10px solid green"),
        &table(["", ""], "border:10px solid green"));
}
