#![forbid(unsafe_code)]
//! CSS Typed OM Level 1: `Element.prototype.computedStyleMap()`, the `CSSStyleValue` family
//! and the `CSS.px()`-style numeric factories.
//!
//! The interfaces are WebIDL wrappers written in script ([`PRELUDE`]), like the AudioWorklet
//! ones. They cost nothing until a page touches them: each global interface name and each
//! `CSS` factory starts as an accessor, and `computedStyleMap` as a native method, that run
//! the prelude once; it redefines them all as plain values. A map reads the computed value
//! text of a property (§4.4: `getComputedStyle`'s, except where the computed value is not the
//! resolved one, which [`computed_text`] gives) and reifies it (§5): a number with a unit as a
//! `CSSUnitValue`, an identifier as a `CSSKeywordValue`, `calc()`/`min()`/`max()`/`clamp()` as
//! a `CSSMathValue`, a transform list as a `CSSTransformValue`, a custom property as a
//! `CSSUnparsedValue`, and anything else as a plain `CSSStyleValue`.

use super::resolved::style_for;
use crate::js_host::{accessor, arg, field, method, own, with_host, HostClass, WebHost};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue, ObjId};
use makepad_web_css::{LengthPercentage, PropId, TransformOp};

/// The global interfaces the prelude defines.
macro_rules! lazy_globals {
    ($vm:expr, $obj:expr, $($name:literal),* $(,)?) => {
        $( accessor($vm, $obj, $name, Some(|cx, _, _| lazy_global(cx, $name)), None); )*
    };
}

/// The `CSS` namespace factories (CSS Typed OM §5.6), by unit name.
macro_rules! lazy_factories {
    ($vm:expr, $obj:expr, $($name:literal),* $(,)?) => {
        $( accessor($vm, $obj, $name, Some(|cx, _, _| lazy_factory(cx, $name)), None); )*
    };
}

pub(crate) fn install_typed_om(vm: &mut Vm, _h: &mut WebHost, elem_proto: ObjId) {
    method(vm, elem_proto, "computedStyleMap", 0, computed_style_map);
    let global = vm.global;
    lazy_globals!(vm, global, "CSSStyleValue", "CSSUnparsedValue", "CSSKeywordValue", "CSSNumericValue",
        "CSSUnitValue", "CSSMathValue", "CSSMathSum", "CSSMathProduct", "CSSMathNegate", "CSSMathInvert",
        "CSSMathMin", "CSSMathMax", "CSSMathClamp", "CSSNumericArray", "CSSTransformValue",
        "CSSTransformComponent", "CSSTranslate", "CSSRotate", "CSSScale", "CSSSkew", "CSSSkewX", "CSSSkewY",
        "CSSPerspective", "CSSMatrixComponent", "StylePropertyMapReadOnly");
    let css = own(vm, global, "CSS");
    if let Some(css) = css.as_obj() {
        lazy_factories!(vm, css, "number", "percent", "em", "rem", "ex", "ch", "ic", "lh", "rlh", "vw", "vh",
            "vi", "vb", "vmin", "vmax", "cqw", "cqh", "cqi", "cqb", "cqmin", "cqmax", "cm", "mm", "Q", "in",
            "pt", "pc", "px", "deg", "grad", "rad", "turn", "s", "ms", "Hz", "kHz", "dpi", "dpcm", "dppx", "fr");
    }
}

/// Runs the prelude, handing it the native computed-value reader under a global name that
/// the prelude deletes again.
fn run_prelude(cx: &mut JsContext) -> JsResult<()> {
    let vm = &mut *cx.vm;
    let hook = vm.new_native_fn("computedText", 2, computed_text, false);
    field(vm, vm.global, "__makepadTypedOM", JsValue::from_obj(hook));
    crate::worker_scope::eval_classic(cx, PRELUDE, "typed-om")
}

fn lazy_global(cx: &mut JsContext, name: &str) -> JsResult<JsValue> {
    run_prelude(cx)?;
    let global = cx.vm.global;
    Ok(own(cx.vm, global, name))
}

fn lazy_factory(cx: &mut JsContext, name: &str) -> JsResult<JsValue> {
    run_prelude(cx)?;
    let global = cx.vm.global;
    let css = own(cx.vm, global, "CSS");
    Ok(css.as_obj().map_or(JsValue::UNDEFINED, |css| own(cx.vm, css, name)))
}

