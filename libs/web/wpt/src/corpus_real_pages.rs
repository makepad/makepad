//! The built-in corpus: reductions of real pages that once laid out wrong.
//! Each keeps the page's own rules and markup for the part it reduces, with
//! Ahem for the text so that every expected position is exact.
use crate::corpus_core::Builder;

pub(crate) fn add(b: &mut Builder) {
    b.module("real-pages");
    call_to_action(b);
    search_pill(b);
}

/// The two halves of a call-to-action's arrow. Their paths reach well outside
/// the `0 0 1098 629` viewBox, which gives each image its 1098:629 ratio.
const TRIANGLE_LEFT: &str = r##"<?xml version="1.0" encoding="UTF-8" standalone="no"?>
<!DOCTYPE svg PUBLIC "-//W3C//DTD SVG 1.1//EN" "http://www.w3.org/Graphics/SVG/1.1/DTD/svg11.dtd">
<svg width="100%" height="100%" viewBox="0 0 1098 629" version="1.1" xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" xml:space="preserve" style="fill-rule:evenodd;clip-rule:evenodd;stroke-linejoin:round;stroke-miterlimit:2;">
    <g transform="matrix(1,0,0,1,1.3093,-0.490985)">
        <g transform="matrix(-1,0,0,-1,1095.13,629.874)">
            <rect x="-1.309" y="0.491" width="1097.75" height="628.892" style="fill:none;"/>
        </g>
        <g transform="matrix(-3.88924,1.53813e-16,4.18269e-16,1.11941,147867,-11166.7)">
            <path d="M37742.8,9976L38019.7,10537.9L37640.8,10818L37701,9976L37742.8,9976Z" style="fill:white;"/>
        </g>
    </g>
</svg>
"##;
const TRIANGLE_RIGHT: &str = r##"<?xml version="1.0" encoding="UTF-8" standalone="no"?>
<!DOCTYPE svg PUBLIC "-//W3C//DTD SVG 1.1//EN" "http://www.w3.org/Graphics/SVG/1.1/DTD/svg11.dtd">
<svg width="100%" height="100%" viewBox="0 0 1098 629" version="1.1" xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" xml:space="preserve" style="fill-rule:evenodd;clip-rule:evenodd;stroke-linejoin:round;stroke-miterlimit:2;">
    <g transform="matrix(3.91696,-1.5665e-16,-4.2051e-16,-1.12134,-147824,11816.6)">
        <path d="M37744.4,9977.06L38019.7,10537.9L37640.8,10799.5L37714.9,9977L37744.4,9977.06Z" style="fill:white;"/>
    </g>
</svg>
"##;

