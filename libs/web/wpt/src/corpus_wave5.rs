#![forbid(unsafe_code)]

//! The built-in corpus, Wave 5: filter bounds, environment variables, color
//! schemes, registered properties, transforms, text spacing, shadows, clamping,
//! masks, blend modes and the appearance of form controls.
//! Each group names the specification for its expectations. Text references
//! use Ahem; blur references avoid depending on a particular approximation.
use crate::corpus_core::Builder;

pub(crate) fn add(b: &mut Builder) {
    filters(b);
    environment(b);
    color_scheme(b);
    registered(b);
    transforms_3d(b);
    individual_transforms(b);
    backface(b);
    will_change(b);
    letter_spacing(b);
    word_spacing(b);
    tab_size(b);
    text_shadow(b);
    line_clamp(b);
    masks(b);
    blend_modes(b);
    form_appearance(b);
}

/// One synchronous testharness test. Use CSS spelling for property names
/// so the accessor also works for registered custom properties.
fn harness(b: &mut Builder, name: &str, body: &str, js: &str) {
    b.harness(name, &format!(r#"{body}<script>
function cs(id, p) {{ return getComputedStyle(document.getElementById(id)).getPropertyValue(p); }}
function sup(p, v) {{ return CSS.supports(p, v); }}
test(function () {{ {js} }}, '{name}');
</script>"#));
}

/// Filter Effects 1 §5 and §6.1 (blur and drop-shadow); Filter Effects 2
/// §2 (backdrop-filter). Compare visible output in a small clip.
fn filters(b: &mut Builder) {
    b.module("filter-effects");
    let clipped = |filter: &str| format!(r#"<div style="width:24px;height:24px;overflow:hidden">
<div style="margin:8px;width:4px;height:4px;background:green;filter:{filter}"></div></div>"#);
    // Even at the centre, 16 opaque pixels times the normalized Gaussian
    // peak 1/(2πσ²) contribute less than half of one 8-bit channel step.
    b.same_as("w5-huge-blur-of-small-source", "blank", &clipped("blur(100000px)"));
    b.same_as("w5-chain-of-blurs-of-small-source", "blank", &clipped("blur(680px) blur(8px)"));
    b.reftest("w5-far-drop-shadows-leave-the-source",
        &clipped("drop-shadow(100000px 0 red) drop-shadow(0 -90000px blue) drop-shadow(5px 0 black)"),
        r#"<div style="position:absolute;left:8px;top:8px;width:4px;height:4px;background:green"></div>
<div style="position:absolute;left:13px;top:8px;width:4px;height:4px;background:black"></div>"#);

    // In the middle of an opaque two-colour backdrop the same Gaussian
    // blurs the edge as on an ordinary copy. Both colours continue well
    // beyond the sampled strip, so its boundary cannot affect the edge.
    let edge = |style: &str| format!(r#"<div style="position:absolute;left:0;top:0;width:80px;height:64px;background:white;{style}">
<div style="width:40px;height:64px;background:black"></div></div>"#);
    let backdrop = edge("");
    b.reftest("w5-moderate-backdrop-blur-of-a-straight-edge",
        &format!(r#"{backdrop}<div style="position:absolute;left:16px;top:24px;width:48px;height:16px;backdrop-filter:blur(3px)"></div>"#),
        &format!(r#"{backdrop}<div style="position:absolute;left:16px;top:24px;width:48px;height:16px;overflow:hidden">{}</div>"#,
            edge("left:-16px;top:-24px;filter:blur(3px)")));
}

/// CSS Environment Variables 1 §§2–3 and VirtualKeyboard API §5.
/// This viewport is rectangular and has no on-screen keyboard or overlays.
fn environment(b: &mut Builder) {
    b.module("css-env");
    for (name, inset) in [("w5-safe-area-insets", "safe-area-inset"), ("w5-safe-area-max-insets", "safe-area-max-inset")] {
        let mut style = String::from("padding:5px;");
        for side in ["top", "right", "bottom", "left"] {
            style.push_str(&format!("padding-{side}:env({inset}-{side}, 9px);"));
        }
        b.layout(name, &format!(r#"<div class=test style="width:12px;height:8px;{style}" data-expected-width=12 data-expected-height=8></div>"#));
    }
    b.layout("w5-keyboard-insets-without-keyboard", r#"<div class=test style="padding:5px;width:calc(20px + env(keyboard-inset-width, 9px));height:calc(10px + env(keyboard-inset-height, 9px));
padding:env(keyboard-inset-top, 1px) env(keyboard-inset-right, 2px) env(keyboard-inset-bottom, 3px) env(keyboard-inset-left, 4px)" data-expected-width=20 data-expected-height=10></div>"#);
    b.layout("w5-env-case-sensitive-name-and-nested-fallback",
        r#"<div class=test style="--gap:env(SAFE-AREA-INSET-LEFT, env(unknown-inset, 7px));width:calc(10px + var(--gap));height:8px" data-expected-width=17></div>"#);
    harness(b, "w5-env-missing-without-fallback-unsets-the-winner",
        r#"<div style="color:green"><div id=t style="color:red;color:env(missing);padding-top:7px;padding-top:env(missing)"></div></div>"#,
        "assert_equals(cs('t', 'color'), 'rgb(0, 128, 0)'); assert_equals(cs('t', 'padding-top'), '0px');");
}

/// CSS Color Adjustment 1 §2.2 (color-scheme) and CSS Color 5
/// (the light-dark() function). Each element supports a single scheme.
fn color_scheme(b: &mut Builder) {
    b.module("css-color-adjust");
    harness(b, "w5-color-scheme-inherited-by-child",
        r#"<div style="color-scheme:dark"><div id=t style="color:light-dark(red, green)"></div></div>"#,
        "assert_equals(cs('t', 'color-scheme'), 'dark'); assert_equals(cs('t', 'color'), 'rgb(0, 128, 0)');");
    b.same_as("w5-light-scheme-inside-dark", "green-100",
        r#"<div style="color-scheme:dark"><div style="color-scheme:light;width:100px;height:100px;background-color:light-dark(green, red)"></div></div>"#);
    harness(b, "w5-color-scheme-normal-and-supported-list", r#"<div id=t></div>"#,
        "assert_equals(cs('t', 'color-scheme'), 'normal'); assert_true(sup('color-scheme', 'only light')); assert_false(sup('color-scheme', 'normal dark'));");
}

/// CSS Properties and Values API 1 §§2–5: registration, computed-value
/// validation, @property descriptors, the JS API and syntax strings.
fn registered(b: &mut Builder) {
    b.module("css-properties-values-api");
    let length = "<style>@property --gap { syntax: '<length>'; inherits: false; initial-value: 7px }</style>";
    b.layout("w5-property-initial-value-reaches-layout", &format!(r#"{length}<div class=test style="width:var(--gap, 99px)" data-expected-width=7></div>"#));
    harness(b, "w5-property-inherits-false",
        &format!(r#"{length}<div id=p style="--gap:19px"><div id=c></div></div>"#),
        "assert_equals(cs('p', '--gap'), '19px'); assert_equals(cs('c', '--gap'), '7px');");
    b.reftest("w5-property-inherits-true", r#"<style>@property --ink { syntax:'<color>'; inherits:true; initial-value:blue }
.swatch { width:20px; height:10px; background:var(--ink, red) }</style>
<div style="--ink:green"><div class=swatch></div></div><div class=swatch></div>"#,
        r#"<div style="width:20px;height:10px;background:green"></div><div style="width:20px;height:10px;background:blue"></div>"#);
    b.layout("w5-property-bad-typed-value-wins-then-unsets",
        &format!(r#"{length}<div class=test style="--gap:23px;--gap:red;width:var(--gap, 50px)" data-expected-width=7></div>"#));
    // §2.2: a property that does not inherit starts from its initial value, also for a `var()` in
    // another custom property of the same element.
    harness(b, "w5-property-inherits-false-feeds-var-its-initial-value",
        r#"<style>@property --b { syntax:'<length>'; inherits:false; initial-value:10px }
.parent { --b:100px } .child { --a:var(--b); width:var(--a) } #k { --b:inherit }</style>
<div class=parent><div id=c class=child></div><div id=k class=child></div></div>"#,
        "assert_equals(cs('c', '--a'), '10px'); assert_equals(cs('c', 'width'), '10px'); assert_equals(cs('k', 'width'), '100px');");
    harness(b, "w5-property-rule-descriptors-are-optional",
        r#"<style>@property --gap { syntax:'<length>'; inherits:false } @property --pad { syntax:'<length>'; initial-value:2px }</style>
<div id=p style="--gap:11px;--pad:5px"><div id=c></div></div><div id=d></div>"#,
        "assert_equals(cs('p', '--gap'), '11px'); assert_equals(cs('c', '--gap'), ''); assert_equals(cs('c', '--pad'), '5px'); assert_equals(cs('d', '--pad'), '2px');");
    harness(b, "w5-property-syntax-list-of-lengths",
        r#"<style>@property --pads { syntax:'<length>+'; inherits:false; initial-value:2px }</style>
<div id=a style="--pads:4px 8px;padding:var(--pads)"></div><div id=b style="--pads:4px red;padding:var(--pads)"></div>"#,
        "assert_equals(cs('a', 'padding-top'), '4px'); assert_equals(cs('a', 'padding-left'), '8px'); assert_equals(cs('b', 'padding-left'), '2px');");
    harness(b, "w5-register-property-restyles-an-existing-element",
        &format!(r#"{length}<div style="--gap:17px"><div id=c></div></div>"#),
        "assert_equals(cs('c', '--gap'), '7px');
         CSS.registerProperty({name:'--gap', syntax:'<length>', inherits:true, initialValue:'3px'});
         assert_equals(cs('c', '--gap'), '17px');");
    harness(b, "w5-register-property-syntax-errors", "",
        "assert_throws_dom('SyntaxError', function () { CSS.registerProperty({name:'gap', inherits:false}); });
         assert_throws_dom('SyntaxError', function () { CSS.registerProperty({name:'--gap', syntax:'<length>', inherits:false, initialValue:'red'}); });
         CSS.registerProperty({name:'--gap', syntax:'<length>', inherits:false, initialValue:'1px'});");
    harness(b, "w5-register-property-duplicate-name", r#"<div id=t></div>"#,
        "CSS.registerProperty({name:'--gap', syntax:'<length>', inherits:false, initialValue:'4px'});
         assert_throws_dom('InvalidModificationError', function () { CSS.registerProperty({name:'--gap', inherits:true}); });
         assert_equals(cs('t', '--gap'), '4px');");
    harness(b, "w5-register-property-dictionary-members", r#"<div style="--gap:9px"><div id=c></div></div>"#,
        "assert_throws_js(TypeError, function () { CSS.registerProperty({inherits:true}); });
         CSS.registerProperty({name:'--gap'});
         assert_equals(cs('c', '--gap'), '9px');");
}

/// A non-square box with room to rotate about its top left corner.
fn box_at_origin(style: &str) -> String {
    format!(r#"<div style="position:absolute;left:48px;top:48px;width:32px;height:16px;background:green;transform-origin:0 0;{style}"></div>"#)
}

/// CSS Transforms 2 §§2.1, 12.2, 16: multiply the 4×4 matrices before
/// projecting points from the element's z=0 plane into the viewport.
fn transforms_3d(b: &mut Builder) {
    b.module("css-transforms");
    for (name, transform, flat) in [
        ("w5-translate3d-percentages-use-the-box", "translate3d(50%, 25%, 9px)", "translate(16px, 4px)"),
        ("w5-translatez-turned-into-x", "rotateY(90deg) translateZ(12px) rotateY(-90deg)", "translateX(12px)"),
        ("w5-scale3d-projects-x-and-y", "scale3d(2, 0.5, 3)", "scale(2, 0.5)"),
        ("w5-scalez-between-two-turns", "rotateY(90deg) scaleZ(2) rotateY(-90deg)", "scaleX(2)"),
        ("w5-rotatex-foreshortens-height", "rotateX(60deg)", "scaleY(0.5)"),
        ("w5-rotatey-foreshortens-width", "rotateY(60deg)", "scaleX(0.5)"),
        ("w5-rotatez-is-a-planar-turn", "rotateZ(90deg)", "rotate(90deg)"),
        ("w5-rotate3d-normalizes-axis", "rotate3d(0, 0, 4, 90deg)", "rotate(90deg)"),
        ("w5-rotate3d-around-diagonal", "rotate3d(1, 1, 0, 180deg)", "matrix(0, 1, 1, 0, 0, 0)"),
        ("w5-matrix3d-column-order", "matrix3d(1,0,0,0, 1,2,0,0, 0,0,3,0, 5,7,9,1)", "matrix(1,0,1,2,5,7)"),
    ] {
        b.reftest(name, &box_at_origin(&format!("transform:{transform}")), &box_at_origin(&format!("transform:{flat}")));
    }
    harness(b, "w5-computed-transform-includes-depth",
        r#"<div id=t style="transform:translateX(8px) scale3d(2, 3, 4) translateZ(5px)"></div>"#,
        "assert_equals(cs('t', 'transform'), 'matrix3d(2, 0, 0, 0, 0, 3, 0, 0, 0, 0, 4, 0, 8, 0, 20, 1)');");
    harness(b, "w5-3d-function-argument-types-and-count", "",
        "assert_true(sup('transform', 'translate3d(20%, 4px, -2px) scaleZ(3)'));
         assert_false(sup('transform', 'translateZ(10%)')); assert_false(sup('transform', 'scale3d(1, 2)'));
         assert_false(sup('transform', 'rotate3d(1, 0, 30deg)'));");
}

/// CSS Transforms 2 §§5–6: individual transforms, their serialization,
/// and the order relative to transform-origin and the transform list.
fn individual_transforms(b: &mut Builder) {
    b.module("css-transforms");
    for (name, style, equivalent) in [
        ("w5-translate-percent-and-depth", "translate:25% 50% 12px", "translate(8px, 8px)"),
        ("w5-individual-rotate-about-y", "rotate:y 60deg", "scaleX(0.5)"),
        ("w5-scale-mixed-percent-and-number", "scale:150% 0.5", "scale(1.5, 0.5)"),
        ("w5-individual-transform-order", "transform:translateX(7px);scale:2 1;rotate:90deg;translate:9px 5px",
            "translate(9px, 5px) rotate(90deg) scale(2, 1) translateX(7px)"),
        ("w5-individual-scale-around-bottom-right", "transform-origin:100% 100%;scale:2", "translate(-32px, -16px) scale(2)"),
    ] {
        b.reftest(name, &box_at_origin(style), &box_at_origin(&format!("transform:{equivalent}")));
    }
    harness(b, "w5-translate-serialization",
        r#"<div id=a style="translate:25% 0px 0px"></div><div id=b style="translate:3px 0px 7px"></div>"#,
        "assert_equals(cs('a', 'translate'), '25%'); assert_equals(cs('b', 'translate'), '3px 0px 7px');");
    harness(b, "w5-rotate-serialization",
        r#"<div id=a style="rotate:z 0.25turn"></div><div id=b style="rotate:0 1 0 30deg"></div>"#,
        "assert_equals(cs('a', 'rotate'), '90deg'); assert_equals(cs('b', 'rotate'), 'y 30deg');");
    harness(b, "w5-scale-serialization",
        r#"<div id=a style="scale:200% 2 1"></div><div id=b style="scale:1 2 3"></div>"#,
        "assert_equals(cs('a', 'scale'), '2'); assert_equals(cs('b', 'scale'), '1 2 3');");
    harness(b, "w5-individual-identity-keeps-its-value",
        r#"<div id=a></div><div id=b style="translate:0px;rotate:0deg;scale:1"></div>"#,
        "assert_equals(cs('a', 'translate'), 'none'); assert_equals(cs('a', 'rotate'), 'none'); assert_equals(cs('a', 'scale'), 'none');
         assert_equals(cs('b', 'translate'), '0px'); assert_equals(cs('b', 'rotate'), '0deg'); assert_equals(cs('b', 'scale'), '1');");
    harness(b, "w5-individual-transform-grammars", "",
        "assert_true(sup('rotate', '45deg 1 1 0')); assert_true(sup('scale', '50% 2 1'));
         assert_false(sup('rotate', 'x y 45deg')); assert_false(sup('translate', '0px 2px 3%')); assert_false(sup('scale', '2px'));");
}

/// CSS Transforms 2 §10: a hidden back face is culled when the box faces
/// away in 3D. A planar mirror still faces the viewer.
fn backface(b: &mut Builder) {
    b.module("css-transforms");
    b.same_as("w5-hidden-backface-culls-the-turned-box", "blank",
        &box_at_origin("backface-visibility:hidden;transform:rotateY(180deg)"));
    b.reftest("w5-hidden-backface-keeps-a-planar-mirror",
        &box_at_origin("backface-visibility:hidden;transform:scaleX(-1)"), &box_at_origin("transform:translateX(-32px)"));
}

/// CSS Will Change 1 §2: a property that can make a stacking context
/// creates one in advance. A negative-z child then paints above its
/// parent's background; will-change on an ordinary colour leaves it behind.
fn will_change(b: &mut Builder) {
    b.module("css-will-change");
    let trap = |property: &str| format!(r#"<div style="width:100px;height:100px;background:red;will-change:{property}">
<div style="position:absolute;left:0;top:0;width:100px;height:100px;background:green;z-index:-1"></div></div>"#);
    b.same_as("w5-will-change-opacity-traps-negative-z", "green-100", &trap("opacity"));
    b.reftest("w5-will-change-background-color-keeps-paint-order", &trap("background-color"),
        r#"<div style="width:100px;height:100px;background:red"></div>"#);
}

fn ahem(style: &str, body: &str) -> String {
    format!(r#"<div style="font:10px/1 Ahem;color:green;{style}">{body}</div>"#)
}

/// Independent, unspaced copies of Ahem text, drawn in list order.
fn ink(runs: &[(i32, i32, &str, &str)]) -> String {
    runs.iter().map(|(x, y, color, text)| {
        ahem(&format!("position:absolute;left:{x}px;top:{y}px;color:{color}"), text)
    }).collect()
}

/// CSS Text 3 §7.2 (tracking). Compare glyph positions inside a line;
/// the ink of the last glyph distinguishes spacing from stretching the font.
fn letter_spacing(b: &mut Builder) {
    b.module("css-text");
    b.reftest("w5-letter-spacing-between-glyphs", &ahem("letter-spacing:4px", "XXX"),
        &ink(&[(0, 0, "green", "X"), (14, 0, "green", "X"), (28, 0, "green", "X")]));
    b.reftest("w5-negative-letter-spacing-overlaps-ink", &ahem("letter-spacing:-3px", "XXX"),
        &ink(&[(0, 0, "green", "X"), (7, 0, "green", "X"), (14, 0, "green", "X")]));
    b.reftest("w5-letter-spacing-ignores-zero-width-space", &ahem("letter-spacing:3px", "X&#x200b;X"),
        &ink(&[(0, 0, "green", "X"), (13, 0, "green", "X")]));
    b.reftest("w5-letter-spacing-normal-cancels-inherited-tracking",
        &ahem("letter-spacing:4px", "XX<div style=\"letter-spacing:normal\">XX</div>"),
        &ink(&[(0, 0, "green", "X"), (14, 0, "green", "X"), (0, 10, "green", "XX")]));
    b.layout("w5-letter-spacing-changes-where-a-line-wraps",
        &ahem("", r#"<div class=test style="width:55px;letter-spacing:4px" data-expected-height=20>X X X</div>
<div class=test style="width:55px" data-expected-height=10>X X X</div>"#));
    b.reftest("w5-letter-and-word-spacing-add-at-a-space", &ahem("letter-spacing:2px;word-spacing:5px", "X X"),
        &ink(&[(0, 0, "green", "X"), (29, 0, "green", "X")]));
    b.layout("w5-letter-spacing-keeps-a-fraction-of-a-pixel",
        &ahem("letter-spacing:2.5px", "<span class=test data-expected-width=35>XXX</span>"));
    harness(b, "w5-letter-spacing-inherits-an-absolute-length",
        r#"<div style="font:20px/1 Ahem;letter-spacing:0.25em"><div id=t style="font-size:10px"></div></div>"#,
        "assert_equals(cs('t', 'letter-spacing'), '5px');");
    harness(b, "w5-letter-spacing-resolved-zero-and-grammar",
        r#"<div id=a></div><div id=b style="letter-spacing:0px"></div>"#,
        "assert_equals(cs('a', 'letter-spacing'), 'normal'); assert_equals(cs('b', 'letter-spacing'), 'normal');
         assert_true(sup('letter-spacing', '-2px')); assert_false(sup('letter-spacing', '2'));");
}

/// CSS Text 3 §7.1: spacing follows white-space processing and applies to
/// U+0020 and U+00A0. The width includes the space's own 10px advance.
fn word_spacing(b: &mut Builder) {
    b.module("css-text");
    b.layout("w5-word-spacing-after-space-collapse",
        &ahem("word-spacing:5px", "<span class=test data-expected-width=35>X   X</span>"));
    b.layout("w5-word-spacing-at-no-break-space",
        &ahem("word-spacing:4px", "<span class=test data-expected-width=48>X&nbsp;&nbsp;X</span>"));
    b.reftest("w5-word-spacing-can-narrow-the-gap", &ahem("word-spacing:-4px", "X X"),
        &ink(&[(0, 0, "green", "X"), (16, 0, "green", "X")]));
    b.reftest("w5-word-spacing-inherits-through-inline",
        &ahem("word-spacing:3px", "<span>X X</span>"), &ink(&[(0, 0, "green", "X"), (23, 0, "green", "X")]));
}

/// CSS Text 3 §§4.1.2, 4.2 (preserved tabs and tab stops). A stop is a
/// multiple of the tab size from the block's content edge.
fn tab_size(b: &mut Builder) {
    b.module("css-text");
    b.reftest("w5-tab-size-stops-are-measured-from-line-start",
        &ahem("white-space:pre;tab-size:3", "X\tX\tX\nXX\tX"),
        &ink(&[(0, 0, "green", "X"), (30, 0, "green", "X"), (60, 0, "green", "X"),
               (0, 10, "green", "XX"), (30, 10, "green", "X")]));
    // At x=10 the 25px stop is 15px away, exceeding the half-ch minimum.
    b.layout("w5-tab-size-length-between-whole-spaces",
        &ahem("white-space:pre;tab-size:25px", "<span class=test data-expected-width=35>X\tX</span>"));
    // A fractional number of spaces is a stop like any other: 25px here.
    b.layout("w5-tab-size-fraction-of-a-space", &ahem("white-space:pre;tab-size:2.5",
        "<div><span class=test data-expected-width=35>X\tX</span></div><div><span class=test data-expected-width=60>XXX\tX</span></div>"));
    // A stop far past any line is still one tab on one line.
    b.layout("w5-tab-size-huge-stop-is-one-tab",
        &ahem("white-space:pre;tab-size:1e30", "<div class=test data-expected-height=10>\tX</div><div class=test data-expected-height=20>X\t\t\nX</div>"));
    b.layout("w5-zero-tab-size-only-removes-preserved-tabs", &ahem("tab-size:0",
        "<div><span class=test data-expected-width=20 style='white-space:pre'>X\tX</span></div><div><span class=test data-expected-width=30>X\tX</span></div>"));
    harness(b, "w5-tab-size-inherits-and-rejects-negative-stops",
        r#"<div style="tab-size:3.5"><div id=t></div></div><div id=u style="tab-size:25px"></div>"#,
        "assert_equals(cs('t', 'tab-size'), '3.5'); assert_equals(cs('u', 'tab-size'), '25px');
         assert_false(sup('tab-size', '-1')); assert_false(sup('tab-size', '-5px'));");
}

/// CSS Text Decoration 3 §4 and CSS Backgrounds 3 §6.1.2. Unblurred
/// references paint a copy of the glyphs at each shadow's offset.
fn text_shadow(b: &mut Builder) {
    b.module("css-text-decor");
    b.reftest("w5-text-shadow-offset-under-text",
        &ahem("margin:12px;text-shadow:-4px 3px red", "Xp"),
        &ink(&[(8, 15, "red", "Xp"), (12, 12, "green", "Xp")]));
    b.reftest("w5-text-shadow-first-in-list-is-on-top",
        &ahem("text-shadow:14px 0 red, 19px 0 blue", "X"),
        &ink(&[(19, 0, "blue", "X"), (14, 0, "red", "X"), (0, 0, "green", "X")]));
    b.reftest("w5-text-shadow-omitted-color-is-currentcolor",
        &ahem("color:blue;text-shadow:0 12px", "pX"),
        &ink(&[(0, 12, "blue", "pX"), (0, 0, "blue", "pX")]));
    b.reftest("w5-text-shadow-list-inherits",
        &ahem("text-shadow:12px 0 red, 0 12px blue", "<span>X</span>"),
        &ink(&[(0, 12, "blue", "X"), (12, 0, "red", "X"), (0, 0, "green", "X")]));
    b.reftest("w5-text-shadow-none-clears-the-child",
        &ahem("text-shadow:20px 0 red", "X<div style='text-shadow:none'>X</div>"),
        &ink(&[(20, 0, "red", "X"), (0, 0, "green", "X"), (0, 10, "green", "X")]));

    // Sample either side of the right edge of a 32px square glyph, at
    // mid-height. For radius 8px (σ=4) the Gaussian step at ±3.5px gives
    // greys 49 and 206. CSS Backgrounds allows 5% error in the algorithm.
    let probe = |x: i32| format!(r#"<div style="position:relative;width:1px;height:1px;overflow:hidden">
<div style="position:absolute;left:-{x}px;top:-16px;font:32px/1 Ahem;color:black;text-shadow:40px 0 8px black">X</div></div>"#);
    b.reftest("w5-text-shadow-blur-radius-sets-the-falloff",
        &format!(r#"<meta name=fuzzy content="0-13;0-2">{}{}"#, probe(68), probe(75)),
        r#"<div style="width:1px;height:1px;background:rgb(49,49,49)"></div><div style="width:1px;height:1px;background:rgb(206,206,206)"></div>"#);
    b.layout("w5-text-shadow-does-not-grow-layout-or-scroll-area", &ahem("",
        r#"<div class=test style="width:20px;overflow:auto;text-shadow:50px 20px red" data-expected-height=10 data-expected-scroll-width=20 data-expected-scroll-height=10>XX</div>"#));
    harness(b, "w5-text-shadow-validity-and-computed-list",
        r#"<div id=t style="color:green;text-shadow:1px 2px, blue -3px 4px 5px"></div>"#,
        "assert_equals(cs('t', 'text-shadow'), 'rgb(0, 128, 0) 1px 2px 0px, rgb(0, 0, 255) -3px 4px 5px');
         assert_true(sup('text-shadow', 'red 1px -2px')); assert_false(sup('text-shadow', '0 0 -2px red'));
         assert_false(sup('text-shadow', '0 0 1px 2px red')); assert_false(sup('text-shadow', 'inset 1px 2px'));");
}

/// CSS Overflow 4 §§4.1, 5.1.1 and 5.3 (block ellipsis, legacy
/// compatibility and continue). Ahem and English give the ellipsis a
/// matching literal on the reference page; the UA chooses its glyph.
fn line_clamp(b: &mut Builder) {
    b.module("css-overflow");
    let trio = "display:-webkit-box;-webkit-box-orient:vertical;-webkit-line-clamp:";
    let block = |style: &str, text: &str| format!(r#"<div lang=en style="width:45px;font:10px/1 Ahem;color:green;{style}">{text}</div>"#);
    b.reftest("w5-clamp-ellipsizes-the-second-wrapped-line",
        &block(&format!("{trio}2;overflow:hidden"), "pp pp pp"), &block("", "pp<br>pp…"));
    b.reftest("w5-clamp-makes-room-for-the-ellipsis",
        &block(&format!("{trio}1;overflow:hidden;width:40px;word-break:break-all"), "pppppppp"),
        &block("", "ppp…"));
    b.layout("w5-clamp-auto-height-positions-following-sibling", &format!(r#"<div class=test lang=en style="{trio}2;font:10px/1 Ahem;border:1px solid" data-expected-height=22>X<br>X<br>X</div>
<div class=test data-offset-y=22></div>"#));
    b.reftest("w5-clamp-exactly-n-lines-has-no-ellipsis",
        &block(&format!("{trio}2"), "pp<br>p"), &block("", "pp<br>p"));
    b.reftest("w5-clamp-counts-across-in-flow-block-children",
        &block(&format!("{trio}3"), "<div>p<br>p</div><div style='line-height:20px'>p<br>p</div><div>X</div>"),
        &block("", "<div>p<br>p</div><div style='line-height:20px'>p…</div>"));
    b.reftest("w5-clamp-hides-later-ink-inside-a-fixed-height",
        &block(&format!("{trio}1;height:40px;background:silver;overflow:hidden"), "p<br>XX<br>XXX"),
        &block("height:40px;background:silver", "p…"));
    b.layout("w5-clamp-with-ordinary-display-keeps-all-lines", &ahem("",
        r#"<div class=test style="display:block;-webkit-box-orient:vertical;-webkit-line-clamp:1" data-expected-height=30>X<br>X<br>X</div>"#));
    b.layout("w5-clamp-with-horizontal-box-keeps-all-lines", &ahem("",
        r#"<div class=test style="display:-webkit-box;-webkit-box-orient:horizontal;-webkit-line-clamp:1" data-expected-height=30><div>X<br>X<br>X</div></div>"#));
    harness(b, "w5-clamp-positive-integer-grammar", r#"<div id=t style="-webkit-line-clamp:3;-webkit-line-clamp:0"></div>"#,
        "assert_equals(cs('t', '-webkit-line-clamp'), '3'); assert_true(sup('-webkit-line-clamp', 'none'));
         assert_false(sup('-webkit-line-clamp', '0')); assert_false(sup('-webkit-line-clamp', '1.5'));");
    // §5.3 in the editor's draft distinguishes the specified legacy
    // display value from the flow-root it computes to with this trio.
    harness(b, "w5-clamp-computed-display-of-vertical-legacy-box",
        &format!(r#"<div id=t style="{trio}2"></div>"#),
        "assert_equals(document.getElementById('t').style.display, '-webkit-box');
         assert_equals(cs('t', '-webkit-box-orient'), 'vertical'); assert_equals(cs('t', '-webkit-line-clamp'), '2');
         assert_equals(cs('t', 'display'), 'flow-root');");
}

/// A box of the given colour at the top left of the page.
fn at(x: i32, y: i32, w: i32, h: i32, color: &str) -> String {
    format!(r#"<div style="position:absolute;left:{x}px;top:{y}px;width:{w}px;height:{h}px;background:{color}"></div>"#)
}

/// CSS Masking 1 §6: mask layers are sized, placed, tiled and clipped like
/// background layers, and their coverage scales the box. Every layer here
/// is opaque black or fully transparent, so the references are plain boxes.
fn masks(b: &mut Builder) {
    b.module("css-masking");
    let masked = |style: &str| format!(r#"<div style="width:100px;height:100px;background:green;{style}"></div>"#);
    let solid = "mask-image:linear-gradient(black,black)";
    b.same_as("w5-mask-opaque-image-keeps-the-box", "green-100", &masked(solid));
    b.same_as("w5-mask-transparent-image-hides-the-box", "blank", &masked("mask-image:linear-gradient(transparent,transparent)"));
    b.reftest("w5-mask-hard-stop-cuts-the-box", &masked("mask-image:linear-gradient(90deg,black 50%,transparent 50%)"),
        &at(0, 0, 50, 100, "green"));
    // §6.4 and §6.6: `mask-position` and `mask-size` take the values of their background twins.
    b.reftest("w5-mask-size-and-position-place-one-tile",
        &masked(&format!("{solid};mask-size:40px 30px;mask-position:20px 10px;mask-repeat:no-repeat")), &at(20, 10, 40, 30, "green"));
    b.reftest("w5-mask-percentage-position-uses-the-free-space",
        &masked(&format!("{solid};mask-size:50px 50px;mask-position:100% 100%;mask-repeat:no-repeat")), &at(50, 50, 50, 50, "green"));
    // §6.3: `repeat-x` tiles one row; `space` spreads the whole tiles that fit.
    b.reftest("w5-mask-repeat-x-tiles-one-row",
        &masked("mask-image:linear-gradient(90deg,black 50%,transparent 50%);mask-size:20px 30px;mask-repeat:repeat-x"),
        &(0..5).map(|i| at(i * 20, 0, 10, 30, "green")).collect::<String>());
    b.reftest("w5-mask-repeat-space-spreads-whole-tiles",
        &masked(&format!("{solid};mask-size:30px 100px;mask-repeat:space no-repeat")),
        &[0, 35, 70].map(|x| at(x, 0, 30, 100, "green")).concat());
    // §6.5 and §6.7: the positioning area and the painting area are boxes of the element.
    let padded = |style: &str| format!(r#"<div style="width:80px;height:80px;padding:10px;background:green;{style}"></div>"#);
    b.reftest("w5-mask-origin-content-box-moves-the-tile",
        &padded(&format!("{solid};mask-size:20px 20px;mask-repeat:no-repeat;mask-origin:content-box")), &at(10, 10, 20, 20, "green"));
    b.reftest("w5-mask-clip-content-box-cuts-the-padding", &padded(&format!("{solid};mask-clip:content-box")), &at(10, 10, 80, 80, "green"));
    let overflowing = |style: &str| format!(
        r#"<div style="width:50px;height:50px;{style}"><div style="width:100px;height:100px;background:green"></div></div>"#);
    b.reftest("w5-mask-clips-overflowing-content-to-the-border-box", &overflowing(solid), &at(0, 0, 50, 50, "green"));
    b.same_as("w5-mask-no-clip-leaves-overflowing-content", "green-100", &overflowing(&format!("{solid};mask-clip:no-clip")));
    // The mask also cuts content that overflows into view from a box that is out of view.
    b.same_as("w5-mask-out-of-view-hides-overflow-in-view", "blank", &format!(
        r#"<div style="position:absolute;left:-200px;top:0;width:100px;height:100px;{solid}">{}</div>"#, at(200, 0, 100, 100, "red")));
    // §6.2: a luminance mask reads the colour of the layer, an alpha mask its opacity.
    b.same_as("w5-mask-luminance-of-white-keeps-the-box", "green-100", &masked("mask-image:linear-gradient(white,white);mask-mode:luminance"));
    b.same_as("w5-mask-luminance-of-black-hides-the-box", "blank", &masked(&format!("{solid};mask-mode:luminance")));
    // §6.8: `add` is the union of a layer with those under it, `intersect` their overlap.
    let halves = "mask-image:linear-gradient(90deg,black 50%,transparent 50%),linear-gradient(black 50%,transparent 50%)";
    b.reftest("w5-mask-composite-add-is-the-union", &masked(halves), &(at(0, 0, 50, 100, "green") + &at(50, 0, 50, 50, "green")));
    b.reftest("w5-mask-composite-intersect-is-the-overlap", &masked(&format!("{halves};mask-composite:intersect")), &at(0, 0, 50, 50, "green"));
    // §6.9: the shorthand sets every longhand, and one box is both origin and clip.
    harness(b, "w5-mask-shorthand-initial-values-and-prefixed-names",
        r#"<div id=i></div><div id=s style="mask-mode:luminance;mask:linear-gradient(black,black) 10px 20px / 30px 40px no-repeat content-box"></div>
<div id=w style="-webkit-mask-image:linear-gradient(black,black);-webkit-mask-size:5px 6px"></div>"#,
        "var initial = {'mask-image':'none', 'mask-mode':'match-source', 'mask-repeat':'repeat', 'mask-position':'0% 0%', 'mask-clip':'border-box',
            'mask-origin':'border-box', 'mask-size':'auto', 'mask-composite':'add'};
         for (var p in initial) assert_equals(cs('i', p), initial[p], p);
         assert_equals(cs('s', 'mask-image'), 'linear-gradient(rgb(0, 0, 0), rgb(0, 0, 0))');
         assert_equals(cs('s', 'mask-position'), '10px 20px'); assert_equals(cs('s', 'mask-size'), '30px 40px');
         assert_equals(cs('s', 'mask-repeat'), 'no-repeat'); assert_equals(cs('s', 'mask-origin'), 'content-box');
         assert_equals(cs('s', 'mask-clip'), 'content-box'); assert_equals(cs('s', 'mask-mode'), 'match-source');
         assert_equals(cs('w', 'mask-image'), 'linear-gradient(rgb(0, 0, 0), rgb(0, 0, 0))'); assert_equals(cs('w', 'mask-size'), '5px 6px');");
}

/// Compositing and Blending 1 §10 (the blend formulas) and §9.1 (isolated
/// groups). Opaque source over opaque backdrop gives exactly B(Cb, Cs), so
/// each reference is one box of that colour.
fn blend_modes(b: &mut Builder) {
    b.module("compositing");
    let over = |backdrop: &str, mode: &str, source: &str| format!("{}{}", at(0, 0, 100, 100, backdrop),
        format!(r#"<div style="position:absolute;left:0;top:0;width:100px;height:100px;background:{source};mix-blend-mode:{mode}"></div>"#));
    let result = |color: &str| at(0, 0, 100, 100, color);
    b.reftest("w5-blend-multiply", &over("lime", "multiply", "red"), &result("black"));
    b.reftest("w5-blend-screen", &over("lime", "screen", "red"), &result("yellow"));
    b.reftest("w5-blend-darken-takes-each-smaller-channel", &over("rgb(128,128,128)", "darken", "rgb(64,200,128)"), &result("rgb(64,128,128)"));
    b.reftest("w5-blend-lighten-takes-each-larger-channel", &over("rgb(128,128,128)", "lighten", "rgb(64,200,128)"), &result("rgb(128,200,128)"));
    b.reftest("w5-blend-difference", &over("rgb(200,100,50)", "difference", "rgb(50,150,50)"), &result("rgb(150,50,0)"));
    b.reftest("w5-blend-exclusion-with-white-inverts", &over("red", "exclusion", "white"), &result("cyan"));
    // Mid gray is enough to dodge mid gray to white and to burn it to black; drawn plainly, or
    // multiplied or screened, the source would leave a gray.
    b.same_as("w5-blend-color-dodge-with-white-brightens-to-white", "blank", &over("rgb(128,128,128)", "color-dodge", "rgb(128,128,128)"));
    b.reftest("w5-blend-color-burn-with-black-darkens-to-black", &over("rgb(128,128,128)", "color-burn", "rgb(100,100,100)"), &result("black"));
    // Hard light multiplies under a dark source channel and screens under a light one.
    b.reftest("w5-blend-hard-light-multiplies-or-screens-by-channel", &over("rgb(255,0,255)", "hard-light", "rgb(64,191,64)"), &result("rgb(128,127,128)"));
    b.same_as("w5-blend-overlay-keeps-a-white-backdrop", "blank", &over("white", "overlay", "red"));
    b.same_as("w5-blend-soft-light-of-black-keeps-a-white-backdrop", "blank", &over("white", "soft-light", "black"));
    // §10.2: a gray backdrop has no saturation to give the source's hue.
    b.reftest("w5-blend-hue-keeps-a-gray-backdrop", &over("rgb(128,128,128)", "hue", "red"), &result("rgb(128,128,128)"));
    // The other three keep the backdrop's luminosity (0.59 of its green), or give it the source's.
    b.reftest("w5-blend-saturation-of-gray-drains-the-backdrop", &over("rgb(0,100,0)", "saturation", "rgb(128,128,128)"), &result("rgb(59,59,59)"));
    b.reftest("w5-blend-color-keeps-the-backdrop-luminosity", &over("rgb(129,129,129)", "color", "red"), &result("rgb(255,75,75)"));
    b.reftest("w5-blend-luminosity-takes-the-source-luminosity", &over("rgb(40,40,40)", "luminosity", "rgb(0,200,0)"), &result("rgb(118,118,118)"));
    // §5: a translucent source blends first, then covers the backdrop by its alpha.
    b.reftest("w5-blend-translucent-source-blends-then-composites", &over("lime", "multiply", "rgba(255,0,0,0.2)"), &result("rgb(0,204,0)"));
    // §9.1: inside an isolated group the box has no backdrop, so it shows as it is.
    b.reftest("w5-isolation-bounds-the-backdrop", &format!(r#"{}<div style="isolation:isolate">
<div style="position:absolute;left:0;top:0;width:100px;height:100px;background:lime;mix-blend-mode:multiply"></div></div>"#, at(0, 0, 100, 100, "black")),
        &result("lime"));
}

/// CSS UI 4 §7.2 (`appearance` and author-styled widgets), §5.1 (`caret-color`)
/// and §6.1 (`accent-color`). A control without its native look is its CSS box.
fn form_appearance(b: &mut Builder) {
    b.module("css-ui");
    let place = "position:absolute;left:0;top:0;margin:0;padding:0";
    let boxed = |tag: &str, style: &str| format!(r#"<{tag} style="{place};border:0;width:100px;height:100px;background:green;{style}">"#);
    b.same_as("w5-appearance-none-checkbox-is-its-box", "green-100", &boxed("input type=checkbox", "appearance:none"));
    b.same_as("w5-appearance-none-checked-checkbox-has-no-mark", "green-100", &boxed("input type=checkbox checked", "appearance:none"));
    b.same_as("w5-appearance-none-radio-is-its-box", "green-100", &boxed("input type=radio checked", "appearance:none"));
    b.same_as("w5-webkit-appearance-none-select-is-its-box", "green-100", &format!("{}</select>", boxed("select", "-webkit-appearance:none")));
    b.same_as("w5-author-background-takes-the-face-off-a-button", "green-100", &format!("{}</button>", boxed("button", "")));
    b.same_as("w5-author-border-takes-the-face-off-a-text-field", "green-100",
        &format!(r#"<input style="{place};width:0;height:0;border:50px solid green">"#));
    let checked = |style: &str| format!(r#"<input type=checkbox checked style="{place};width:40px;height:40px;{style}">"#);
    // The same mark as a green accent, and not the mark of a control without one.
    b.shared_ref("w5-checked-checkbox", &checked(""));
    b.reftest("w5-accent-color-currentcolor-is-the-text-colour",
        &format!("<link rel=mismatch href=/corpus/reference/w5-checked-checkbox.html>{}", checked("color:green;accent-color:currentcolor")),
        &checked("accent-color:green"));
    harness(b, "w5-appearance-computed-values-and-prefixed-name",
        r#"<input id=a><input id=n style="appearance:none"><input id=w style="-webkit-appearance:none"><input id=x style="appearance:none;appearance:auto">"#,
        "assert_equals(cs('a', 'appearance'), 'auto'); assert_equals(cs('n', 'appearance'), 'none'); assert_equals(cs('w', 'appearance'), 'none');
         assert_equals(cs('x', 'appearance'), 'auto'); assert_true(sup('appearance', 'none')); assert_true(sup('-webkit-appearance', 'none'));
         assert_false(sup('appearance', 'bogus'));");
    harness(b, "w5-accent-color-is-inherited-and-rejects-lengths",
        r#"<div id=i></div><div style="accent-color:rgb(1, 2, 3)"><input id=t type=checkbox></div><div id=u style="accent-color:red;accent-color:auto"></div>"#,
        "assert_equals(cs('i', 'accent-color'), 'auto'); assert_equals(cs('t', 'accent-color'), 'rgb(1, 2, 3)');
         assert_equals(cs('u', 'accent-color'), 'auto'); assert_false(sup('accent-color', '3px'));");
    harness(b, "w5-caret-color-auto-resolves-to-the-text-colour",
        r#"<div id=a style="color:rgb(0, 128, 0)"><input id=c style="color:inherit"></div><div style="caret-color:rgb(1, 2, 3)"><input id=t></div>"#,
        "assert_equals(cs('a', 'caret-color'), 'rgb(0, 128, 0)'); assert_equals(cs('c', 'caret-color'), 'rgb(0, 128, 0)');
         assert_equals(cs('t', 'caret-color'), 'rgb(1, 2, 3)'); assert_false(sup('caret-color', 'none'));");
}