/// The first `computedStyleMap()` call: runs the prelude, which replaces this method, then
/// calls its replacement.
fn computed_style_map(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let proto = with_host(cx, |_, h| Ok(h.protos["Element"]))?;
    run_prelude(cx)?;
    let replaced = own(cx.vm, proto, "computedStyleMap");
    cx.call(replaced, t, a)
}

/// `(element, property)`: the computed value text where it is not the resolved value
/// `getComputedStyle` reports, else `null`. A transform keeps its functions (CSS Transforms 2
/// §11); a size stored as written (`calc-size()`, `fit-content`) keeps that text.
fn computed_text(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let prop = cx.to_string(arg(a, 1))?.to_ascii_lowercase();
    with_host(cx, |vm, h| {
        let n = h.node(vm, arg(a, 0), HostClass::Node)?;
        h.ensure_layout_for_js();
        let _lang = h.page.lang_scope();
        let Some(style) = style_for(h, n, 0) else { return Ok(JsValue::NULL) };
        let text = match prop.as_str() {
            "transform" => {
                let Some(text) = transform_list(&style.box_style.transform) else { return Ok(JsValue::NULL) };
                text
            }
            "width" | "height" | "min-width" | "min-height" | "max-width" | "max-height" => {
                let stored = PropId::from_name(&prop).and_then(|id| style.box_style.ext.as_ref()?.extra(id).map(str::to_owned));
                let Some(text) = stored else { return Ok(JsValue::NULL) };
                text
            }
            _ => return Ok(JsValue::NULL),
        };
        Ok(reify_computed_value(vm, h, &prop, &text))
    })
}

/// The computed value `css` of `prop` as the prelude's reifier takes it (CSS Typed OM §5):
/// the text itself, which `reify()` turns into a `CSSStyleValue` subclass, or `null` for an
/// empty value, which reifies `getComputedStyle`'s text instead.
pub(crate) fn reify_computed_value(vm: &mut Vm, _h: &WebHost, prop: &str, css: &str) -> JsValue {
    let css = css.trim();
    if css.is_empty() || prop.is_empty() {
        return JsValue::NULL;
    }
    vm.new_string(css)
}

/// The computed transform list, each function as CSS Typed OM serializes its component;
/// `None` when a translation mixes lengths and percentages (`getComputedStyle` then answers).
pub(crate) fn transform_list(ops: &[TransformOp]) -> Option<String> {
    if ops.is_empty() {
        return Some("none".into());
    }
    let deg = |rad: f32| format!("{}deg", num(rad.to_degrees()));
    ops.iter().map(|op| Some(match op {
        TransformOp::Translate(x, y) => format!("translate({}, {})", length(x)?, length(y)?),
        TransformOp::TranslateZ(z) => format!("translate3d(0px, 0px, {}px)", num(*z)),
        TransformOp::Scale(x, y) => format!("scale({}, {})", num(*x), num(*y)),
        TransformOp::Scale3(x, y, z) => format!("scale3d({}, {}, {})", num(*x), num(*y), num(*z)),
        TransformOp::Rotate(a) => format!("rotate({})", deg(*a)),
        TransformOp::RotateAxis { axis: [x, y, z], angle } => format!("rotate3d({}, {}, {}, {})", num(*x), num(*y), num(*z), deg(*angle)),
        TransformOp::Skew(x, y) => format!("skew({}, {})", deg(*x), deg(*y)),
        TransformOp::Matrix(m) => format!("matrix({})", m.map(num).join(", ")),
        TransformOp::Matrix3d(m) => format!("matrix3d({})", m.map(num).join(", ")),
    })).collect::<Option<Vec<_>>>().map(|parts| parts.join(" "))
}

fn length(v: &LengthPercentage) -> Option<String> {
    match v {
        LengthPercentage::Px(px) => Some(format!("{}px", num(*px))),
        LengthPercentage::Percent(p) => Some(format!("{}%", num(*p))),
        LengthPercentage::Calc(_) => None,
    }
}

/// A CSS number to six significant digits (an `f32` carries no more), at most six decimals,
/// no trailing zeros and no negative zero.
fn num(v: f32) -> String {
    let v = f64::from(v);
    if v == 0.0 || !v.is_finite() {
        return "0".into();
    }
    let p = 10f64.powi((5 - v.abs().log10().floor() as i32).clamp(0, 6));
    let r = (v * p).round() / p;
    format!("{}", if r == 0.0 { 0.0 } else { r })
}

