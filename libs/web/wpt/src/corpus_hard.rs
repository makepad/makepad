#![forbid(unsafe_code)]
//! The built-in corpus, part three: harder cases across every module.
//! Cascade layers, `revert`, `:has()`, strict value grammars, intrinsic
//! sizes and `aspect-ratio`, grid areas and named lines, flexbox edge cases,
//! blockification, `background-clip`, stacking and the CSS 2 corners
//! (overconstrained margins, clearance, self-collapsing blocks).
//!
//! As in parts one and two, every expectation is what the specifications
//! (and so the major engines) give, whether this engine does it or not.
use crate::corpus_core::Builder;

pub(crate) fn add(b: &mut Builder) {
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
    transforms_and_tables(b);
    css2(b);
}

/// `cs(id, prop)` reads a computed value; `sup(prop, value)` is `CSS.supports`.
const JS: &str = "<script>function cs(id, p) { return getComputedStyle(document.getElementById(id))[p]; }
function sup(p, v) { return CSS.supports(p, v); }</script>\n";

fn harness(b: &mut Builder, name: &str, body: &str) {
    b.harness(name, &format!("{JS}{body}"));
}

/// A reftest page that runs `js` in an animation frame, then lets the
/// snapshot happen a frame later.
fn after_frame(js: &str) -> String {
    format!("<script>document.documentElement.className = 'reftest-wait';
requestAnimationFrame(function () {{ {js}; requestAnimationFrame(function () {{ document.documentElement.className = ''; }}); }});</script>")
}

fn cascade(b: &mut Builder) {
    b.module("css-cascade");
    harness(b, "layer-nested-and-dotted", r#"<style>
@layer base { @layer inner { #t { color: rgb(255, 0, 0) } } #t { color: rgb(0, 128, 0) } }
@layer x.one { #u { color: rgb(255, 0, 0) } }
@layer x.two { #u { color: rgb(0, 128, 0) } }
@layer x.one { #u { color: rgb(0, 0, 255) } }
</style><div id=t></div><div id=u></div>
<script>
test(function () { assert_equals(cs('t', 'color'), 'rgb(0, 128, 0)'); }, 'a layer beats its sub-layers');
test(function () { assert_equals(cs('u', 'color'), 'rgb(0, 128, 0)'); }, 'x.one keeps its first place when reopened');
</script>"#);
    harness(b, "unlayered-beats-layered", r#"<style>
@layer a { div#t.c { color: rgb(255, 0, 0) } }
#t { color: rgb(0, 128, 0) }
</style><div id=t class=c></div>
<script>test(function () { assert_equals(cs('t', 'color'), 'rgb(0, 128, 0)'); }, 'unlayered rules win whatever the specificity');</script>"#);
    harness(b, "important-reverses-layers", r#"<style>
@layer a, b;
@layer a { #t { color: rgb(0, 128, 0) !important } #u { color: rgb(255, 0, 0) } }
@layer b { #t { color: rgb(255, 0, 0) !important } }
#t { color: rgb(0, 0, 255) !important }
#u { color: rgb(0, 128, 0) }
</style><div id=t></div><div id=u></div>
<script>
test(function () { assert_equals(cs('t', 'color'), 'rgb(0, 128, 0)'); }, 'the first layer wins among important declarations');
test(function () { assert_equals(cs('u', 'color'), 'rgb(0, 128, 0)'); }, 'unlayered wins among normal declarations');
</script>"#);
    harness(b, "anonymous-layers", r#"<style>
#u { color: rgb(0, 128, 0) }
@layer { #t { color: rgb(255, 0, 0) } #u { color: rgb(255, 0, 0) } }
@layer { #t { color: rgb(0, 128, 0) } }
</style><div id=t></div><div id=u></div>
<script>
test(function () { assert_equals(cs('t', 'color'), 'rgb(0, 128, 0)'); }, 'a later anonymous layer wins');
test(function () { assert_equals(cs('u', 'color'), 'rgb(0, 128, 0)'); }, 'anonymous layers lose to unlayered rules');
</script>"#);
    harness(b, "layer-statement-fixes-order", r#"<style>
@layer b, a;
@layer a { #t { color: rgb(0, 128, 0) } }
@layer b { #t { color: rgb(255, 0, 0) } }
@layer a;
</style><div id=t></div>
<script>test(function () { assert_equals(cs('t', 'color'), 'rgb(0, 128, 0)'); }, 'the statement order holds');</script>"#);
    harness(b, "revert-layer", r#"<style>
@layer base { #t { color: rgb(0, 128, 0) } }
@layer top { #t { color: rgb(255, 0, 0); color: revert-layer } #u { margin-left: 10px; margin-left: revert-layer } }
</style><div id=t></div><div id=u></div>
<script>
test(function () { assert_equals(cs('t', 'color'), 'rgb(0, 128, 0)'); }, 'rolls back to the previous layer');
test(function () { assert_equals(cs('u', 'marginLeft'), '0px'); }, 'rolls back to the user agent');
</script>"#);
    harness(b, "revert-to-user-agent", r#"<style>
#t { display: inline; display: revert }
#u { margin-top: 0; margin-top: revert }
#p { color: rgb(0, 128, 0) } #v { color: rgb(255, 0, 0) !important; color: revert !important }
</style><div id=t></div><p id=u></p><div id=p><span id=v></span></div>
<script>
test(function () { assert_equals(cs('t', 'display'), 'block'); }, 'a div reverts to block');
test(function () { assert_equals(cs('u', 'marginTop'), '16px'); }, 'a p reverts to its 1em margin');
test(function () { assert_equals(cs('v', 'color'), 'rgb(0, 128, 0)'); }, 'no UA value: inherits');
</script>"#);
    harness(b, "all-shorthand", r#"<style>
#p { color: rgb(0, 128, 0) }
#t { all: initial } #u { color: red; display: block; all: unset } #v { display: inline; all: revert }
</style><div id=p><div id=t></div><div id=u></div><div id=v></div></div>
<script>
test(function () { assert_equals(cs('t', 'display'), 'inline'); assert_equals(cs('t', 'color'), 'rgb(0, 0, 0)'); }, 'all: initial');
test(function () { assert_equals(cs('u', 'display'), 'inline'); assert_equals(cs('u', 'color'), 'rgb(0, 128, 0)'); }, 'all: unset');
test(function () { assert_equals(cs('v', 'display'), 'block'); }, 'all: revert');
test(function () { assert_false(sup('all', 'red')); assert_true(sup('all', 'inherit')); }, 'only CSS-wide keywords');
</script>"#);
    harness(b, "var-invalid-at-computed-time", r#"<style>
#p { color: rgb(0, 128, 0) }
#t { --c: 10px; color: blue; color: var(--c); display: block; display: var(--c); margin-left: 5px; margin-left: var(--missing) }
#u { --k: red; margin-top: 30px; margin-top: var(--k) }
</style><div id=p><div id=t></div><div id=u></div></div>
<script>
test(function () { assert_equals(cs('t', 'color'), 'rgb(0, 128, 0)'); }, 'an inherited property inherits');
test(function () { assert_equals(cs('t', 'display'), 'inline'); }, 'a non-inherited property takes its initial value');
test(function () { assert_equals(cs('t', 'marginLeft'), '0px'); }, 'an undefined variable');
test(function () { assert_equals(cs('u', 'marginTop'), '0px'); }, 'the earlier declaration is not used');
</script>"#);
    harness(b, "custom-property-initial", r#"<style>
#p { --y: 40px }
#t { --x: initial; --y: inherit; height: 10px; width: var(--x, 30px) }
#u { --y: initial; width: var(--y, 20px); height: 10px }
</style><div id=p><div id=t></div><div id=u></div></div>
<script>
test(function () { assert_equals(document.getElementById('t').offsetWidth, 30); }, 'initial is the guaranteed-invalid value');
test(function () { assert_equals(getComputedStyle(document.getElementById('t')).getPropertyValue('--x'), ''); assert_equals(getComputedStyle(document.getElementById('t')).getPropertyValue('--y').trim(), '40px'); }, 'inherit takes the parent value');
test(function () { assert_equals(document.getElementById('u').offsetWidth, 20); }, 'the fallback is used');
</script>"#);
    harness(b, "supports-validates-values", r#"<style>
@supports (width: -10px) { #t { color: rgb(255, 0, 0) } }
@supports (display: block flow) and (z-index: 2) { #u { color: rgb(0, 128, 0) } }
@supports (z-index: 1.5) or (cursor: nope) { #v { color: rgb(255, 0, 0) } }
</style><div id=t></div><div id=u></div><div id=v></div>
<script>
test(function () { assert_equals(cs('t', 'color'), 'rgb(0, 0, 0)'); assert_equals(cs('v', 'color'), 'rgb(0, 0, 0)'); }, 'invalid values are unsupported');
test(function () { assert_equals(cs('u', 'color'), 'rgb(0, 128, 0)'); }, 'valid values are supported');
</script>"#);
    harness(b, "invalid-shorthand-is-atomic", r#"<style>
#t { margin: 5px; margin: 10px bogus }
#u { flex: 2; flex: 1 2 3 }
#v { background-color: rgb(0, 128, 0); background: red, none }
</style><div id=t></div><div id=u></div><div id=v></div>
<script>
test(function () { assert_equals(cs('t', 'marginTop'), '5px'); assert_equals(cs('t', 'marginRight'), '5px'); }, 'margin');
test(function () { assert_equals(cs('u', 'flexGrow'), '2'); }, 'flex');
test(function () { assert_equals(cs('v', 'backgroundColor'), 'rgb(0, 128, 0)'); }, 'background');
</script>"#);
}

fn selectors(b: &mut Builder) {
    b.module("css-selectors");
    harness(b, "has-descendant", r#"<style>.p:has(.x) { color: rgb(0, 128, 0) }</style>
<div class=p id=a><span><b class=x></b></span></div><div class=p id=b><span></span></div>
<script>
test(function () { assert_equals(cs('a', 'color'), 'rgb(0, 128, 0)'); }, 'a deep descendant');
test(function () { assert_equals(cs('b', 'color'), 'rgb(0, 0, 0)'); }, 'no match');
</script>"#);
    harness(b, "has-child-only", r#"<style>.p:has(> .x) { color: rgb(0, 128, 0) }</style>
<div class=p id=a><b class=x></b></div><div class=p id=b><span><b class=x></b></span></div>
<script>
test(function () { assert_equals(cs('a', 'color'), 'rgb(0, 128, 0)'); }, 'a child');
test(function () { assert_equals(cs('b', 'color'), 'rgb(0, 0, 0)'); }, 'a grandchild is no child');
</script>"#);
    harness(b, "has-sibling-combinators", r#"<style>.a:has(+ .b) { color: rgb(0, 128, 0) } .c:has(~ .d) { color: rgb(0, 0, 255) }</style>
<div><i class=a id=a1></i><i class=b></i><i class=a id=a2></i><i></i><i class=b></i></div>
<div><i class=c id=c1></i><i></i><i class=d></i><i class=c id=c2></i></div>
<script>
test(function () { assert_equals(cs('a1', 'color'), 'rgb(0, 128, 0)'); assert_equals(cs('a2', 'color'), 'rgb(0, 0, 0)'); }, 'next sibling');
test(function () { assert_equals(cs('c1', 'color'), 'rgb(0, 0, 255)'); assert_equals(cs('c2', 'color'), 'rgb(0, 0, 0)'); }, 'subsequent sibling');
</script>"#);
    harness(b, "has-chained-combinators", r#"<style>.p:has(> .x .y) { color: rgb(0, 128, 0) } .q:has(.x + .y) { color: rgb(0, 0, 255) }</style>
<div class=p id=a><div class=x><i><b class=y></b></i></div></div><div class=p id=b><div><div class=x></div><b class=y></b></div></div>
<div class=q id=c><span><i class=x></i><i class=y></i></span></div>
<script>
test(function () { assert_equals(cs('a', 'color'), 'rgb(0, 128, 0)'); assert_equals(cs('b', 'color'), 'rgb(0, 0, 0)'); }, 'child then descendant');
test(function () { assert_equals(cs('c', 'color'), 'rgb(0, 0, 255)'); }, 'a sibling pair below');
</script>"#);
    harness(b, "has-specificity", r#"<style>div:has(#i, .k) { color: rgb(0, 128, 0) } div.a.b.c { color: rgb(255, 0, 0) }</style>
<div class="a b c" id=t><span id=i></span></div>
<script>test(function () { assert_equals(cs('t', 'color'), 'rgb(0, 128, 0)'); }, 'the most specific argument counts');</script>"#);
    harness(b, "has-unforgiving-and-not-nested", r#"<style>.p:has(a, :bogus) { color: rgb(255, 0, 0) }</style><div class=p id=t><a></a></div>
<script>
test(function () { assert_equals(cs('t', 'color'), 'rgb(0, 0, 0)'); }, 'an invalid argument drops the rule');
test(function () {
  assert_false(CSS.supports('selector(:has(:has(a)))')); assert_false(CSS.supports('selector(:has(::before))'));
  assert_false(CSS.supports('selector(:has())')); assert_true(CSS.supports('selector(:has(> a, + b, ~ c))'));
}, 'grammar');
</script>"#);
    harness(b, "hash-digit-is-no-id", r#"<style>#123 { color: rgb(255, 0, 0) } #a1 { color: rgb(0, 128, 0) }</style><div id=123></div><div id=a1></div>
<script>
test(function () { assert_false(CSS.supports('selector(#123)')); assert_true(CSS.supports('selector(#a1)')); }, 'supports');
test(function () { assert_equals(cs('123', 'color'), 'rgb(0, 0, 0)'); assert_equals(cs('a1', 'color'), 'rgb(0, 128, 0)'); }, 'matching');
</script>"#);
    harness(b, "pseudo-elements-in-logical-combinations", r#"<style>:is(::before, #t) { color: rgb(0, 128, 0) } :not(::before), #u { color: rgb(255, 0, 0) }</style>
<div id=t></div><div id=u></div>
<script>
test(function () { assert_false(CSS.supports('selector(:not(::before))')); assert_false(CSS.supports('selector(:nth-child(2 of ::after))')); }, 'unforgiving lists reject them');
test(function () { assert_equals(cs('t', 'color'), 'rgb(0, 128, 0)'); assert_equals(cs('u', 'color'), 'rgb(0, 0, 0)'); }, 'forgiving lists drop them');
</script>"#);
    harness(b, "an-plus-b-tokens", r#"<style>li:nth-child(-n+2) { color: rgb(0, 128, 0) }</style><ul><li id=a></li><li id=b></li><li id=c></li></ul>
<script>
test(function () {
  ['2n+1', '2n + 1', '2n- 1', '-n+3', '+n', 'odd', ' even ', '3'].forEach(function (s) { assert_true(CSS.supports('selector(:nth-child(' + s + '))'), s); });
}, 'valid');
test(function () {
  ['2 n + 1', '- n', '2n + -1', '2n of', '1.5n', 'n3'].forEach(function (s) { assert_false(CSS.supports('selector(:nth-child(' + s + '))'), s); });
}, 'invalid');
test(function () { assert_equals(cs('b', 'color'), 'rgb(0, 128, 0)'); assert_equals(cs('c', 'color'), 'rgb(0, 0, 0)'); }, 'matching');
</script>"#);
    harness(b, "html-attribute-case", r#"<style>
[type="TEXT"] { color: rgb(0, 128, 0) } [type="TEXT" s] { background-color: rgb(255, 0, 0) }
[data-x="ABC"] { color: rgb(255, 0, 0) } [data-x="ABC" i] { background-color: rgb(0, 128, 0) }
</style><input id=t type=text><input id=r><div id=u data-x=abc></div>
<script>
test(function () { assert_equals(cs('t', 'color'), 'rgb(0, 128, 0)'); assert_equals(cs('t', 'backgroundColor'), cs('r', 'backgroundColor')); assert_not_equals(cs('t', 'backgroundColor'), 'rgb(255, 0, 0)'); }, 'type is case-insensitive unless s');
test(function () { assert_equals(cs('u', 'color'), 'rgb(0, 0, 0)'); assert_equals(cs('u', 'backgroundColor'), 'rgb(0, 128, 0)'); }, 'data-* is case-sensitive unless i');
</script>"#);
}

fn values(b: &mut Builder) {
    b.module("css-values");
    harness(b, "calc-sum-whitespace", r#"<div id=t style="width:calc(10px + 5px);height:calc(30px - 10px)"></div>
<script>
test(function () { var t = document.getElementById('t'); assert_equals(t.offsetWidth, 15); assert_equals(t.offsetHeight, 20); }, 'spaced operators');
test(function () {
  ['calc(10px +5px)', 'calc(10px+5px)', 'calc(10px -5px)', 'calc(10px-5px)'].forEach(function (v) { assert_false(sup('width', v), v); });
  assert_true(sup('width', 'calc(10px - -5px)')); assert_true(sup('width', 'calc(2 * 10px)'));
}, 'grammar');
</script>"#);
    harness(b, "calc-type-checking", r#"<script>
test(function () { assert_false(sup('width', 'calc(10px + 0)')); assert_false(sup('width', 'min(10px, 5)')); assert_false(sup('width', 'calc(10px * 2px)')); }, 'a length plus a number');
test(function () { assert_true(sup('width', 'calc(2 * 10px / 4)')); assert_true(sup('opacity', 'calc(1 / 2)')); assert_false(sup('opacity', 'calc(1px)')); }, 'products and numbers');
test(function () { assert_false(sup('width', 'calc(5)')); assert_true(sup('width', 'max(5%, 10px)')); }, 'a number is no length');
</script>"#);
    b.layout("nested-math-functions",
        r#"<div class=test style="width:calc(clamp(50px, 10%, 200px) + min(20px, 5%));height:10px" data-expected-width=100></div>"#);
    b.layout("negative-calc-clamps-literal-rejected",
        r#"<div class=test style="width:30px;width:-40px;height:10px" data-expected-width=30></div><div class=test style="width:calc(10px - 50px);height:10px" data-expected-width=0></div>"#);
    b.layout("var-inside-calc",
        r#"<div style="--a:10px;--b:2"><div class=test style="width:calc(var(--a, 1px) * var(--b, 3) + var(--missing, var(--a)));height:10px" data-expected-width=30></div></div>"#);
    b.layout("custom-property-subtree-override",
        r#"<div style="--w:50px"><div style="--w:20px"><div class=test style="width:var(--w);height:5px" data-expected-width=20></div></div><div class=test style="width:var(--w);height:5px" data-expected-width=50></div></div>"#);
    harness(b, "integer-z-index-and-order", r#"<style>#t { position: relative; z-index: 3; z-index: 1.5; order: 2; order: 2.5 }</style><div id=t></div>
<script>
test(function () { assert_false(sup('z-index', '1.5')); assert_true(sup('z-index', '-2')); assert_false(sup('order', '2.5')); assert_true(sup('order', '-1')); }, 'supports');
test(function () { assert_equals(cs('t', 'zIndex'), '3'); assert_equals(cs('t', 'order'), '2'); }, 'the earlier integer stays');
</script>"#);
    harness(b, "negative-lengths-rejected", r#"<style>#t { padding-left: 4px; padding-left: -4px; column-gap: 5px; column-gap: -1px; line-height: 20px; line-height: -2px; border-top-left-radius: 3px; border-top-left-radius: -3px }</style><div id=t></div>
<script>
test(function () { assert_equals(cs('t', 'paddingLeft'), '4px'); assert_equals(cs('t', 'columnGap'), '5px'); }, 'padding and gap');
test(function () { assert_equals(cs('t', 'lineHeight'), '20px'); assert_equals(cs('t', 'borderTopLeftRadius'), '3px'); }, 'line-height and radius');
test(function () { assert_true(sup('padding-left', 'calc(0px - 4px)')); }, 'calc() clamps instead');
</script>"#);
    harness(b, "cursor-and-pointer-events-keywords", r#"<style>#t { cursor: pointer; cursor: bogus; pointer-events: none; pointer-events: maybe }</style><div id=t></div>
<script>
test(function () { assert_equals(cs('t', 'cursor'), 'pointer'); assert_equals(cs('t', 'pointerEvents'), 'none'); }, 'unknown keywords are dropped');
test(function () { assert_true(sup('cursor', 'url(a.png), pointer')); assert_false(sup('cursor', 'pointer, url(a.png)')); assert_true(sup('pointer-events', 'visiblePainted')); }, 'grammar');
</script>"#);
    b.same_as("clamp-width", "green-100", r#"<div style="width:clamp(10px, 50%, 100px);height:100px;background:green"></div>"#);
}

fn sizing(b: &mut Builder) {
    b.module("css-sizing");
    b.layout("fit-content-function", r#"<div style="font:20px/1 Ahem"><div class=test style="width:fit-content(80px)" data-expected-width=80>XXX XXX</div><div class=test style="width:fit-content(30px)" data-expected-width=60>XXX XXX</div></div>"#);
    b.layout("fit-content-in-narrow-container",
        r#"<div style="width:100px;font:20px/1 Ahem"><div class=test style="width:fit-content" data-expected-width=100 data-expected-height=40>XX XX XX</div></div>"#);
    b.layout("min-and-max-content-limits", r#"<div style="font:20px/1 Ahem"><div class=test style="width:10px;min-width:min-content" data-expected-width=60>XXX</div><div class=test style="width:500px;max-width:max-content" data-expected-width=40>XX</div></div>"#);
    b.layout("aspect-ratio-width-from-height", r#"<div class=test style="height:50px;aspect-ratio:2/1" data-expected-width=100></div>"#);
    b.layout("aspect-ratio-box-sizing", r#"<div class=test style="box-sizing:border-box;width:100px;padding:10px;aspect-ratio:2/1" data-expected-height=50></div><div class=test style="width:100px;padding:10px;aspect-ratio:2/1" data-expected-height=70></div>"#);
    b.layout("aspect-ratio-min-max-height", r#"<div class=test style="width:100px;aspect-ratio:1;max-height:40px" data-expected-height=40></div><div class=test style="width:100px;aspect-ratio:4;min-height:50px" data-expected-height=50></div>"#);
    b.layout("aspect-ratio-automatic-minimum", r#"<div style="font:20px/1 Ahem"><div class=test style="width:100px;aspect-ratio:4/1" data-expected-height=80>X<br>X<br>X<br>X</div><div class=test style="width:100px;aspect-ratio:4/1;overflow:hidden" data-expected-height=25>X<br>X<br>X<br>X</div></div>"#);
    b.layout("replaced-min-max-constraints", r#"<div><canvas class=test width=200 height=100 style="display:block;max-width:100px" data-expected-width=100 data-expected-height=50></canvas>
<canvas class=test width=200 height=100 style="display:block;min-height:200px" data-expected-width=400 data-expected-height=200></canvas>
<canvas class=test width=200 height=100 style="display:block;max-width:100px;min-height:80px" data-expected-width=100 data-expected-height=80></canvas></div>"#);
    b.layout("aspect-ratio-flex-item", r#"<div style="display:flex;align-items:flex-start"><div class=test style="height:50px;aspect-ratio:2/1" data-expected-width=100></div></div>"#);
    b.layout("aspect-ratio-abspos", r#"<div style="position:relative"><div class=test style="position:absolute;width:80px;aspect-ratio:2/1" data-expected-height=40></div><div class=test style="position:absolute;top:0;height:30px;aspect-ratio:3" data-expected-width=90></div></div>"#);
    harness(b, "aspect-ratio-parsing", r#"<div id=target></div><script src=/css/support/computed-testcommon.js></script>
<script>
test_computed_value('aspect-ratio', '1', '1 / 1');
test_computed_value('aspect-ratio', 'auto 16/9', 'auto 16 / 9');
test_computed_value('aspect-ratio', '0/1', '0 / 1');
test(function () { ['-1', '1/-2', 'auto auto', '1 / 2 / 3', '16 9'].forEach(function (v) { assert_false(sup('aspect-ratio', v), v); }); }, 'invalid values');
</script>"#);
    b.layout("flex-basis-content", r#"<div style="display:flex"><div class=test style="flex-basis:content;width:200px;flex-shrink:0" data-expected-width=60><div style="width:60px;height:10px"></div></div></div>"#);
}

fn grid(b: &mut Builder) {
    b.module("css-grid");
    harness(b, "auto-fill-minmax-and-gap", r#"<div id=t style="display:grid;width:320px;gap:10px;grid-template-columns:repeat(auto-fill, minmax(100px, 1fr))"><i id=a></i><i></i><i id=c></i></div>
<script>
test(function () { assert_equals(cs('t', 'gridTemplateColumns'), '100px 100px 100px'); }, 'three tracks fill the width');
test(function () { assert_equals(document.getElementById('c').offsetLeft, 220); assert_equals(document.getElementById('a').offsetWidth, 100); }, 'items in them');
</script>"#);
    harness(b, "auto-fit-empty-tracks-collapse", r#"<div id=t style="display:grid;width:400px;grid-template-columns:repeat(auto-fit, 100px)"></div>
<div style="display:grid;width:400px;grid-template-columns:repeat(auto-fit, 100px)"><i id=a></i><i id=b></i></div>
<script>
test(function () { assert_equals(cs('t', 'gridTemplateColumns'), '0px 0px 0px 0px'); }, 'all four collapse when empty');
test(function () { assert_equals(document.getElementById('b').offsetLeft, 100); }, 'items take the first tracks');
</script>"#);
    harness(b, "minmax-and-fr-computed", r#"<div id=a style="display:grid;width:500px;grid-template-columns:minmax(200px, 1fr) 1fr"></div>
<div id=b style="display:grid;width:300px;grid-template-columns:minmax(200px, 1fr) 1fr"></div>
<script>
test(function () { assert_equals(cs('a', 'gridTemplateColumns'), '250px 250px'); }, 'the base fits the fr share');
test(function () { assert_equals(cs('b', 'gridTemplateColumns'), '200px 100px'); }, 'a base larger than its share is frozen');
</script>"#);
    harness(b, "auto-fill-computed", r#"<div id=t style="display:grid;width:250px;grid-template-columns:repeat(auto-fill, 50px) 30px"></div>
<script>test(function () { assert_equals(cs('t', 'gridTemplateColumns'), '50px 50px 50px 50px 30px'); }, 'four repetitions fit beside the fixed track');</script>"#);
    harness(b, "template-rows-computed", r#"<div id=t style="display:grid;height:400px;grid-template-rows:100px 1fr 2fr"></div>
<div id=u style="display:grid;height:100px;grid-template-rows:[top] 40px [mid] 1fr [bottom]"></div>
<script>
test(function () { assert_equals(cs('t', 'gridTemplateRows'), '100px 100px 200px'); }, 'fr rows');
test(function () { assert_equals(cs('u', 'gridTemplateRows'), '[top] 40px [mid] 60px [bottom]'); }, 'line names stay');
</script>"#);
    b.layout("template-areas-placement", r#"<div style="display:grid;grid-template-areas:'head head' 'side main';grid-template-columns:100px 200px;grid-template-rows:50px 70px">
<div class=test style="grid-area:main" data-offset-x=100 data-offset-y=50 data-expected-width=200 data-expected-height=70></div>
<div class=test style="grid-area:head" data-offset-x=0 data-offset-y=0 data-expected-width=300 data-expected-height=50></div>
<div class=test style="grid-area:side" data-offset-x=0 data-offset-y=50 data-expected-width=100 data-expected-height=70></div></div>"#);
    harness(b, "template-areas-validation", r#"<div id=t style="grid-template-areas:'a .' 'a b'"></div>
<script>
test(function () { assert_equals(cs('t', 'gridTemplateAreas'), '"a ." "a b"'); }, 'serialization');
test(function () { ['"a b" "b a"', '"a b" "c"', '"a $"', '""'].forEach(function (v) { assert_false(sup('grid-template-areas', v), v); }); assert_true(sup('grid-template-areas', 'none')); }, 'non-rectangular, ragged and bad cells');
</script>"#);
    b.layout("named-lines", r#"<div style="display:grid;grid-template-columns:[start] 100px [mid] 100px [end];grid-auto-rows:10px">
<div class=test style="grid-column:mid / end" data-offset-x=100 data-expected-width=100></div><div class=test style="grid-column:start / end" data-offset-x=0 data-expected-width=200></div></div>"#);
    b.layout("span-and-span-drops-end-span", r#"<div style="display:grid;grid-template-columns:repeat(6, 50px);grid-auto-rows:10px">
<div class=test style="grid-column:span 2 / span 4" data-offset-x=0 data-expected-width=100></div><div class=test data-offset-x=100 data-expected-width=50></div></div>"#);
    b.layout("spanning-items-size-tracks-together", r#"<div style="display:grid;grid-template-columns:auto auto auto;justify-content:start">
<div style="grid-column:1;grid-row:1;width:20px;height:10px"></div><div style="grid-column:1 / 3;grid-row:2;width:100px;height:10px"></div>
<div class=test style="grid-column:2 / 4;grid-row:3;width:100px;height:10px" data-offset-x=20></div><div class=test style="grid-column:3;grid-row:4;height:10px" data-offset-x=120 data-expected-width=0></div></div>
<div style="display:grid;grid-template-columns:auto auto auto;justify-content:start">
<div class=test style="grid-column:2 / 4;grid-row:3;width:100px;height:10px" data-offset-x=20></div><div style="grid-column:1 / 3;grid-row:2;width:100px;height:10px"></div>
<div style="grid-column:1;grid-row:1;width:20px;height:10px"></div></div>"#);
    b.layout("auto-flow-dense", r#"<div style="display:grid;grid-template-columns:repeat(3, 50px);grid-auto-rows:10px;grid-auto-flow:row dense">
<div style="grid-column:span 2"></div><div style="grid-column:span 2"></div><div class=test data-offset-x=100 data-offset-y=0></div></div>
<div style="display:grid;grid-template-columns:repeat(3, 50px);grid-auto-rows:10px;position:relative">
<div style="grid-column:span 2"></div><div style="grid-column:span 2"></div><div class=test data-offset-x=100 data-offset-y=10></div></div>"#);
    b.reftest("content-distribution",
        r#"<div style="display:grid;width:300px;height:150px;grid-template-columns:repeat(3, 50px);grid-template-rows:50px;justify-content:space-between;align-content:end"><div style="background:green"></div><div style="background:green"></div><div style="background:green"></div></div>"#,
        r#"<div style="position:absolute;top:100px;left:0;width:50px;height:50px;background:green"></div><div style="position:absolute;top:100px;left:125px;width:50px;height:50px;background:green"></div><div style="position:absolute;top:100px;left:250px;width:50px;height:50px;background:green"></div>"#);
    b.layout("auto-margins-center-in-cell", r#"<div style="display:grid;grid-template-columns:200px;grid-template-rows:100px"><div class=test style="width:50px;height:20px;margin:auto" data-offset-x=75 data-offset-y=40></div></div>"#);
    b.layout("negative-line-numbers", r#"<div style="display:grid;grid-template-columns:repeat(4, 25px);grid-auto-rows:10px">
<div class=test style="grid-column:1 / -1" data-expected-width=100></div><div class=test style="grid-column:-2" data-offset-x=75 data-expected-width=25></div></div>"#);
}

fn flexbox(b: &mut Builder) {
    b.module("css-flexbox");
    harness(b, "flex-basis-percent-computed", r#"<div id=t style="flex:1"></div><div id=u style="flex:50%"></div>
<script>
test(function () { assert_equals(cs('t', 'flexBasis'), '0%'); assert_equals(cs('u', 'flexBasis'), '50%'); assert_equals(cs('u', 'flexGrow'), '1'); }, 'computed');
test(function () { var s = document.getElementById('t').style; assert_equals(s.flexBasis, '0%'); }, 'specified');
</script>"#);
    harness(b, "flex-shorthand-grammar", r#"<script>
test(function () { assert_false(sup('flex', '1 100px 2')); assert_false(sup('flex', '-1')); assert_false(sup('flex', '1 -2')); assert_false(sup('flex', '1 2 3')); }, 'invalid');
test(function () { assert_true(sup('flex', '1 2 100px')); assert_true(sup('flex', '100px 1 2')); assert_true(sup('flex', '0 0 auto')); assert_true(sup('flex', 'content')); }, 'valid');
</script>"#);
    b.layout("automatic-minimum-size", r#"<div style="width:100px"><div style="display:flex"><div class=test data-expected-width=200><div style="width:200px;height:5px"></div></div></div>
<div style="display:flex"><div class=test style="min-width:0" data-expected-width=100><div style="width:200px;height:5px"></div></div></div>
<div style="display:flex"><div class=test style="overflow:hidden" data-expected-width=100><div style="width:200px;height:5px"></div></div></div>
<div style="display:flex"><div class=test style="overflow:clip" data-expected-width=200><div style="width:200px;height:5px"></div></div></div></div>"#);
    b.layout("column-wrap-at-max-height", r#"<div class=test style="display:flex;flex-direction:column;flex-wrap:wrap;align-content:flex-start;max-height:100px;width:200px" data-expected-height=100>
<div style="width:50px;height:50px"></div><div style="width:50px;height:50px"></div><div class=test style="width:50px;height:50px" data-offset-x=50 data-offset-y=0></div></div>"#);
    b.layout("column-lines-stretch-to-their-size", r#"<div style="display:flex;flex-direction:column;flex-wrap:wrap;align-content:flex-start;height:100px;width:200px">
<div class=test style="height:60px" data-expected-width=40><div style="width:40px"></div></div><div class=test style="height:60px" data-expected-width=70 data-offset-x=40><div style="width:70px"></div></div></div>"#);
    b.layout("row-reverse-margins", r#"<div style="display:flex;flex-direction:row-reverse;width:300px"><div class=test style="width:50px;height:10px;margin-left:20px;margin-right:10px" data-offset-x=240></div><div class=test style="width:50px;height:10px" data-offset-x=170></div></div>"#);
    b.layout("wrap-reverse-lines", r#"<div style="display:flex;flex-wrap:wrap-reverse;align-content:flex-start;width:100px"><div class=test style="width:60px;height:20px" data-offset-y=20></div><div class=test style="width:60px;height:20px" data-offset-y=0></div></div>"#);
    b.layout("negative-free-space-centers", r#"<div style="display:flex;justify-content:space-around;width:100px"><div class=test style="width:80px;height:10px;flex-shrink:0" data-offset-x=0></div><div class=test style="width:80px;height:10px;flex-shrink:0" data-offset-x=80></div></div>
<div style="display:flex;justify-content:space-evenly;width:100px"><div class=test style="width:80px;height:10px;flex-shrink:0" data-offset-x=0></div><div class=test style="width:80px;height:10px;flex-shrink:0" data-offset-x=80></div></div>"#);
    b.layout("multi-line-align-content", r#"<div style="display:flex;flex-wrap:wrap;align-content:center;width:100px;height:200px"><div class=test style="width:60px;height:20px" data-offset-y=80></div><div class=test style="width:60px;height:20px" data-offset-y=100></div></div>
<div style="display:flex;flex-wrap:wrap;align-content:space-between;width:100px;height:200px;margin-top:10px"><div class=test style="width:60px;height:20px" data-offset-y=210></div><div class=test style="width:60px;height:20px" data-offset-y=390></div></div>"#);
    b.layout("shrink-weighted-by-basis", r#"<div style="display:flex;width:300px"><div class=test style="flex:0 1 200px;height:10px" data-expected-width=100></div><div class=test style="flex:0 1 400px;height:10px" data-expected-width=200 data-offset-x=100></div></div>"#);
    b.layout("auto-margin-pushes-right", r#"<nav style="display:flex;width:400px"><a class=test style="width:50px;height:10px" data-offset-x=0></a><a class=test style="width:50px;height:10px" data-offset-x=50></a><a class=test style="width:50px;height:10px;margin-left:auto" data-offset-x=350></a></nav>"#);
    b.reftest("page-header-and-hero",
        r#"<header style="display:flex;align-items:center;height:40px;padding:0 10px;background:navy"><div style="width:30px;height:30px;background:orange"></div><nav style="display:flex;gap:10px;margin-left:auto"><a style="width:40px;height:10px;background:white"></a><a style="width:40px;height:10px;background:white"></a></nav></header>
<main style="display:grid;grid-template-columns:2fr 1fr;gap:20px;width:320px;padding:20px"><section style="height:60px;background:green"></section><aside style="height:30px;background:teal"></aside></main>"#,
        r#"<div style="position:absolute;top:0;left:0;width:800px;height:40px;background:navy"></div><div style="position:absolute;top:5px;left:10px;width:30px;height:30px;background:orange"></div>
<div style="position:absolute;top:15px;left:700px;width:40px;height:10px;background:white"></div><div style="position:absolute;top:15px;left:750px;width:40px;height:10px;background:white"></div>
<div style="position:absolute;top:60px;left:20px;width:200px;height:60px;background:green"></div><div style="position:absolute;top:60px;left:240px;width:100px;height:30px;background:teal"></div>"#);
}

fn display(b: &mut Builder) {
    b.module("css-display");
    harness(b, "two-value-computed", r#"<div id=target></div><script src=/css/support/computed-testcommon.js></script>
<script>
test_computed_value('display', 'block flow', 'block');
test_computed_value('display', 'flow-root block', 'flow-root');
test_computed_value('display', 'inline flow-root', 'inline-block');
test_computed_value('display', 'flex inline', 'inline-flex');
test_computed_value('display', 'inline table', 'inline-table');
test_computed_value('display', 'list-item block flow', 'list-item');
test(function () { ['flex grid', 'none block', 'inline-block flow', 'block inline'].forEach(function (v) { assert_false(sup('display', v), v); }); }, 'invalid pairs');
</script>"#);
    harness(b, "blockify-through-contents", r#"<div style="display:flex"><div style="display:contents"><span id=s></span></div></div>
<div style="display:grid"><div style="display:contents"><span id=g style="display:inline-grid"></span></div></div>
<script>
test(function () { assert_equals(cs('s', 'display'), 'block'); }, 'a flex item inside contents');
test(function () { assert_equals(cs('g', 'display'), 'grid'); }, 'a grid item inside contents');
</script>"#);
    harness(b, "blockify-floats-and-abspos", r#"<span id=a style="display:table-cell;float:left"></span><span id=b style="display:inline-table;float:left"></span>
<span id=c style="display:inline-grid;position:absolute"></span><span id=d style="display:none;float:left"></span><span id=e style="display:contents;float:left"></span>
<script>
test(function () { assert_equals(cs('a', 'display'), 'block'); assert_equals(cs('b', 'display'), 'table'); assert_equals(cs('c', 'display'), 'grid'); }, 'blockified');
test(function () { assert_equals(cs('d', 'display'), 'none'); assert_equals(cs('e', 'display'), 'contents'); }, 'none and contents stay');
</script>"#);
    harness(b, "root-is-blockified", r#"<script>
var root = document.documentElement;
test(function () { root.style.display = 'inline-flex'; assert_equals(getComputedStyle(root).display, 'flex'); }, 'inline-flex');
test(function () { root.style.display = 'inline'; assert_equals(getComputedStyle(root).display, 'block'); }, 'inline');
test(function () { root.style.display = 'contents'; assert_equals(getComputedStyle(root).display, 'block'); root.style.display = ''; }, 'contents');
</script>"#);
    harness(b, "abspos-computes-float-none", r#"<div id=a style="position:absolute;float:left"></div><div id=b style="position:fixed;float:right"></div><div id=c style="position:relative;float:left"></div>
<script>
test(function () { assert_equals(cs('a', 'cssFloat'), 'none'); assert_equals(cs('b', 'cssFloat'), 'none'); }, 'absolute and fixed');
test(function () { assert_equals(cs('c', 'cssFloat'), 'left'); }, 'relative floats');
</script>"#);
    b.reftest("contents-children-are-flex-items",
        r#"<div style="display:flex"><div style="display:contents"><div style="width:50px;height:50px;background:green"></div><div style="width:50px;height:50px;background:blue"></div></div></div>"#,
        r#"<div style="position:absolute;left:0;width:50px;height:50px;background:green"></div><div style="position:absolute;left:50px;width:50px;height:50px;background:blue"></div>"#);
}

fn backgrounds(b: &mut Builder) {
    b.module("css-backgrounds");
    b.reftest("clip-padding-box",
        r#"<div style="width:60px;height:60px;border:20px solid transparent;background:green;background-clip:padding-box"></div>"#,
        r#"<div style="position:absolute;left:20px;top:20px;width:60px;height:60px;background:green"></div>"#);
    b.reftest("clip-content-box",
        r#"<div style="width:40px;height:40px;padding:10px;border:20px solid transparent;background:green;background-clip:content-box"></div>"#,
        r#"<div style="position:absolute;left:30px;top:30px;width:40px;height:40px;background:green"></div>"#);
    b.reftest("gradient-clipped-to-content-box",
        r#"<div style="width:40px;height:40px;padding:30px;background-image:linear-gradient(green, green);background-clip:content-box"></div>"#,
        r#"<div style="position:absolute;left:30px;top:30px;width:40px;height:40px;background:green"></div>"#);
    harness(b, "clip-computed-and-shorthand", r#"<style>#t { background-clip: content-box; background: green } #u { background: padding-box green } #v { background: border-box content-box green }</style>
<div id=t></div><div id=u></div><div id=v></div><div id=w></div>
<script>
test(function () { assert_equals(cs('w', 'backgroundClip'), 'border-box'); assert_equals(cs('t', 'backgroundClip'), 'border-box'); }, 'initial, and reset by the shorthand');
test(function () { assert_equals(cs('u', 'backgroundClip'), 'padding-box'); assert_equals(cs('v', 'backgroundClip'), 'content-box'); }, 'set by the shorthand');
</script>"#);
    harness(b, "color-only-in-final-layer", r#"<style>#t { background-color: rgb(0, 128, 0); background: red, none }</style><div id=t></div>
<script>
test(function () { assert_false(sup('background', 'red, url(a.png)')); assert_true(sup('background', 'url(a.png), red')); }, 'supports');
test(function () { assert_equals(cs('t', 'backgroundColor'), 'rgb(0, 128, 0)'); }, 'an invalid declaration is dropped');
</script>"#);
    b.reftest("radius-clips-overflow",
        r#"<meta name=fuzzy content="0-160;0-400"><div style="width:100px;height:100px;border-radius:50px;overflow:hidden"><div style="width:100px;height:100px;background:green"></div></div>"#,
        r#"<div style="width:100px;height:100px;border-radius:50px;background:green"></div>"#);
    b.reftest("hard-stop-gradient",
        r#"<meta name=fuzzy content="0-2;0-200"><div style="width:100px;height:100px;background:linear-gradient(90deg, green 50%, blue 50%)"></div>"#,
        r#"<div style="position:absolute;left:0;width:50px;height:100px;background:green"></div><div style="position:absolute;left:50px;width:50px;height:100px;background:blue"></div>"#);
    b.reftest("shadow-spread-and-inset",
        r#"<div style="width:60px;height:60px;margin:20px;background:green;box-shadow:0 0 0 20px green"></div><div style="width:100px;height:100px;box-shadow:inset 0 0 0 50px green"></div>"#,
        r#"<div style="width:100px;height:200px;background:green"></div>"#);
    harness(b, "border-radius-slash", r#"<script>
test(function () { assert_true(sup('border-radius', '10px / 20px')); assert_true(sup('border-radius', '1px 2px / 3px 4px 5px 6px')); }, 'valid');
test(function () { ['10px / 1px 2px 3px 4px 5px', '10px / -5px', '10px / 5px / 2px', '/ 5px', '10px /'].forEach(function (v) { assert_false(sup('border-radius', v), v); }); }, 'invalid');
</script>"#);
    b.same_as("root-image-stops-body-propagation", "green-100",
        r#"<style>html { background-image: linear-gradient(transparent, transparent) } body { background: green; width: 100px; height: 100px }</style>"#);
}

fn color(b: &mut Builder) {
    b.module("css-color");
    harness(b, "legacy-and-modern-syntax", r#"<script>
test(function () { ['rgb(0 128 0)', 'rgb(0 128 0 / 50%)', 'rgb(none 0 0)', 'hsl(120 100% 25%)', 'hsl(120 100 25)', 'rgba(0, 0, 0, 0.5)', 'rgb(0%, 50%, 0%)'].forEach(function (v) { assert_true(sup('color', v), v); }); }, 'valid');
test(function () { ['rgb(0, 128 0)', 'rgb(0%, 128, 0)', 'hsl(120, 100, 25%)', 'rgb(0, 0, 0,)', 'rgb(0,,0,0)', 'rgba(0, 0, 0 / 1)', 'rgb(none, 0, 0)', 'rgb(10deg 0 0)'].forEach(function (v) { assert_false(sup('color', v), v); }); }, 'invalid');
</script>"#);
    harness(b, "hwb", r#"<div id=a style="color:hwb(120 0% 50%)"></div><div id=b style="color:hwb(0 60% 60%)"></div><div id=c style="color:hwb(240 0% 0% / 0.5)"></div>
<script>
test(function () { assert_equals(cs('a', 'color'), 'rgb(0, 128, 0)'); assert_equals(cs('c', 'color'), 'rgba(0, 0, 255, 0.5)'); }, 'hue, whiteness, blackness');
test(function () { assert_equals(cs('b', 'color'), 'rgb(128, 128, 128)'); }, 'whiteness plus blackness over 100% is grey');
test(function () { assert_false(sup('color', 'hwb(120, 0%, 50%)')); }, 'no legacy form');
</script>"#);
    harness(b, "calc-in-channels", r#"<div id=a style="color:rgb(calc(100 + 28) 0 0)"></div><div id=b style="color:rgba(0 0 0 / calc(0.25 + 0.25))"></div>
<script>test(function () { assert_equals(cs('a', 'color'), 'rgb(128, 0, 0)'); assert_equals(cs('b', 'color'), 'rgba(0, 0, 0, 0.5)'); }, 'calc() channels');</script>"#);
    harness(b, "hue-angle-units", r#"<div id=a style="color:hsl(0.5turn 100% 50%)"></div><div id=b style="color:hsl(200grad 100% 50%)"></div><div id=c style="color:hsl(180deg, 100%, 50%)"></div>
<script>test(function () { ['a', 'b', 'c'].forEach(function (id) { assert_equals(cs(id, 'color'), 'rgb(0, 255, 255)', id); }); }, 'turn, grad and deg');</script>"#);
    harness(b, "hex-with-alpha", r#"<div id=a style="color:#0f08"></div><div id=b style="color:#00800080"></div>
<script>test(function () { assert_equals(cs('a', 'color'), 'rgba(0, 255, 0, 0.533)'); assert_equals(cs('b', 'color'), 'rgba(0, 128, 0, 0.5)'); }, 'four and eight digits');</script>"#);
    b.reftest("nested-opacity-groups",
        r#"<meta name=fuzzy content="0-2;0-10000"><div style="opacity:0.5"><div style="opacity:0.5;width:100px;height:100px;background:green"></div></div>"#,
        r#"<div style="width:100px;height:100px;background:rgba(0, 128, 0, 0.25)"></div>"#);
}

fn position(b: &mut Builder) {
    b.module("css-position");
    let scroller = |inner: &str, js: &str| format!(
        r#"<div id=s style="width:100px;height:100px;overflow:hidden">{inner}</div>{}"#, after_frame(js));
    b.reftest("sticky-after-scroll-top",
        &scroller(r#"<div style="height:50px"></div><div style="position:sticky;top:0;height:50px;background:green"></div><div style="height:500px"></div>"#,
            "document.getElementById('s').scrollTop = 100"),
        r#"<div style="width:100px;height:50px;background:green"></div>"#);
    b.reftest("sticky-held-by-its-block",
        &scroller(r#"<div style="height:150px"><div style="position:sticky;top:0;height:50px;background:green"></div></div><div style="height:500px"></div>"#,
            "document.getElementById('s').scrollTop = 120"),
        r#"<div style="width:100px;height:30px;background:green"></div>"#);
    b.same_as("stacking-context-isolates-children", "green-100",
        r#"<div style="position:relative;z-index:1"><div style="position:absolute;z-index:100;width:100px;height:100px;background:red"></div></div><div style="position:absolute;top:0;z-index:2;width:100px;height:100px;background:green"></div>"#);
    b.reftest("negative-z-index-in-opacity-group",
        r#"<meta name=fuzzy content="0-2;0-10000"><div style="position:relative;opacity:0.999;width:100px;height:100px;background:red"><div style="position:absolute;z-index:-1;width:100px;height:100px;background:green"></div></div>"#,
        r#"<div style="width:100px;height:100px;background:green"></div>"#);
    b.same_as("z-index-ignored-when-static", "green-100",
        r#"<div style="z-index:10;width:100px;height:100px;background:red"></div><div style="position:relative;margin-top:-100px;width:100px;height:100px;background:green"></div>"#);
    b.same_as("z-index-on-flex-items", "green-100",
        r#"<div style="display:flex"><div style="z-index:2;width:100px;height:100px;margin-right:-100px;background:green"></div><div style="z-index:1;width:100px;height:100px;background:red"></div></div>"#);
    b.reftest("fixed-after-window-scroll",
        &format!(r#"<div style="height:3000px"></div><div style="position:fixed;top:0;left:0;width:100px;height:100px;background:green"></div>{}"#, after_frame("window.scrollTo(0, 100)")),
        r#"<div style="width:100px;height:100px;background:green"></div>"#);
    b.layout("relative-percent-offsets-need-definite-height", r#"<div><div class=test style="position:relative;top:50%;height:10px" data-offset-y=0></div><div class=test style="position:relative;bottom:50%;height:10px" data-offset-y=10></div></div>
<div style="height:200px;position:relative"><div class=test style="position:relative;top:50%;height:10px" data-offset-y=100></div></div>"#);
}

fn transforms_and_tables(b: &mut Builder) {
    b.module("css-transforms");
    b.reftest("origin-bottom-right-scale",
        r#"<div style="width:100px;height:100px;transform:scale(0.5);transform-origin:100% 100%;background:green"></div>"#,
        r#"<div style="position:absolute;left:50px;top:50px;width:50px;height:50px;background:green"></div>"#);
    b.reftest("transform-contains-fixed",
        r#"<div style="transform:translate(50px, 0);margin-top:20px;width:100px;height:100px"><div style="position:fixed;top:0;left:0;width:50px;height:50px;background:green"></div></div>"#,
        r#"<div style="position:absolute;left:50px;top:20px;width:50px;height:50px;background:green"></div>"#);
    b.module("css-tables");
    harness(b, "border-spacing-table-only", r#"<table id=t></table><div id=d style="display:table"></div>
<script>test(function () { assert_equals(cs('t', 'borderSpacing'), '2px'); assert_equals(cs('d', 'borderSpacing'), '0px'); }, 'the UA sheet gives tables 2px');</script>"#);
    b.layout("vertical-align-bottom-cell", r#"<table style="border-spacing:0"><tr><td style="padding:0;height:100px"></td><td style="padding:0;vertical-align:bottom"><div class=test style="width:10px;height:20px" data-expected-bbox-top=80></div></td></tr></table>"#);
}

fn css2(b: &mut Builder) {
    b.module("CSS2/box");
    b.layout("overconstrained-auto-margins-overflow", r#"<div style="width:100px"><div class=test style="width:200px;height:10px;margin:0 auto" data-offset-x=0></div></div>"#);
    b.layout("overconstrained-rtl-drops-left-margin", r#"<div style="width:300px;direction:rtl"><div class=test style="width:100px;height:10px;margin-left:10px;margin-right:20px" data-offset-x=180></div></div>"#);
    b.layout("border-box-padding-wider-than-width", r#"<div class=test style="box-sizing:border-box;width:20px;height:20px;padding:20px" data-expected-width=40 data-expected-height=40 data-expected-client-width=40></div>"#);
    b.reftest("mitered-border-triangle",
        r#"<div style="width:0;height:0;border-left:50px solid transparent;border-right:50px solid transparent;border-bottom:100px solid green"></div>"#,
        r#"<div style="position:absolute;left:0;width:0;height:0;border-left:50px solid transparent;border-bottom:100px solid green"></div><div style="position:absolute;left:50px;width:0;height:0;border-right:50px solid transparent;border-bottom:100px solid green"></div>"#);
    b.differs("dashed-border-is-not-solid", "green-100",
        r#"<div style="width:80px;height:80px;border:10px dashed green;background:green;background-clip:padding-box"></div>"#);
    b.differs("double-border-is-not-solid", "green-100",
        r#"<div style="width:40px;height:40px;border:30px double green;background:green;background-clip:padding-box"></div>"#);
    b.module("CSS2/margin-collapsing");
    b.layout("negative-margin-overlaps", r#"<div style="height:50px"></div><div class=test style="height:10px;margin-top:-20px" data-offset-y=30></div>"#);
    b.layout("self-collapsing-block-position", r#"<div style="height:10px;margin-bottom:20px"></div><div class=test style="margin-top:30px;margin-bottom:40px" data-offset-y=40 data-expected-height=0></div><div class=test style="height:10px" data-offset-y=50></div>"#);
    b.layout("clearance-below-float", r#"<div style="overflow:hidden"><div style="float:left;width:50px;height:100px"></div><div class=test style="clear:left;margin-top:20px;height:10px" data-offset-y=100></div><div class=test style="margin-top:30px;height:10px" data-offset-y=140></div></div>"#);
    b.layout("last-child-margin-through-parent", r#"<div><div style="height:20px;margin-bottom:30px"></div></div><div class=test style="height:10px" data-offset-y=50></div>
<div style="padding-bottom:1px"><div style="height:20px;margin-bottom:30px"></div></div><div class=test style="height:10px" data-offset-y=111></div>"#);
    b.layout("flex-item-margins-do-not-collapse", r#"<div style="display:flex;flex-direction:column"><div class=test style="height:10px;margin:20px 0" data-offset-y=20></div><div class=test style="height:10px;margin:20px 0" data-offset-y=70></div></div>"#);
    b.layout("grid-item-margins-do-not-collapse", r#"<div style="display:grid"><div class=test style="height:10px;margin:20px 0" data-offset-y=20></div><div class=test style="height:10px;margin:20px 0" data-offset-y=70></div></div>"#);
    b.module("CSS2/floats");
    b.layout("clear-left-ignores-right-float", r#"<div style="overflow:hidden"><div style="float:right;width:50px;height:100px"></div><div style="float:left;width:50px;height:20px"></div><div class=test style="clear:left;height:10px" data-offset-y=20></div></div>"#);
    harness(b, "float-blockifies-inline-levels", r#"<span id=a style="display:inline-flex;float:left"></span><span id=b style="display:inline-table;float:right"></span><span id=c style="display:inline-grid;float:left"></span>
<script>test(function () { assert_equals(cs('a', 'display'), 'flex'); assert_equals(cs('b', 'display'), 'table'); assert_equals(cs('c', 'display'), 'grid'); }, 'inline-level displays become block-level');</script>"#);
    b.layout("formatting-context-between-floats", r#"<div style="width:300px"><div style="float:left;width:100px;height:50px"></div><div style="float:right;width:100px;height:50px"></div><div class=test style="overflow:hidden;height:20px" data-offset-x=100 data-expected-width=100></div></div>"#);
    b.layout("float-auto-margins-are-zero", r#"<div style="width:300px"><div class=test style="float:left;width:50px;height:10px;margin-left:auto;margin-right:auto" data-offset-x=0></div></div>"#);
    b.module("CSS2/positioning");
    b.layout("absolute-static-position", r#"<div style="position:relative"><div style="height:30px"></div><div class=test style="position:absolute;width:10px;height:10px" data-offset-x=0 data-offset-y=30></div></div>"#);
    b.layout("absolute-percent-insets-and-max-width", r#"<div style="position:relative;width:200px;height:100px"><div class=test style="position:absolute;left:25%;top:50%;width:50%;max-width:80px;height:10px" data-offset-x=50 data-offset-y=50 data-expected-width=80></div></div>"#);
    b.layout("relative-right-and-bottom", r#"<div class=test style="position:relative;right:10px;bottom:20px;width:10px;height:10px" data-offset-x=-10 data-offset-y=-20></div>"#);
    b.layout("absolute-vertical-auto-margins-may-be-negative", r#"<div style="position:relative;height:100px"><div class=test style="position:absolute;top:0;bottom:0;height:200px;margin:auto 0;width:10px" data-offset-y=-50></div></div>"#);
    b.layout("total-offsets-include-borders", r#"<div style="position:relative"><div class=test style="position:absolute;left:7px;top:9px;width:10px;height:10px;border-left:4px solid;border-top:2px solid" data-total-x=11 data-total-y=11></div></div>"#);
    b.module("CSS2/normal-flow");
    b.layout("inline-blocks-share-a-baseline", r#"<div style="font:20px/1 Ahem"><div class=test style="display:inline-block;width:10px;height:50px" data-offset-y=0></div><div class=test style="display:inline-block;width:10px;height:20px" data-offset-y=30></div></div>"#);
    b.layout("percentage-margin-uses-width", r#"<div style="width:400px;height:200px;overflow:hidden"><div class=test style="margin-top:10%;height:10px" data-offset-y=40></div></div>"#);
    b.layout("line-height-sets-line-box", r#"<div class=test style="font:20px/50px Ahem" data-expected-height=50>X</div><div class=test style="font:20px/2 Ahem" data-expected-height=40>X</div>"#);
}
