//! The built-in corpus, part one: CSS 2 (box, margin collapsing, floats,
//! positioning, normal flow), cascade, selectors and values.
//!
//! Every test checks what the specification requires, written in the three
//! WPT formats, whether or not the engine does it yet: the pass rate is the
//! measure of how far it has come. Pages zero the body margin so that
//! positions are exact, and use Ahem where text size matters.
use crate::discovery::{case_for, parse_metadata};
use crate::WptCase;
use std::collections::HashMap;

/// Builds the corpus: the pages, served under `corpus/`, and their cases.
#[derive(Default)]
pub(crate) struct Builder {
    pub cases: Vec<WptCase>,
    pub files: HashMap<String, (Vec<u8>, &'static str)>,
    module: &'static str,
}

const HEAD: &str = "<!DOCTYPE html>\n<meta charset=utf-8>\n<link rel=stylesheet href=/fonts/ahem.css>\n<style>body { margin: 0 }</style>\n";
const HARNESS: &str = "<script src=/resources/testharness.js></script>\n<script src=/resources/testharnessreport.js></script>\n";

impl Builder {
    pub(crate) fn module(&mut self, module: &'static str) {
        self.module = module;
    }

    fn put(&mut self, path: String, html: String) {
        self.files.insert(path, (html.into_bytes(), "text/html; charset=utf-8"));
    }

    fn test(&mut self, name: &str, html: String) {
        let rel = format!("corpus/{}/{name}.html", self.module);
        let case = case_for(&rel, &parse_metadata(&html)).expect("a corpus page names its test kind");
        self.cases.push(case);
        self.put(rel, html);
    }

    /// A shared reference at `/corpus/reference/<name>.html`.
    pub(crate) fn shared_ref(&mut self, name: &str, body: &str) {
        self.put(format!("corpus/reference/{name}.html"), format!("{HEAD}{body}\n"));
    }

    /// A reftest with its own reference, `<name>-ref.html`.
    pub(crate) fn reftest(&mut self, name: &str, test: &str, reference: &str) {
        self.put(format!("corpus/{}/{name}-ref.html", self.module), format!("{HEAD}{reference}\n"));
        self.test(name, format!("{HEAD}<title>{name}</title>\n<link rel=match href={name}-ref.html>\n{test}\n"));
    }

    /// A reftest that must look like the shared reference `shared`.
    pub(crate) fn same_as(&mut self, name: &str, shared: &str, test: &str) {
        self.test(name, format!("{HEAD}<title>{name}</title>\n<link rel=match href=/corpus/reference/{shared}.html>\n{test}\n"));
    }

    /// A reftest that must not look like the shared reference `shared`.
    pub(crate) fn differs(&mut self, name: &str, shared: &str, test: &str) {
        self.test(name, format!("{HEAD}<title>{name}</title>\n<link rel=mismatch href=/corpus/reference/{shared}.html>\n{test}\n"));
    }

    /// A `check-layout-th.js` test of every `.test` element.
    pub(crate) fn layout(&mut self, name: &str, body: &str) {
        self.test(name, format!(
            "{HEAD}<title>{name}</title>\n{HARNESS}<script src=/resources/check-layout-th.js></script>\n{body}\n<script>checkLayout('.test')</script>\n"
        ));
    }