/// The WebIDL wrappers (CSS Typed OM §4–§5). `KEY` gates the abstract interfaces'
/// constructors; `TEXT` keeps a reified value's computed text, which `toString()` returns.
const PRELUDE: &str = r#"(function () {
"use strict";
const computedText = globalThis.__makepadTypedOM;
delete globalThis.__makepadTypedOM;
const KEY = {}, TEXT = Symbol("text"), EL = Symbol("element"), LIST = Symbol("list");
const def = (o, n, v) => Object.defineProperty(o, n, { value: v, writable: true, configurable: true, enumerable: false });
const fmt = v => { const s = String(Math.round(v * 1e6) / 1e6); return s === "-0" ? "0" : s; };
const abstract = key => { if (key !== KEY) throw new TypeError("Illegal constructor"); };
const UNITS = ["number", "percent", "em", "rem", "ex", "ch", "ic", "lh", "rlh", "vw", "vh", "vi", "vb", "vmin", "vmax",
  "cqw", "cqh", "cqi", "cqb", "cqmin", "cqmax", "cm", "mm", "q", "in", "pt", "pc", "px", "deg", "grad", "rad", "turn",
  "s", "ms", "hz", "khz", "dpi", "dpcm", "dppx", "x", "fr", "svw", "svh", "lvw", "lvh", "dvw", "dvh"];
const propertyName = property => {
  property = String(property);
  const p = property.startsWith("--") ? property : property.toLowerCase();
  if (!p.startsWith("--") && !CSS.supports(p, "inherit")) throw new TypeError("Invalid property: " + property);
  return p;
};
const unitName = u => { const l = String(u).toLowerCase(); if (!UNITS.includes(l)) throw new TypeError("Invalid unit: " + u); return l === "hz" ? "Hz" : l === "khz" ? "kHz" : l === "q" ? "Q" : l; };
const unitText = u => u === "percent" ? "%" : u === "number" ? "" : u;
const numeric = v => typeof v === "number" ? new CSSUnitValue(v, "number") : v;
const list = (o, items) => { o[LIST] = items; items.forEach((v, i) => def(o, i, v)); };
const listMethods = C => {
  Object.defineProperty(C.prototype, "length", { get() { return this[LIST].length; }, configurable: true });
  def(C.prototype, Symbol.iterator, function () { return this[LIST][Symbol.iterator](); });
  for (const m of ["forEach", "keys", "values", "entries"]) def(C.prototype, m, function (...a) { return this[LIST][m](...a); });
};

