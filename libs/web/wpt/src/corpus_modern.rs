//! The built-in corpus, part two: sizing, flexbox, grid, display, color,
//! backgrounds, transforms, positioned layout and tables.
use crate::corpus_core::Builder;

pub(crate) fn add(b: &mut Builder) {
    sizing(b);
    flexbox(b);
    grid(b);
    display(b);
    color(b);
    backgrounds(b);
    transforms(b);
    position(b);
    tables(b);
}

/// `n` copies of `s`.
fn times(s: &str, n: usize) -> String {
    s.repeat(n)
}

fn sizing(b: &mut Builder) {
    b.module("css-sizing");
    b.layout("min-content-width", r#"<div class=test style="width:min-content;font:20px/1 Ahem" data-expected-width=60>XX XXX</div>"#);
    b.layout("max-content-width", r#"<div class=test style="width:max-content;font:20px/1 Ahem" data-expected-width=120 data-expected-height=20>XX XXX</div>"#);
    b.same_as("fit-content-width", "green-100",
        r#"<div style="width:fit-content;height:100px;background:green"><div style="width:100px"></div></div>"#);
    b.same_as("aspect-ratio-sets-height", "green-100", r#"<div style="width:100px;aspect-ratio:1;background:green"></div>"#);
    b.same_as("min-height-with-border-box", "green-100",
        r#"<div style="box-sizing:border-box;width:100px;height:0;min-height:100px;padding-top:20px;background:green"></div>"#);
    b.harness("aspect-ratio-computed", r#"<div id=t style="aspect-ratio:2/1"></div><div id=u></div>
<script>
test(function () { assert_equals(getComputedStyle(document.getElementById('t')).aspectRatio, '2 / 1'); }, 'a ratio');
test(function () { assert_equals(getComputedStyle(document.getElementById('u')).aspectRatio, 'auto'); }, 'the initial value');
</script>"#);
    b.harness("sizing-keywords-parse", r#"<div id=target></div>
<script src=/css/support/parsing-testcommon.js></script>
<script>
test_valid_value('width', 'min-content');
test_valid_value('width', 'max-content');
test_valid_value('width', 'fit-content');
test_invalid_value('width', '-10px');
test_invalid_value('width', 'min-content max-content');
</script>"#);
    b.same_as("max-height-caps-height", "green-100", r#"<div style="width:100px;height:300px;max-height:100px;background:green"></div>"#);
}

fn flexbox(b: &mut Builder) {
    b.module("css-flexbox");
    b.same_as("equal-flex-grow", "green-200x100",
        r#"<div style="display:flex;width:200px;height:100px;background:red"><div style="flex:1;background:green"></div><div style="flex:1;background:green"></div></div>"#);
    b.layout("flex-basis-plus-grow",
        r#"<div class=test style="display:flex;width:300px"><div style="flex:1 1 50px;height:10px" data-expected-width=125></div><div style="flex:1 1 100px;height:10px" data-expected-width=175 data-offset-x=125></div></div>"#);
    b.layout("flex-shrink",
        r#"<div class=test style="display:flex;width:300px"><div style="width:200px;height:10px" data-expected-width=150></div><div style="width:200px;height:10px" data-expected-width=150 data-offset-x=150></div></div>"#);
    b.reftest("justify-content-center",
        r#"<div style="display:flex;justify-content:center;width:300px"><div style="width:100px;height:100px;background:green"></div></div>"#,
        r#"<div style="margin-left:100px;width:100px;height:100px;background:green"></div>"#);
    b.reftest("justify-content-space-between",
        r#"<div style="display:flex;justify-content:space-between;width:300px;height:50px"><div style="width:50px;background:green"></div><div style="width:50px;background:green"></div><div style="width:50px;background:green"></div></div>"#,
        r#"<div style="position:absolute;left:0;width:50px;height:50px;background:green"></div><div style="position:absolute;left:125px;width:50px;height:50px;background:green"></div><div style="position:absolute;left:250px;width:50px;height:50px;background:green"></div>"#);
    b.reftest("align-items-center",
        r#"<div style="display:flex;align-items:center;width:100px;height:300px"><div style="width:100px;height:100px;background:green"></div></div>"#,
        r#"<div style="position:absolute;top:100px;width:100px;height:100px;background:green"></div>"#);
    b.reftest("column-reverse-starts-at-bottom",
        r#"<div style="display:flex;flex-direction:column-reverse;width:100px;height:200px"><div style="height:100px;background:green"></div></div>"#,
        r#"<div style="position:absolute;top:100px;width:100px;height:100px;background:green"></div>"#);
    b.layout("flex-wrap",
        r#"<div class=test style="display:flex;flex-wrap:wrap;width:300px"><div style="width:120px;height:30px"></div><div style="width:120px;height:30px" data-offset-x=120></div><div style="width:120px;height:30px" data-offset-x=0 data-offset-y=30></div></div>"#);
    b.reftest("order-reorders-items",
        r#"<div style="display:flex"><div style="order:2;width:100px;height:100px;background:green"></div><div style="order:1;width:100px;height:100px;background:blue"></div></div>"#,
        r#"<div style="position:absolute;left:0;width:100px;height:100px;background:blue"></div><div style="position:absolute;left:100px;width:100px;height:100px;background:green"></div>"#);
    b.same_as("align-self-stretch", "green-100",
        r#"<div style="display:flex;width:100px;height:100px"><div style="width:100px;background:green"></div></div>"#);
    b.harness("flex-shorthand", r#"<div id=t></div>
<script>
var s = document.getElementById('t').style;
function expands(value, grow, shrink, basis) {
  test(function () {
    s.flex = value;
    assert_equals(s.flexGrow, grow, 'flex-grow'); assert_equals(s.flexShrink, shrink, 'flex-shrink'); assert_equals(s.flexBasis, basis, 'flex-basis');
  }, 'flex: ' + value);
}
expands('1', '1', '1', '0%');
expands('none', '0', '0', 'auto');
expands('auto', '1', '1', 'auto');
expands('2 3 10px', '2', '3', '10px');
</script>"#);
    b.reftest("gap-between-items",
        r#"<div style="display:flex;gap:10px"><div style="width:45px;height:100px;background:green"></div><div style="width:45px;height:100px;background:green"></div></div>"#,
        r#"<div style="position:absolute;left:0;width:45px;height:100px;background:green"></div><div style="position:absolute;left:55px;width:45px;height:100px;background:green"></div>"#);
}

fn grid(b: &mut Builder) {
    b.module("css-grid");
    b.layout("fixed-tracks",
        r#"<div class=test style="display:grid;grid-template-columns:100px 200px"><div style="height:10px" data-expected-width=100></div><div style="height:10px" data-offset-x=100 data-expected-width=200></div></div>"#);
    b.layout("fr-tracks",
        r#"<div class=test style="display:grid;width:300px;grid-template-columns:1fr 2fr"><div style="height:10px" data-expected-width=100></div><div style="height:10px" data-offset-x=100 data-expected-width=200></div></div>"#);
    let cell = r#"<div style="background:green"></div>"#;
    b.reftest("gap-between-tracks",
        &format!(r#"<div style="display:grid;grid-template-columns:45px 45px;grid-auto-rows:45px;gap:10px">{}</div>"#, times(cell, 4)),
        r#"<div style="position:absolute;left:0;top:0;width:45px;height:45px;background:green"></div><div style="position:absolute;left:55px;top:0;width:45px;height:45px;background:green"></div><div style="position:absolute;left:0;top:55px;width:45px;height:45px;background:green"></div><div style="position:absolute;left:55px;top:55px;width:45px;height:45px;background:green"></div>"#);
    b.layout("explicit-placement",
        r#"<div class=test style="display:grid;grid-template-columns:50px 50px 50px;grid-template-rows:20px 20px"><div style="grid-column:2 / 3;grid-row:2" data-offset-x=50 data-offset-y=20 data-expected-width=50 data-expected-height=20></div></div>"#);
    b.same_as("span-two-columns", "green-100",
        r#"<div style="display:grid;grid-template-columns:50px 50px"><div style="grid-column:span 2;height:100px;background:green"></div></div>"#);
    b.layout("auto-rows-fit-content",
        r#"<div class=test style="display:grid;grid-template-columns:50px 50px"><div style="height:30px"></div><div data-expected-height=30></div><div style="height:20px" data-offset-y=30></div></div>"#);
    b.harness("repeat-computed", r#"<div id=t style="display:grid;grid-template-columns:repeat(3, 50px)"></div>
<script>
test(function () { assert_equals(getComputedStyle(document.getElementById('t')).gridTemplateColumns, '50px 50px 50px'); }, 'repeat() expands');
</script>"#);
    b.harness("template-columns-computed", r#"<div id=a style="display:grid;grid-template-columns:100px 200px"></div>
<div id=b style="display:grid;width:400px;grid-template-columns:1fr 3fr"></div>
<script>
test(function () { assert_equals(getComputedStyle(document.getElementById('a')).gridTemplateColumns, '100px 200px'); }, 'fixed tracks');
test(function () { assert_equals(getComputedStyle(document.getElementById('b')).gridTemplateColumns, '100px 300px'); }, 'fr tracks resolve to their used size');
</script>"#);
    b.same_as("two-by-two", "green-100",
        &format!(r#"<div style="display:grid;grid-template-columns:50px 50px;grid-template-rows:50px 50px">{}</div>"#, times(cell, 4)));
    b.reftest("justify-items-center",
        r#"<div style="display:grid;grid-template-columns:100px;justify-items:center"><div style="width:50px;height:50px;background:green"></div></div>"#,
        r#"<div style="position:absolute;left:25px;width:50px;height:50px;background:green"></div>"#);
}

fn display(b: &mut Builder) {
    b.module("css-display");
    b.harness("computed-display-values", r#"<div id=host></div>
<script>
['block', 'inline-block', 'flex', 'grid', 'none', 'contents', 'flow-root', 'list-item', 'inline-flex', 'table'].forEach(function (v) {
  test(function () {
    var d = document.createElement('div');
    d.style.display = v;
    document.getElementById('host').appendChild(d);
    assert_equals(getComputedStyle(d).display, v);
  }, 'display: ' + v);
});
</script>"#);
    b.same_as("contents-drops-the-box", "green-100",
        r#"<div style="display:contents;background:red;border:10px solid red"><div style="width:100px;height:100px;background:green"></div></div>"#);
    b.harness("none-has-no-geometry", r#"<div id=t style="display:none;width:100px;height:100px"></div>
<script>
test(function () { var t = document.getElementById('t'); assert_equals(t.offsetWidth, 0); assert_equals(t.offsetHeight, 0); }, 'offset sizes are zero');
test(function () { assert_equals(document.getElementById('t').getBoundingClientRect().width, 0); }, 'the bounding rect is empty');
</script>"#);
    b.harness("two-value-syntax", r#"<script>
test(function () { assert_true(CSS.supports('display', 'block flow')); assert_true(CSS.supports('display', 'inline flow-root')); }, 'outer and inner');
test(function () { assert_false(CSS.supports('display', 'block block')); assert_false(CSS.supports('display', 'bogus')); }, 'invalid pairs');
</script>"#);
    b.same_as("flow-root-contains-floats", "green-100",
        r#"<div style="display:flow-root;background:green;width:100px"><div style="float:left;width:100px;height:100px"></div></div>"#);
    b.harness("blockification", r#"<span id=a style="position:absolute;display:inline-block"></span>
<div style="display:flex"><span id=b></span></div>
<div style="display:grid"><span id=c style="display:inline-flex"></span></div>
<script>
function display(id) { return getComputedStyle(document.getElementById(id)).display; }
test(function () { assert_equals(display('a'), 'block'); }, 'absolute positioning blockifies');
test(function () { assert_equals(display('b'), 'block'); }, 'a flex item is blockified');
test(function () { assert_equals(display('c'), 'flex'); }, 'a grid item inline-flex becomes flex');
</script>"#);
}

fn color(b: &mut Builder) {
    b.module("css-color");
    let computes = |name: &str, cases: &[(&str, &str)]| {
        let mut s = String::from("<div id=t></div>\n<script>\nvar t = document.getElementById('t');\n");
        for (input, out) in cases {
            s.push_str(&format!(
                "test(function () {{ t.style.color = ''; t.style.color = '{input}'; assert_equals(getComputedStyle(t).color, '{out}'); }}, '{name}: {input}');\n"
            ));
        }
        s + "</script>"
    };
    b.harness("hex-colors", &computes("hex", &[("#00ff00", "rgb(0, 255, 0)"), ("#0f0", "rgb(0, 255, 0)"), ("#123", "rgb(17, 34, 51)")]));
    b.harness("rgba-colors", &computes("alpha", &[("rgba(0, 0, 255, 0.5)", "rgba(0, 0, 255, 0.5)"), ("rgb(0 0 255 / 50%)", "rgba(0, 0, 255, 0.5)"), ("rgba(0, 0, 255, 1)", "rgb(0, 0, 255)")]));
    b.harness("hsl-colors", &computes("hsl", &[("hsl(120, 100%, 25%)", "rgb(0, 128, 0)"), ("hsl(0 100% 50%)", "rgb(255, 0, 0)")]));
    b.harness("named-colors", &computes("named", &[("rebeccapurple", "rgb(102, 51, 153)"), ("ORANGE", "rgb(255, 165, 0)"), ("green", "rgb(0, 128, 0)")]));
    b.reftest("opacity-applies-to-the-group",
        r#"<div style="opacity:0.5"><div style="width:100px;height:100px;background:green"></div><div style="position:relative;margin-top:-100px;width:100px;height:100px;background:green"></div></div>"#,
        r#"<div style="opacity:0.5;width:100px;height:100px;background:green"></div>"#);
    b.same_as("border-uses-currentcolor", "green-100", r#"<div style="color:green;width:0;height:0;border:50px solid"></div>"#);
    b.harness("transparent", r#"<div id=a style="background-color:transparent"></div><div id=b></div>
<script>
test(function () { assert_equals(getComputedStyle(document.getElementById('a')).backgroundColor, 'rgba(0, 0, 0, 0)'); }, 'transparent');
test(function () { assert_equals(getComputedStyle(document.getElementById('b')).backgroundColor, 'rgba(0, 0, 0, 0)'); }, 'the initial background color');
</script>"#);
    b.same_as("eight-digit-hex", "green-100", r#"<div style="width:100px;height:100px;background:#008000ff"></div>"#);
}

fn backgrounds(b: &mut Builder) {
    b.module("css-backgrounds");
    b.same_as("background-under-border", "green-100",
        r#"<div style="width:50px;height:50px;border:25px solid transparent;background:green"></div>"#);
    b.same_as("background-clip-content-box", "green-100",
        r#"<div style="width:100px;height:100px;background:green"><div style="width:0;height:0;padding:25px;border:25px solid transparent;background:red;background-clip:content-box"></div></div>"#);
    b.differs("border-radius-rounds-corners", "green-100", r#"<div style="width:100px;height:100px;background:green;border-radius:50%"></div>"#);
    b.same_as("gradient-with-one-color", "green-100",
        r#"<div style="width:100px;height:100px;background:linear-gradient(green, green)"></div>"#);
    b.harness("background-shorthand-sets-color", r#"<div id=t></div>
<script>
var s = document.getElementById('t').style;
test(function () { s.background = 'green'; assert_equals(s.backgroundColor, 'green'); }, 'a keyword color');
test(function () { s.background = 'rgb(1, 2, 3)'; assert_equals(s.backgroundColor, 'rgb(1, 2, 3)'); }, 'an rgb() color');
</script>"#);
    b.harness("border-radius-longhands", r#"<div id=a style="border-radius:10px"></div><div id=b style="border-radius:10px 20px"></div>
<script>
test(function () { assert_equals(getComputedStyle(document.getElementById('a')).borderTopLeftRadius, '10px'); }, 'one value');
test(function () { assert_equals(getComputedStyle(document.getElementById('b')).borderTopRightRadius, '20px'); }, 'two values');
</script>"#);
    b.same_as("box-shadow-offset", "green-200x100",
        r#"<div style="width:100px;height:100px;background:green;box-shadow:100px 0 0 green"></div>"#);
    b.harness("border-width-keywords", r#"<div id=thin style="border:thin solid"></div><div id=medium style="border:medium solid"></div><div id=thick style="border:thick solid"></div>
<script>
[['thin', '1px'], ['medium', '3px'], ['thick', '5px']].forEach(function (c) {
  test(function () { assert_equals(getComputedStyle(document.getElementById(c[0])).borderLeftWidth, c[1]); }, c[0]);
});
</script>"#);
}

fn transforms(b: &mut Builder) {
    b.module("css-transforms");
    b.reftest("translate",
        r#"<div style="transform:translate(100px, 50px);width:100px;height:100px;background:green"></div>"#,
        r#"<div style="position:absolute;left:100px;top:50px;width:100px;height:100px;background:green"></div>"#);
    b.same_as("scale-from-top-left", "green-100",
        r#"<div style="width:50px;height:50px;background:green;transform:scale(2);transform-origin:0 0"></div>"#);
    b.same_as("rotate-half-turn", "green-100",
        r#"<meta name=fuzzy content="0-2;0-400"><div style="width:100px;height:100px;background:green;transform:rotate(180deg)"></div>"#);
    b.harness("computed-matrix", r#"<div id=a style="transform:translate(10px, 20px)"></div><div id=b style="transform:scale(2)"></div><div id=c></div>
<script>
function tf(id) { return getComputedStyle(document.getElementById(id)).transform; }
test(function () { assert_equals(tf('a'), 'matrix(1, 0, 0, 1, 10, 20)'); }, 'translate');
test(function () { assert_equals(tf('b'), 'matrix(2, 0, 0, 2, 0, 0)'); }, 'scale');
test(function () { assert_equals(tf('c'), 'none'); }, 'the initial value');
</script>"#);
    b.layout("offsets-ignore-transforms",
        r#"<div class=test style="transform:translateX(50px);width:20px;height:20px" data-offset-x=0 data-offset-y=0 data-expected-width=20></div>"#);
    b.harness("transform-parsing", r#"<script>
test(function () { assert_true(CSS.supports('transform', 'rotate(45deg) translate(1px, 2px)')); }, 'a function list');
test(function () { assert_true(CSS.supports('transform', 'rotate(0)')); assert_false(CSS.supports('transform', 'rotate(45)')); }, 'unitless angles');
test(function () { assert_false(CSS.supports('transform', 'translate(1px,)')); }, 'a missing argument');
</script>"#);
}

fn position(b: &mut Builder) {
    b.module("css-position");
    b.reftest("sticky-at-rest",
        r#"<div style="position:sticky;top:0;margin-top:50px;width:100px;height:100px;background:green"></div>"#,
        r#"<div style="position:absolute;top:50px;width:100px;height:100px;background:green"></div>"#);
    b.layout("inset-shorthand",
        r#"<div class=test style="position:relative;width:300px;height:300px"><div style="position:absolute;inset:10px 20px" data-offset-x=20 data-offset-y=10 data-expected-width=260 data-expected-height=280></div></div>"#);
    b.harness("position-computed", r#"<div id=a></div><div id=b style="position:sticky;inset:5px"></div>
<script>
test(function () { assert_equals(getComputedStyle(document.getElementById('a')).position, 'static'); }, 'the initial value');
test(function () { assert_equals(getComputedStyle(document.getElementById('b')).position, 'sticky'); }, 'sticky');
test(function () { assert_equals(getComputedStyle(document.getElementById('b')).top, '5px'); }, 'inset sets top');
</script>"#);
    b.layout("transform-is-containing-block",
        r#"<div class=test style="margin-left:50px;transform:translateX(0);width:200px;height:100px"><div style="position:absolute;left:10px;top:5px;width:10px;height:10px" data-offset-x=10 data-offset-y=5></div></div>"#);
    b.layout("fixed-offsets-from-viewport",
        r#"<div style="position:relative;margin-left:100px;height:50px"><div class=test style="position:fixed;left:10px;top:20px;width:10px;height:10px" data-offset-x=10 data-offset-y=20></div></div>"#);
    b.same_as("later-sibling-paints-on-top", "green-100",
        r#"<div style="position:absolute;width:100px;height:100px;background:red"></div><div style="position:absolute;width:100px;height:100px;background:green"></div>"#);
}

fn tables(b: &mut Builder) {
    b.module("css-tables");
    b.layout("fixed-layout-equal-columns",
        r#"<table class=test style="table-layout:fixed;width:300px;border-spacing:0"><tr><td style="padding:0" data-expected-width=100></td><td style="padding:0" data-expected-width=100 data-offset-x=100></td><td style="padding:0" data-expected-width=100 data-offset-x=200></td></tr></table>"#);
    b.layout("border-spacing",
        r#"<table class=test style="border-spacing:10px" data-expected-width=130 data-expected-height=70><tr><td style="padding:0;width:50px;height:50px" data-offset-x=10 data-offset-y=10></td><td style="padding:0;width:50px;height:50px" data-offset-x=70></td></tr></table>"#);
    b.layout("row-height-is-tallest-cell",
        r#"<table class=test style="border-spacing:0"><tr><td style="padding:0;height:20px" data-expected-height=40></td><td style="padding:0;height:40px"></td></tr><tr><td style="padding:0;height:10px" data-offset-y=40></td></tr></table>"#);
    b.harness("table-display-values", r#"<table id=table><caption id=caption></caption><colgroup><col id=col></colgroup><thead id=thead><tr id=tr><td id=td></td></tr></thead></table>
<script>
[['table', 'table'], ['caption', 'table-caption'], ['col', 'table-column'], ['thead', 'table-header-group'], ['tr', 'table-row'], ['td', 'table-cell']].forEach(function (c) {
  test(function () { assert_equals(getComputedStyle(document.getElementById(c[0])).display, c[1]); }, c[0]);
});
</script>"#);
    let cell = r#"<td style="padding:0;width:50px;height:50px;background:green"></td>"#;
    b.same_as("cell-backgrounds", "green-100", &format!(r#"<table style="border-spacing:0"><tr>{cell}{cell}</tr><tr>{cell}{cell}</tr></table>"#));
    b.layout("colspan-spans-columns",
        r#"<table class=test style="border-spacing:0"><tr><td style="padding:0;width:40px;height:10px"></td><td style="padding:0;width:60px;height:10px"></td></tr><tr><td colspan=2 style="padding:0;height:10px" data-expected-width=100 data-offset-y=10></td></tr></table>"#);
    b.harness("border-collapse-computed", r#"<table id=a></table><table id=b style="border-collapse:collapse"><tr><td><div id=c></div></td></tr></table>
<script>
function bc(id) { return getComputedStyle(document.getElementById(id)).borderCollapse; }
test(function () { assert_equals(bc('a'), 'separate'); }, 'the initial value');
test(function () { assert_equals(bc('b'), 'collapse'); }, 'collapse');
test(function () { assert_equals(bc('c'), 'collapse'); }, 'it is inherited');
</script>"#);
    b.harness("auto-width-from-content", r#"<table id=t style="border-spacing:0"><tr><td style="padding:0"><div style="width:80px;height:10px"></div></td></tr></table>
<script>
test(function () { assert_equals(document.getElementById('t').offsetWidth, 80); }, 'an auto table is as wide as its content');
</script>"#);
}