/// An inline flex container of an SVG image, a label and an SVG image
/// (CSS Flexbox 1 §4 and §9.2, CSS Images 3 §5.3). Each image has only a
/// height, so its width follows the viewBox ratio; `width="auto"` is no
/// dimension (HTML §2.3.4.4) and changes nothing. The label and the right
/// image each pull 1px over their neighbour.
fn call_to_action(b: &mut Builder) {
    for (name, svg) in [("left", TRIANGLE_LEFT), ("right", TRIANGLE_RIGHT)] {
        b.files.insert(format!("corpus/real-pages/img/triangle_white_half_{name}.svg"), (svg.as_bytes().to_vec(), "image/svg+xml"));
    }
    b.harness("call-to-action-of-two-svg-images-and-a-label", r##"<style>
body { font-size: 20px }
.cta { color: #1e90ff; display: inline-flex; flex-direction: row; font-family: PlexBold, Ahem; transition: all .1s ease-in-out; align-items: flex-start; justify-content: flex-start; }
.cta .middle { transition: all .1s ease-in-out; padding: 5px 0; margin-left: -1px; background: #fff; }
@media screen and (max-width: 2600px) {
    .cta .right { transition: all .1s ease-in-out; height: 36px; }
    .cta .left { transition: all .1s ease-in-out; height: 36.5px; }
    .cta .right { margin-left: -1px; }
}
@media screen and (max-width: 1600px) {
    .cta .left, .cta .right { transition: all .1s ease-in-out; height: 34px; }
}
</style>
<p style="margin: 20px 0 0">
<span class="cta" style="cursor: pointer; display: inline-flex; align-items: center; text-decoration: none;">
    <img class="left" src="img/triangle_white_half_left.svg" alt="" width="auto">
    <span class="middle">Explore on GitHub!</span>
    <img class="right" src="img/triangle_white_half_right.svg" alt="" width="auto">
</span>
</p>
<script>
async_test(function (t) {
  window.addEventListener('load', t.step_func_done(function () {
    function box(selector) { return document.querySelector(selector).getBoundingClientRect(); }
    function is(rect, x, y, w, h, what) {
      assert_approx_equals(rect.left, x, 0.01, what + ' left');
      assert_approx_equals(rect.top, y, 0.01, what + ' top');
      assert_approx_equals(rect.width, w, 0.01, what + ' width');
      assert_approx_equals(rect.height, h, 0.01, what + ' height');
    }
    var image = 34 * 1098 / 629, label = 18 * 20;
    is(box('.cta .left'), 0, 20, image, 34, 'the left image');
    is(box('.cta .middle'), image - 1, 22, label, 30, 'the label');
    is(box('.cta .right'), image + label - 2, 20, image, 34, 'the right image');
    is(box('.cta'), 0, 20, 2 * image + label - 2, 34, 'the container');
  }));
}, 'each image is as wide as its ratio makes it and the label sits between them');
</script>"##);
}

/// A search field: a pill whose row holds a lead icon, a text area that takes
/// the free space, and a group of buttons that keeps its size (CSS Flexbox 1
/// §7.1 and §9.7). A text control has no aspect ratio (CSS Sizing 4 §5), so
/// the area stays one row high however wide it grows, and it stretches in
/// the cross axis as any other item (CSS Flexbox 1 §8.3).
fn search_pill(b: &mut Builder) {
    b.harness("search-pill-of-a-text-area-and-buttons", r##"<style>
.A8SBwf { position: relative; margin: 6px auto 0; max-width: 688px; min-width: 295px }
.RNNXgb { display: flex; z-index: 3; position: relative; box-sizing: border-box; min-height: 50px; border: 1px solid #dadce0; background: #fff; box-shadow: 0px 3px 10px 0px rgba(31, 31, 31, 0.08); border-radius: 26px; margin: 0 auto }
.SDkEP { flex: 1; display: flex; background: inherit; border-radius: inherit; padding: 0 8px 0 0 }
.iblpc { display: flex; align-items: center; padding-right: 13px; padding-left: 14px; margin-top: 0; height: 50px }
.CcAdNb { height: 20px; width: 20px; background: #9aa0a6 }
.a4bIc { display: flex; flex-wrap: wrap; flex: 1; position: relative }
.gLFyf { font: 16px Ahem; line-height: 40px; font-size: 16px; flex: 100% }
textarea.gLFyf { line-height: 22px; border-bottom: 8px solid transparent; padding-top: 14px; overflow-x: hidden }
.gLFyf { resize: none; background-color: transparent; border: none; margin: 0; width: 100%; padding: 0; word-wrap: break-word; outline: none; display: flex }
.dRYYxd { display: flex; flex: 0 0 auto; align-items: stretch; flex-direction: row; height: 50px; background: inherit; border-radius: inherit }
.XDyW0e, .nDcEnd { flex: 1 0 auto; display: flex; cursor: pointer; align-items: center; border: 0; background: transparent; outline: none; padding: 0 8px; width: 24px; line-height: 44px }
.goxjub, .Gdd5U { height: 24px; width: 24px; vertical-align: middle }
.plR5qb { align-self: center; background: inherit; border: 0; border-radius: 100px; cursor: pointer; flex-shrink: 0; font: 14px Ahem; margin-inline-start: 8px; padding: 0 8px; position: relative; height: 36px }
</style>
<form action="/search" role="search"><div class="A8SBwf"><div class="RNNXgb"><div class="SDkEP">
<div class="iblpc"><div class="CcAdNb"></div></div>
<div class="a4bIc"><textarea class="gLFyf" title="Search" maxlength="2048" name="q" rows="1"></textarea></div>
<div class="dRYYxd"><div class="XDyW0e" role="button"><svg class="goxjub" focusable="false" viewBox="0 -960 960 960" xmlns="http://www.w3.org/2000/svg"><path fill="#4285f4" d="M480-400q-50 0-85-35t-35-85v-240q0-50 35-85t85-35q50 0 85 35t35 85v240q0 50-35 85t-85 35Z"/></svg></div><div class="nDcEnd" role="button"><svg class="Gdd5U" focusable="false" viewBox="0 -960 960 960" xmlns="http://www.w3.org/2000/svg"><path fill="#ea4335" d="M480-320q-50 0-85-35t-35-85q0-50 35-85t85-35q50 0 85 35t35 85q0 50-35 85t-85 35Z"/></svg></div><button class="plR5qb" type="button">AI</button></div>
</div></div></div></form>
<div id="column" style="display: flex; flex-direction: column; width: 300px"><input id="stretched" style="margin: 0"></div>
<input id="plain" style="margin: 0"><input id="wide" style="margin: 0; width: 400px">
<script>
function box(selector) { return document.querySelector(selector).getBoundingClientRect(); }
function is(rect, x, y, w, h, what) {
  assert_approx_equals(rect.left, x, 0.01, what + ' left');
  assert_approx_equals(rect.top, y, 0.01, what + ' top');
  assert_approx_equals(rect.width, w, 0.01, what + ' width');
  assert_approx_equals(rect.height, h, 0.01, what + ' height');
}
test(function () {
  is(box('.RNNXgb'), 56, 6, 688, 52, 'the pill');
  is(box('.SDkEP'), 57, 7, 686, 50, 'the row');
  is(box('.iblpc'), 57, 7, 47, 50, 'the lead icon');
}, 'the pill is as wide as its limit and as high as its buttons');
test(function () {
  is(box('.a4bIc'), 104, 7, 499, 50, 'the wrapper');
  is(box('textarea'), 104, 7, 499, 50, 'the text area');
  assert_approx_equals(box('textarea').right, box('.dRYYxd').left, 0.01, 'the text area ends where the buttons start');
}, 'the text area takes all the free space, and stays one row high');
test(function () {
  is(box('.dRYYxd'), 603, 7, 132, 50, 'the buttons');
  is(box('.XDyW0e'), 603, 7, 40, 50, 'the first icon');
  is(box('.nDcEnd'), 643, 7, 40, 50, 'the second icon');
  is(box('.plR5qb'), 691, 14, 44, 36, 'the labelled button');
  assert_approx_equals(box('.dRYYxd').right, box('.RNNXgb').right - 9, 0.01, 'the buttons end at the padding of the row');
}, 'the buttons keep their size at the right end of the pill');
test(function () {
  var pill = box('.RNNXgb');
  [].forEach.call(document.querySelectorAll('.RNNXgb div, .RNNXgb textarea, .RNNXgb button, .RNNXgb svg'), function (e) {
    var r = e.getBoundingClientRect(), what = e.tagName + '.' + e.getAttribute('class');
    assert_greater_than_equal(r.left, pill.left + 1, what + ' starts after the left border');
    assert_less_than_equal(r.right, pill.right - 1, what + ' ends before the right border');
    assert_greater_than_equal(r.top, pill.top + 1, what + ' starts below the top border');
    assert_less_than_equal(r.bottom, pill.bottom - 1, what + ' ends above the bottom border');
  });
}, 'nothing in the pill reaches over its border');
test(function () {
  var plain = box('#plain'), wide = box('#wide'), stretched = box('#stretched');
  assert_equals(getComputedStyle(document.querySelector('#wide')).width, '400px', 'the wide field has its width');
  assert_approx_equals(wide.height, plain.height, 0.01, 'a wider field is no higher');
  assert_approx_equals(stretched.width, 300, 0.01, 'a field in a column fills its width');
  assert_approx_equals(stretched.height, plain.height, 0.01, 'a stretched field is no higher');
}, 'a text field has no aspect ratio and stretches as a flex item');
</script>"##);
}