class CSSStyleValue {
  constructor(key) { abstract(key); }
  toString() { return this[TEXT] ?? ""; }
  static parse(property, text) { return reify(propertyName(property), String(text)); }
  static parseAll(property, text) { return [CSSStyleValue.parse(property, text)]; }
}
class CSSUnparsedValue extends CSSStyleValue {
  constructor(members) { super(KEY); list(this, Array.from(members ?? [])); }
  toString() { return this[TEXT] ?? this[LIST].join(""); }
}
listMethods(CSSUnparsedValue);
class CSSKeywordValue extends CSSStyleValue {
  constructor(value) { super(KEY); this.value = value; }
  get value() { return this[TEXT]; }
  set value(v) { v = String(v); if (!v) throw new TypeError("Empty keyword"); this[TEXT] = v; }
}
class CSSNumericValue extends CSSStyleValue {
  constructor(key) { super(key); }
  add(...v) { return new CSSMathSum(this, ...v); }
  sub(...v) { return new CSSMathSum(this, ...v.map(x => new CSSMathNegate(x))); }
  mul(...v) { return new CSSMathProduct(this, ...v); }
  div(...v) { return new CSSMathProduct(this, ...v.map(x => new CSSMathInvert(x))); }
  min(...v) { return new CSSMathMin(this, ...v); }
  max(...v) { return new CSSMathMax(this, ...v); }
  equals(...v) { return v.every(x => String(x) === String(this)); }
  static parse(text) { const v = reifyValue(String(text).trim()); if (!(v instanceof CSSNumericValue)) throw new SyntaxError("Not a numeric value"); return v; }
}
class CSSUnitValue extends CSSNumericValue {
  constructor(value, unit) { super(KEY); this.value = value; this[EL] = unitName(unit); }
  get value() { return this[TEXT]; }
  set value(v) { v = Number(v); if (!Number.isFinite(v) && !Number.isNaN(v)) throw new TypeError("Bad value"); this[TEXT] = v; }
  get unit() { return this[EL]; }
  to(unit) { const u = unitName(unit); if (u !== this.unit) throw new TypeError("Cannot convert"); return new CSSUnitValue(this.value, u); }
  toString() { return fmt(this.value) + unitText(this.unit); }
}
class CSSMathValue extends CSSNumericValue {
  constructor(key) { super(key); }
}
const mathArgs = (o, v) => { if (!v.length) throw new SyntaxError("Empty math value"); o[LIST] = new CSSNumericArray(KEY, v.map(numeric)); };
const joined = (o, sep) => o[LIST][LIST].map(String).join(sep);
class CSSMathSum extends CSSMathValue {
  constructor(...v) { super(KEY); mathArgs(this, v); }
  get values() { return this[LIST]; }
  get operator() { return "sum"; }
  toString() { return this[TEXT] ?? `calc(${joined(this, " + ")})`; }
}
class CSSMathProduct extends CSSMathValue {
  constructor(...v) { super(KEY); mathArgs(this, v); }
  get values() { return this[LIST]; }
  get operator() { return "product"; }
  toString() { return this[TEXT] ?? `calc(${joined(this, " * ")})`; }
}
class CSSMathMin extends CSSMathValue {
  constructor(...v) { super(KEY); mathArgs(this, v); }
  get values() { return this[LIST]; }
  get operator() { return "min"; }
  toString() { return this[TEXT] ?? `min(${joined(this, ", ")})`; }
}
class CSSMathMax extends CSSMathValue {
  constructor(...v) { super(KEY); mathArgs(this, v); }
  get values() { return this[LIST]; }
  get operator() { return "max"; }
  toString() { return this[TEXT] ?? `max(${joined(this, ", ")})`; }
}
class CSSMathNegate extends CSSMathValue {
  constructor(v) { super(KEY); this[EL] = numeric(v); }
  get value() { return this[EL]; }
  get operator() { return "negate"; }
  toString() { return this[TEXT] ?? `calc(-1 * ${this[EL]})`; }
}
class CSSMathInvert extends CSSMathValue {
  constructor(v) { super(KEY); this[EL] = numeric(v); }
  get value() { return this[EL]; }
  get operator() { return "invert"; }
  toString() { return this[TEXT] ?? `calc(1 / ${this[EL]})`; }
}
class CSSMathClamp extends CSSMathValue {
  constructor(lower, value, upper) { super(KEY); this[EL] = [lower, value, upper].map(numeric); }
  get lower() { return this[EL][0]; }
  get value() { return this[EL][1]; }
  get upper() { return this[EL][2]; }
  get operator() { return "clamp"; }
  toString() { return this[TEXT] ?? `clamp(${this[EL].join(", ")})`; }
}
class CSSNumericArray {
  constructor(key, items) { abstract(key); list(this, items); }
}
listMethods(CSSNumericArray);