    /// A `testharness.js` test.
    pub(crate) fn harness(&mut self, name: &str, body: &str) {
        self.test(name, format!("{HEAD}<title>{name}</title>\n{HARNESS}{body}\n"));
    }
}

pub(crate) fn add(b: &mut Builder) {
    b.shared_ref("green-100", "<div style=\"width:100px;height:100px;background:green\"></div>");
    b.shared_ref("green-200x100", "<div style=\"width:200px;height:100px;background:green\"></div>");
    b.shared_ref("blank", "");
    box_model(b);
    margin_collapsing(b);
    floats(b);
    positioning(b);
    normal_flow(b);
    cascade(b);
    selectors(b);
    values(b);
}

fn box_model(b: &mut Builder) {
    b.module("CSS2/box");
    b.reftest("margin-auto-centers-block",
        r#"<div style="width:300px"><div style="width:100px;height:100px;margin:0 auto;background:green"></div></div>"#,
        r#"<div style="margin-left:100px;width:100px;height:100px;background:green"></div>"#);
    b.layout("content-box-adds-padding-and-border",
        r#"<div class=test style="width:100px;height:50px;padding:10px;border:5px solid black" data-expected-width=130 data-expected-height=80 data-expected-client-width=120 data-expected-client-height=70></div>"#);
    b.layout("border-box-includes-padding-and-border",
        r#"<div class=test style="box-sizing:border-box;width:100px;height:60px;padding:10px;border:5px solid black" data-expected-width=100 data-expected-height=60 data-expected-client-width=90 data-expected-client-height=50></div>"#);
    b.same_as("border-box-all-border", "green-100",
        r#"<div style="box-sizing:border-box;width:100px;height:100px;border:50px solid green"></div>"#);
    b.layout("percentage-padding-uses-width",
        r#"<div style="width:400px;height:100px"><div class=test style="padding-top:10%;height:0" data-expected-height=40 data-expected-width=400></div></div>"#);
    b.harness("margin-shorthand-longhands", r#"<div id=target></div>
<script>
test(function () {
  var s = document.getElementById('target').style;
  s.margin = '1px 2px';
  assert_equals(s.marginTop, '1px'); assert_equals(s.marginRight, '2px');
  assert_equals(s.marginBottom, '1px'); assert_equals(s.marginLeft, '2px');
  assert_equals(s.margin, '1px 2px');
}, 'two values set all four sides');
test(function () {
  var s = document.getElementById('target').style;
  s.cssText = 'margin: 1px 2px 3px 4px';
  assert_equals(s.margin, '1px 2px 3px 4px');
  s.marginLeft = '2px';
  assert_equals(s.margin, '1px 2px 3px');
}, 'margin serializes in its shortest form');
</script>"#);
    b.harness("padding-parsing", r#"<div id=target></div>
<script src=/css/support/parsing-testcommon.js></script>
<script>
test_valid_value('padding-left', '10px');
test_valid_value('padding-left', '5%');
test_valid_value('padding-left', '0px');
test_invalid_value('padding-left', '-5px');
test_invalid_value('padding-left', 'auto');
test_invalid_value('padding-left', '10');
</script>"#);
    b.harness("min-width-beats-max-width", r#"<div id=a style="width:50px;min-width:100px;height:10px"></div>
<div id=b style="width:300px;max-width:200px;height:10px"></div>
<div id=c style="width:300px;max-width:200px;min-width:250px;height:10px"></div>
<script>
test(function () { assert_equals(document.getElementById('a').offsetWidth, 100); }, 'min-width raises width');
test(function () { assert_equals(document.getElementById('b').offsetWidth, 200); }, 'max-width caps width');
test(function () { assert_equals(document.getElementById('c').offsetWidth, 250); }, 'min-width wins over max-width');
</script>"#);
    b.same_as("equal-borders-on-empty-box", "green-100", r#"<div style="width:0;height:0;border:50px solid green"></div>"#);
    b.layout("auto-width-fills-container",
        r#"<div style="width:400px"><div class=test style="margin:0 20px;border:5px solid black;height:10px" data-expected-width=360 data-offset-x=20></div></div>"#);
}

fn margin_collapsing(b: &mut Builder) {
    b.module("CSS2/margin-collapsing");
    b.layout("adjacent-siblings",
        r#"<div class=test><div style="height:50px;margin-bottom:20px"></div><div style="height:50px;margin-top:30px" data-offset-y=80></div></div>"#);
    b.layout("positive-and-negative",
        r#"<div class=test><div style="height:50px;margin-bottom:30px"></div><div style="height:50px;margin-top:-10px" data-offset-y=70></div></div>"#);
    b.layout("both-negative",
        r#"<div class=test><div style="height:50px;margin-bottom:-10px"></div><div style="height:50px;margin-top:-20px" data-offset-y=30></div></div>"#);
    b.layout("parent-and-first-child",
        r#"<div class=test data-offset-y=40 data-expected-height=10><div style="margin-top:40px;height:10px" data-offset-y=40></div></div>"#);
    b.layout("border-separates-parent-and-child",
        r#"<div class=test style="border-top:1px solid black" data-offset-y=0 data-expected-height=51><div style="margin-top:40px;height:10px" data-offset-y=41></div></div>"#);
    b.layout("padding-separates-parent-and-child",
        r#"<div class=test style="padding-top:10px" data-offset-y=0 data-expected-height=60><div style="margin-top:40px;height:10px" data-offset-y=50></div></div>"#);
    b.layout("empty-block-collapses-through",
        r#"<div class=test><div style="height:10px"></div><div style="margin-top:20px;margin-bottom:30px"></div><div style="height:10px" data-offset-y=40></div></div>"#);
    b.layout("overflow-hidden-parent-keeps-margin",
        r#"<div class=test style="overflow:hidden" data-offset-y=0 data-expected-height=50><div style="margin-top:40px;height:10px" data-offset-y=40></div></div>"#);
    b.reftest("siblings-take-larger-margin",
        r#"<div style="width:100px;height:50px;background:green;margin-bottom:50px"></div><div style="width:100px;height:50px;background:green;margin-top:25px"></div>"#,
        r#"<div style="position:absolute;top:0;width:100px;height:50px;background:green"></div><div style="position:absolute;top:100px;width:100px;height:50px;background:green"></div>"#);
    b.layout("absolute-margins-do-not-collapse",
        r#"<div class=test style="position:relative;margin-top:30px" data-offset-y=30><div style="position:absolute;margin-top:20px;width:10px;height:10px" data-offset-y=20></div></div>"#);
}

fn floats(b: &mut Builder) {
    b.module("CSS2/floats");
    b.layout("left-and-right",
        r#"<div class=test style="width:300px;height:50px"><div style="float:left;width:100px;height:50px" data-offset-x=0></div><div style="float:right;width:100px;height:50px" data-offset-x=200></div></div>"#);
    b.layout("lefts-stack-in-a-row",
        r#"<div class=test style="width:300px"><div style="float:left;width:50px;height:50px" data-offset-x=0></div><div style="float:left;width:50px;height:50px" data-offset-x=50></div><div style="float:left;width:50px;height:50px" data-offset-x=100 data-offset-y=0></div></div>"#);
    b.layout("wraps-when-row-is-full",
        r#"<div class=test style="width:120px"><div style="float:left;width:50px;height:50px"></div><div style="float:left;width:50px;height:50px" data-offset-x=50></div><div style="float:left;width:50px;height:50px" data-offset-x=0 data-offset-y=50></div></div>"#);
    b.reftest("right-float-at-right-edge",
        r#"<div style="width:200px"><div style="float:right;width:100px;height:100px;background:green"></div></div>"#,
        r#"<div style="margin-left:100px;width:100px;height:100px;background:green"></div>"#);
    b.layout("clear-both-moves-below",
        r#"<div class=test><div style="float:left;width:100px;height:80px"></div><div style="clear:both;height:10px" data-offset-y=80></div></div>"#);
    b.layout("new-formatting-context-avoids-float",
        r#"<div class=test style="width:300px"><div style="float:left;width:100px;height:100px"></div><div style="overflow:hidden;height:20px" data-offset-x=100 data-expected-width=200></div></div>"#);
    b.harness("float-shrinks-to-fit", r#"<div style="width:300px"><span id=f style="float:left"><div style="width:70px;height:10px"></div></span></div>
<script>
test(function () { assert_equals(document.getElementById('f').offsetWidth, 70); }, 'a float is as wide as its content');
test(function () { assert_equals(getComputedStyle(document.getElementById('f')).display, 'block'); }, 'a floated span is blockified');
</script>"#);
    b.layout("line-box-shortened-by-float",
        r#"<div class=test style="width:200px;font:20px/1 Ahem"><div style="float:left;width:100px;height:20px"></div><span data-offset-x=100 data-offset-y=0 data-expected-width=40>XX</span></div>"#);
    b.same_as("float-not-counted-in-parent-height", "green-100",
        r#"<div style="background:red;width:100px"><div style="float:left;width:100px;height:100px;background:green"></div></div>"#);
    b.layout("overflow-hidden-contains-float",
        r#"<div class=test style="overflow:hidden" data-expected-height=80><div style="float:left;width:10px;height:80px"></div></div>"#);
}

fn positioning(b: &mut Builder) {
    b.module("CSS2/positioning");
    b.layout("absolute-top-left-from-padding-edge",
        r#"<div class=test style="position:relative;width:300px;height:300px;border:5px solid black"><div style="position:absolute;top:20px;left:30px;width:10px;height:10px" data-offset-x=30 data-offset-y=20></div></div>"#);
    b.layout("absolute-right-bottom",
        r#"<div class=test style="position:relative;width:300px;height:200px"><div style="position:absolute;right:10px;bottom:20px;width:50px;height:40px" data-offset-x=240 data-offset-y=140></div></div>"#);
    b.layout("absolute-left-right-stretch",
        r#"<div class=test style="position:relative;width:300px;height:100px"><div style="position:absolute;left:10px;right:20px;height:10px" data-offset-x=10 data-expected-width=270></div></div>"#);
    b.layout("relative-offset",
        r#"<div class=test style="position:relative;top:10px;left:20px;width:50px;height:50px" data-offset-x=20 data-offset-y=10></div>"#);
    b.same_as("fixed-at-viewport-origin", "green-100",
        r#"<div style="height:300px"></div><div style="position:fixed;top:0;left:0;width:100px;height:100px;background:green"></div>"#);
    b.same_as("z-index-orders-siblings", "green-100",
        r#"<div style="position:absolute;top:0;left:0;width:100px;height:100px;background:green;z-index:2"></div><div style="position:absolute;top:0;left:0;width:100px;height:100px;background:red;z-index:1"></div>"#);
    b.reftest("relative-shifts-painting",
        r#"<div style="position:relative;left:100px;top:50px;width:100px;height:100px;background:green"></div>"#,
        r#"<div style="position:absolute;left:100px;top:50px;width:100px;height:100px;background:green"></div>"#);
    b.harness("absolute-shrinks-to-fit", r#"<div style="position:relative;width:300px;height:100px"><div id=a style="position:absolute;left:0;top:0"><div style="width:80px;height:10px"></div></div></div>
<script>
test(function () { assert_equals(document.getElementById('a').offsetWidth, 80); }, 'auto width shrinks to the content');
</script>"#);
    b.harness("offset-parent-rules", r#"<div id=rel style="position:relative"><div id=a style="position:absolute"></div><div id=s></div></div>
<div><div id=b></div></div><div id=f style="position:fixed"></div><div id=n style="display:none"><div id=nn></div></div>
<script>
function byId(id) { return document.getElementById(id); }
test(function () { assert_equals(byId('a').offsetParent, byId('rel')); assert_equals(byId('s').offsetParent, byId('rel')); }, 'the positioned ancestor');
test(function () { assert_equals(byId('b').offsetParent, document.body); }, 'the body when no ancestor is positioned');
test(function () { assert_equals(byId('f').offsetParent, null); }, 'none for fixed');
test(function () { assert_equals(byId('n').offsetParent, null); assert_equals(byId('nn').offsetParent, null); }, 'none without a box');
test(function () { assert_equals(document.body.offsetParent, null); assert_equals(document.documentElement.offsetParent, null); }, 'none for html and body');
</script>"#);
    b.layout("absolute-auto-margins-center",
        r#"<div class=test style="position:relative;width:300px;height:100px"><div style="position:absolute;left:0;right:0;width:100px;height:10px;margin:0 auto" data-offset-x=100></div></div>"#);
}

fn normal_flow(b: &mut Builder) {
    b.module("CSS2/normal-flow");
    b.layout("blocks-stack",
        r#"<div class=test data-expected-height=60><div style="height:10px"></div><div style="height:20px" data-offset-y=10></div><div style="height:30px" data-offset-y=30></div></div>"#);
    b.harness("percentage-width", r#"<div style="width:400px"><div id=a style="width:25%"></div><div id=b style="width:50%;padding:0 10px"></div></div>
<script>
test(function () { assert_equals(document.getElementById('a').offsetWidth, 100); }, 'a percentage of the containing block');
test(function () { assert_equals(document.getElementById('b').offsetWidth, 220); }, 'padding adds to a percentage width');
</script>"#);
    b.layout("inline-block-shrinks-to-fit",
        r#"<div class=test><div style="display:inline-block" data-expected-width=60><div style="width:60px;height:10px"></div></div></div>"#);
    b.layout("ahem-inline-block",
        r#"<div class=test><div style="display:inline-block;font:20px/1 Ahem" data-expected-width=80 data-expected-height=20>XXXX</div></div>"#);
    b.same_as("ahem-glyph-is-a-square", "green-100", r#"<div style="font:100px/1 Ahem;color:green">X</div>"#);
    b.layout("line-height-number",
        r#"<div class=test style="font:20px/2 Ahem" data-expected-height=40>X</div>"#);
    b.layout("inline-blocks-side-by-side",
        r#"<div class=test style="font-size:0"><div style="display:inline-block;width:50px;height:50px"></div><div style="display:inline-block;width:50px;height:50px" data-offset-x=50 data-offset-y=0></div></div>"#);
    b.same_as("display-none-takes-no-space", "green-100",
        r#"<div style="display:none;width:100px;height:100px;background:red"></div><div style="width:100px;height:100px;background:green"></div>"#);
    b.layout("percentage-height-of-definite-height",
        r#"<div style="height:200px"><div class=test style="height:50%" data-expected-height=100></div></div>"#);
    b.harness("percentage-height-of-auto-height", r#"<div><div id=t style="height:50%"><div style="height:10px"></div></div></div>
<script>
test(function () { assert_equals(document.getElementById('t').offsetHeight, 10); }, 'a percentage of an auto height behaves as auto');
</script>"#);
}

fn cascade(b: &mut Builder) {
    b.module("css-cascade");
    b.same_as("important-beats-specificity", "green-100",
        r#"<style>#t { background: red } div { background: green !important }</style><div id=t style="width:100px;height:100px"></div>"#);
    b.same_as("id-beats-class-and-type", "green-100",
        r#"<style>#t { background: green } .c { background: red } div { background: red }</style><div id=t class=c style="width:100px;height:100px"></div>"#);
    b.same_as("later-rule-wins", "green-100",
        r#"<style>.a { background: red } .b { background: green }</style><div class="b a" style="width:100px;height:100px"></div>"#);
    b.harness("inherit-keyword", r#"<div style="color:rgb(0,128,0);padding-left:7px"><div id=c style="color:inherit;padding-left:inherit"></div></div>
<script>
test(function () { assert_equals(getComputedStyle(document.getElementById('c')).color, 'rgb(0, 128, 0)'); }, 'inherit on an inherited property');
test(function () { assert_equals(getComputedStyle(document.getElementById('c')).paddingLeft, '7px'); }, 'inherit on a non-inherited property');
</script>"#);
    b.harness("initial-keyword", r#"<div style="color:rgb(0,0,255)"><div id=t style="color:initial;display:initial"></div></div>
<script>
test(function () { assert_equals(getComputedStyle(document.getElementById('t')).color, 'rgb(0, 0, 0)'); }, 'color: initial');
test(function () { assert_equals(getComputedStyle(document.getElementById('t')).display, 'inline'); }, 'display: initial is inline');
</script>"#);
    b.harness("unset-keyword", r#"<div style="color:rgb(0,0,255);margin-left:9px"><div id=t style="color:unset;margin-left:unset"></div></div>
<script>
test(function () { assert_equals(getComputedStyle(document.getElementById('t')).color, 'rgb(0, 0, 255)'); }, 'unset inherits an inherited property');
test(function () { assert_equals(getComputedStyle(document.getElementById('t')).marginLeft, '0px'); }, 'unset resets a non-inherited property');
</script>"#);
    b.harness("inline-style-and-important", r#"<style>#a { width: 10px } #b { width: 10px !important }</style>
<div id=a style="width:20px"></div><div id=b style="width:20px"></div>
<script>
test(function () { assert_equals(getComputedStyle(document.getElementById('a')).width, '20px'); }, 'inline style beats a style sheet');
test(function () { assert_equals(getComputedStyle(document.getElementById('b')).width, '10px'); }, 'an important rule beats inline style');
</script>"#);
    b.same_as("inherited-color-paints-text", "green-100",
        r#"<div style="color:green"><div style="font:100px/1 Ahem">X</div></div>"#);
    b.harness("cascade-keywords-supported", r#"<script>
test(function () { assert_true(CSS.supports('color', 'inherit')); assert_true(CSS.supports('width', 'unset')); }, 'CSS 2 and level 3 keywords');
test(function () { assert_true(CSS.supports('color', 'revert')); }, 'revert');
test(function () { assert_true(CSS.supports('color', 'revert-layer')); }, 'revert-layer');
</script>"#);
    b.harness("layer-order", r#"<style>
@layer a, b;
@layer b { #t { color: rgb(0, 128, 0) } }
@layer a { #t { color: rgb(255, 0, 0) } }
</style>
<div id=t></div>
<script>
test(function () { assert_equals(getComputedStyle(document.getElementById('t')).color, 'rgb(0, 128, 0)'); }, 'a later layer wins');
</script>"#);
}

fn selectors(b: &mut Builder) {
    b.module("css-selectors");
    const ROWS: &str = r#"<div class=c><div></div><div></div><div></div><div></div></div>"#;
    let rows = |rules: &str| format!("<style>.c {{ width: 100px }} .c > div {{ height: 25px; background: red }} {rules}</style>{ROWS}");
    b.same_as("nth-child", "green-100", &rows(".c > div:nth-child(2n+1) { background: green } .c > div:nth-child(even) { background: green }"));
    b.same_as("not", "green-100", &rows(".c > div:not(.x) { background: green }"));
    b.same_as("first-and-last-child", "green-100",
        &rows(".c > div:first-child, .c > div:last-child, .c > div:nth-child(2), .c > div:nth-last-child(2) { background: green }"));
    b.same_as("attribute-substrings", "green-100",
        r#"<style>div { width: 100px; height: 100px; background: red } [data-x^="ab"][data-x$="bc"][data-x*="b"][data-x~="abc"] { background: green }</style><div data-x="abc"></div>"#);
    b.same_as("sibling-combinators", "green-100",
        r#"<style>.s { width: 100px; height: 50px; background: red } .a + .b, .a ~ .c { background: green } .a { background: green }</style><div class="s a" style="height:40px"></div><div class="s b" style="height:30px"></div><div class="s c" style="height:30px"></div>"#);
    b.same_as("where-has-no-specificity", "green-100",
        r#"<style>div:where(#x) { background: red } .a { background: green } :is(#x, .nope) { width: 100px; height: 100px }</style><div id=x class=a></div>"#);
    b.harness("matches-and-closest", r#"<ul id=list><li>a</li><li id=two class=item>b</li><li>c</li></ul>
<script>
var two = document.getElementById('two');
test(function () { assert_true(two.matches(':nth-child(2)')); assert_false(two.matches(':first-child')); }, 'structural pseudo-classes in matches()');
test(function () { assert_equals(two.closest('ul'), document.getElementById('list')); }, 'closest()');
test(function () { assert_equals(document.querySelectorAll('#list > li:not(.item)').length, 2); }, ':not() in querySelectorAll()');
</script>"#);
    b.harness("root-and-empty", r#"<div id=e></div><div id=t>x</div><div id=c><!-- comment --></div>
<script>
test(function () { assert_true(document.documentElement.matches(':root')); }, ':root is the html element');
test(function () { assert_true(document.getElementById('e').matches(':empty')); assert_false(document.getElementById('t').matches(':empty')); }, ':empty');
test(function () { assert_true(document.getElementById('c').matches(':empty')); }, 'comments do not count against :empty');
</script>"#);
    b.harness("has-relational", r#"<style>.p:has(> .child) { color: rgb(0, 128, 0) }</style>
<div class=p id=yes><span class=child></span></div><div class=p id=no><span></span></div>
<script>
test(function () { assert_equals(getComputedStyle(document.getElementById('yes')).color, 'rgb(0, 128, 0)'); }, ':has() matches a parent');
test(function () { assert_equals(getComputedStyle(document.getElementById('no')).color, 'rgb(0, 0, 0)'); }, ':has() does not match without the child');
</script>"#);
    b.harness("supports-selector", r#"<script>
test(function () { assert_true(CSS.supports('selector(:nth-child(2n+1))')); }, 'a known selector');
test(function () { assert_false(CSS.supports('selector(:no-such-pseudo)')); }, 'an unknown pseudo-class');
test(function () { assert_true(CSS.supports('selector(:has(> a))')); }, ':has()');
</script>"#);
}

fn values(b: &mut Builder) {
    b.module("css-values");
    b.harness("calc-computed-width", r#"<div style="width:400px"><div id=t style="width:calc(100px + 10%)"></div></div>
<script>
test(function () { assert_equals(getComputedStyle(document.getElementById('t')).width, '140px'); }, 'calc() mixes lengths and percentages');
test(function () { assert_true(CSS.supports('width', 'calc(1px + 2%)')); assert_false(CSS.supports('width', 'calc(1px + )')); }, 'calc() parsing');
</script>"#);
    b.layout("calc-layout",
        r#"<div style="width:400px"><div class=test style="width:calc(50% - 20px);height:calc(10px * 3)" data-expected-width=180 data-expected-height=30></div></div>"#);
    b.harness("em-units", r#"<div id=t style="font-size:20px;width:5em;height:1em"></div>
<script>
test(function () { var t = document.getElementById('t'); assert_equals(t.offsetWidth, 100); assert_equals(t.offsetHeight, 20); }, 'em is the font size');
test(function () { assert_equals(getComputedStyle(document.getElementById('t')).width, '100px'); }, 'em computes to px');
</script>"#);
    b.layout("rem-units",
        r#"<style>html { font-size: 10px }</style><div class=test style="font-size:30px;width:10rem;height:2rem" data-expected-width=100 data-expected-height=20></div>"#);
    b.harness("viewport-units", r#"<div id=t style="width:10vw;height:10vh;margin-left:10vmin"></div>
<script>
test(function () { var t = document.getElementById('t'); assert_equals(t.offsetWidth, 80); assert_equals(t.offsetHeight, 60); }, 'vw and vh in an 800 x 600 viewport');
test(function () { assert_equals(getComputedStyle(document.getElementById('t')).marginLeft, '60px'); }, 'vmin');
</script>"#);
    b.harness("length-units-supported", r#"<script>
test(function () { assert_true(CSS.supports('width', '10vmax')); assert_true(CSS.supports('width', '2ch')); assert_true(CSS.supports('width', '1ex')); }, 'relative units');
test(function () { assert_true(CSS.supports('width', '1Q')); assert_true(CSS.supports('width', '1in')); }, 'absolute units');
test(function () { assert_true(CSS.supports('width', '0')); assert_false(CSS.supports('width', '10')); assert_false(CSS.supports('width', '1foo')); }, 'unitless numbers');
</script>"#);
    b.harness("min-max-functions", r#"<div style="width:400px"><div id=a style="width:min(100px, 50%)"></div><div id=b style="width:max(10px, 5%)"></div></div>
<script>
test(function () { assert_equals(getComputedStyle(document.getElementById('a')).width, '100px'); }, 'min()');
test(function () { assert_equals(getComputedStyle(document.getElementById('b')).width, '20px'); }, 'max()');
</script>"#);
    b.harness("clamp-function", r#"<div id=t style="width:clamp(50px, 10%, 200px)"></div><div id=u style="width:clamp(50px, 1%, 200px)"></div>
<script>
test(function () { assert_equals(document.getElementById('t').offsetWidth, 80); }, 'the preferred value');
test(function () { assert_equals(document.getElementById('u').offsetWidth, 50); }, 'the minimum');
</script>"#);
    b.harness("custom-properties", r#"<div id=t style="--w: 30px; width: var(--w); height: var(--missing, 12px)"></div>
<div style="color:rgb(0,0,255)"><div id=bad style="--c: 10px; color: var(--c)"></div></div>
<script>
var cs = getComputedStyle(document.getElementById('t'));
test(function () { assert_equals(cs.width, '30px'); }, 'var() substitutes');
test(function () { assert_equals(cs.height, '12px'); }, 'var() falls back');
test(function () { assert_equals(getComputedStyle(document.getElementById('bad')).color, 'rgb(0, 0, 255)'); }, 'invalid at computed-value time acts as unset');
</script>"#);
    b.reftest("calc-in-margin-and-size",
        r#"<div style="margin-left:calc(25% - 100px);width:calc(200px / 2);height:calc(10px * 10);background:green"></div>"#,
        r#"<div style="position:absolute;left:100px;width:100px;height:100px;background:green"></div>"#);
}