class CSSTransformComponent {
  constructor(key) { abstract(key); this.is2D = true; }
  toMatrix() { return new DOMMatrix(String(this)); }
}
const len = v => typeof v === "number" ? new CSSUnitValue(v, "px") : v;
class CSSTranslate extends CSSTransformComponent {
  constructor(x, y, z) { super(KEY); this.x = x; this.y = y; this.z = z ?? new CSSUnitValue(0, "px"); this.is2D = z === undefined; }
  toString() { return this.is2D ? `translate(${this.x}, ${this.y})` : `translate3d(${this.x}, ${this.y}, ${this.z})`; }
}
class CSSRotate extends CSSTransformComponent {
  constructor(...a) {
    super(KEY);
    if (a.length === 1) { this.x = numeric(0); this.y = numeric(0); this.z = numeric(1); this.angle = a[0]; }
    else { [this.x, this.y, this.z, this.angle] = a.map(numeric); this.is2D = false; }
  }
  toString() { return this.is2D ? `rotate(${this.angle})` : `rotate3d(${this.x}, ${this.y}, ${this.z}, ${this.angle})`; }
}
class CSSScale extends CSSTransformComponent {
  constructor(x, y, z) { super(KEY); [this.x, this.y] = [x, y].map(numeric); this.z = numeric(z ?? 1); this.is2D = z === undefined; }
  toString() { return this.is2D ? `scale(${this.x}, ${this.y})` : `scale3d(${this.x}, ${this.y}, ${this.z})`; }
}
class CSSSkew extends CSSTransformComponent {
  constructor(ax, ay) { super(KEY); this.ax = ax; this.ay = ay; }
  toString() { return `skew(${this.ax}, ${this.ay})`; }
}
class CSSSkewX extends CSSTransformComponent {
  constructor(ax) { super(KEY); this.ax = ax; }
  toString() { return `skewX(${this.ax})`; }
}
class CSSSkewY extends CSSTransformComponent {
  constructor(ay) { super(KEY); this.ay = ay; }
  toString() { return `skewY(${this.ay})`; }
}
class CSSPerspective extends CSSTransformComponent {
  constructor(length) { super(KEY); this.length = length; this.is2D = false; }
  toString() { return `perspective(${this.length})`; }
}
class CSSMatrixComponent extends CSSTransformComponent {
  constructor(matrix, options) { super(KEY); this.matrix = matrix; this.is2D = options?.is2D ?? matrix.is2D; }
  toString() { return this[TEXT] ?? String(this.matrix); }
  toMatrix() { return this.matrix; }
}
class CSSTransformValue extends CSSStyleValue {
  constructor(transforms) {
    super(KEY);
    const items = Array.from(transforms);
    if (!items.length || !items.every(c => c instanceof CSSTransformComponent)) throw new TypeError("Bad transform list");
    list(this, items);
  }
  get is2D() { return this[LIST].every(c => c.is2D); }
  toMatrix() { return new DOMMatrix(String(this)); }
  toString() { return this[LIST].map(String).join(" "); }
}
listMethods(CSSTransformValue);

// Top-level pieces of `text` split at `sep`, outside parentheses.
function split(text, sep) {
  const out = []; let depth = 0, start = 0;
  for (let i = 0; i < text.length; i++) {
    const c = text[i];
    if (c === "(") depth++; else if (c === ")") depth--;
    else if (depth === 0 && text.startsWith(sep, i)) { out.push(text.slice(start, i).trim()); start = i + sep.length; i += sep.length - 1; }
  }
  out.push(text.slice(start).trim());
  return out.filter(s => s !== "");
}
const UNIT = /^([+-]?(?:\d+\.?\d*|\.\d+)(?:e[+-]?\d+)?)([a-z]+|%)?$/i;
const FUNC = /^([a-z][a-z0-9-]*)\((.*)\)$/is;
function reifyValue(text) {
  const m = UNIT.exec(text);
  if (m) { try { return new CSSUnitValue(Number(m[1]), m[2] ? (m[2] === "%" ? "percent" : m[2]) : "number"); } catch (e) {} }
  if (/^-?[a-z_][a-z0-9_-]*$/i.test(text)) return new CSSKeywordValue(text);
  const f = FUNC.exec(text);
  if (f) {
    const name = f[1].toLowerCase(), args = f[2];
    let v = null;
    if (name === "calc") v = math(args.trim());
    else if (name === "min" || name === "max" || name === "clamp") {
      const parts = split(args, ",").map(reifyValue);
      if (parts.every(p => p instanceof CSSNumericValue)) v = name === "min" ? new CSSMathMin(...parts) : name === "max" ? new CSSMathMax(...parts) : parts.length === 3 ? new CSSMathClamp(...parts) : null;
    }
    if (v) { v[TEXT] = text; return v; }
  }
  const v = Object.create(CSSStyleValue.prototype); v[TEXT] = text; return v;
}
function math(text) {
  const term = t => { const v = t.startsWith("(") && t.endsWith(")") ? math(t.slice(1, -1).trim()) : reifyValue(t); return v instanceof CSSNumericValue ? v : null; };
  const sum = split(text, " + ").flatMap((p, i) => split(p, " - ").map((q, j) => [q, j > 0]));
  if (sum.length > 1) { const t = sum.map(([q, neg]) => { const v = term(q); return v && neg ? new CSSMathNegate(v) : v; }); return t.every(Boolean) ? new CSSMathSum(...t) : null; }
  const product = split(text, " * ").flatMap(p => split(p, " / ").map((q, j) => [q, j > 0]));
  if (product.length > 1) { const t = product.map(([q, inv]) => { const v = term(q); return v && inv ? new CSSMathInvert(v) : v; }); return t.every(Boolean) ? new CSSMathProduct(...t) : null; }
  return term(text);
}
function component(text) {
  const f = FUNC.exec(text); if (!f) return null;
  const name = f[1].toLowerCase(), a = split(f[2], ",").map(reifyValue);
  const px0 = () => new CSSUnitValue(0, "px");
  switch (name) {
    case "translate": return new CSSTranslate(a[0], a[1] ?? px0());
    case "translatex": return new CSSTranslate(a[0], px0());
    case "translatey": return new CSSTranslate(px0(), a[0]);
    case "translatez": return new CSSTranslate(px0(), px0(), a[0]);
    case "translate3d": return new CSSTranslate(a[0], a[1], a[2]);
    case "rotate": case "rotatez": return a.length === 1 && name === "rotate" ? new CSSRotate(a[0]) : new CSSRotate(0, 0, 1, a[0]);
    case "rotatex": return new CSSRotate(1, 0, 0, a[0]);
    case "rotatey": return new CSSRotate(0, 1, 0, a[0]);
    case "rotate3d": return new CSSRotate(a[0], a[1], a[2], a[3]);
    case "scale": return new CSSScale(a[0], a[1] ?? a[0]);
    case "scalex": return new CSSScale(a[0], 1);
    case "scaley": return new CSSScale(1, a[0]);
    case "scalez": return new CSSScale(1, 1, a[0]);
    case "scale3d": return new CSSScale(a[0], a[1], a[2]);
    case "skew": return new CSSSkew(a[0], a[1] ?? new CSSUnitValue(0, "deg"));
    case "skewx": return new CSSSkewX(a[0]);
    case "skewy": return new CSSSkewY(a[0]);
    case "perspective": return new CSSPerspective(a[0]);
    case "matrix": case "matrix3d": {
      const m = new CSSMatrixComponent(new DOMMatrixReadOnly(a.map(x => x.value)), { is2D: name === "matrix" });
      m[TEXT] = text; return m;
    }
  }
  return null;
}
function reify(property, text) {
  text = text.trim();
  if (property.startsWith("--")) { const v = new CSSUnparsedValue([text]); return v; }
  if (property === "transform" && text !== "none") {
    const parts = text.match(/[a-z0-9]+\([^()]*\)/gi) ?? [];
    const items = parts.map(component);
    if (items.length && items.every(Boolean)) return new CSSTransformValue(items);
  }
  return reifyValue(text);
}

const names = el => { const cs = getComputedStyle(el); return Array.from({ length: cs.length }, (_, i) => cs[i]).sort(); };
class StylePropertyMapReadOnly {
  constructor(key, element) { abstract(key); this[EL] = element; }
  get(property) {
    const p = propertyName(property);
    let text = computedText(this[EL], p);
    if (text === null) text = getComputedStyle(this[EL]).getPropertyValue(p);
    if (p.startsWith("--") && text === "") return undefined;
    return reify(p, text);
  }
  getAll(property) { const v = this.get(property); return v === undefined ? [] : [v]; }
  has(property) { return this.get(property) !== undefined; }
  get size() { return names(this[EL]).length; }
  entries() { return names(this[EL]).map(n => [n, this.getAll(n)])[Symbol.iterator](); }
  keys() { return names(this[EL])[Symbol.iterator](); }
  values() { return names(this[EL]).map(n => this.getAll(n))[Symbol.iterator](); }
  forEach(cb, self) { for (const [k, v] of this.entries()) cb.call(self, v, k, this); }
  [Symbol.iterator]() { return this.entries(); }
}

const all = { CSSStyleValue, CSSUnparsedValue, CSSKeywordValue, CSSNumericValue, CSSUnitValue, CSSMathValue, CSSMathSum,
  CSSMathProduct, CSSMathNegate, CSSMathInvert, CSSMathMin, CSSMathMax, CSSMathClamp, CSSNumericArray, CSSTransformValue,
  CSSTransformComponent, CSSTranslate, CSSRotate, CSSScale, CSSSkew, CSSSkewX, CSSSkewY, CSSPerspective, CSSMatrixComponent,
  StylePropertyMapReadOnly };
for (const [name, C] of Object.entries(all)) def(globalThis, name, C);
for (const unit of UNITS) {
  const name = unit === "hz" ? "Hz" : unit === "khz" ? "kHz" : unit === "q" ? "Q" : unit;
  if (unit !== "x") def(CSS, name, { [name](v) { return new CSSUnitValue(v, unit); } }[name]);
}
def(Element.prototype, "computedStyleMap", function computedStyleMap() { return new StylePropertyMapReadOnly(KEY, this); });
})();
"#;
