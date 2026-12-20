#![forbid(unsafe_code)]
//! CSS Typed OM Level 1: the `CSSStyleValue` family, the `CSS.px()`-style numeric factories,
//! `Element.prototype.computedStyleMap()`, `element.attributeStyleMap` and
//! `CSSStyleRule.prototype.styleMap`.
//!
//! The interfaces are WebIDL wrappers written in script, like the AudioWorklet ones: the
//! numeric values in [`numeric`], the other values and reification in [`values`], the
//! property maps in [`maps`]. They cost nothing until a page touches them: each global
//! interface name, each `CSS` factory and each map accessor starts as a native accessor or
//! method that runs the prelude once; it redefines them all as plain values. A computed map
//! reads the computed value text of a property (§4.4: `getComputedStyle`'s, except where the
//! computed value is not the resolved one, which [`computed_text`] gives) and reifies it (§5).

#[path = "typed_om_color.rs"] mod color;
#[path = "typed_om_maps.rs"] mod maps;
#[path = "typed_om_numeric.rs"] mod numeric;
#[path = "typed_om_values.rs"] mod values;

use super::resolved::style_for;
use crate::js_host::{accessor, arg, method, own, prop, host_parts, with_host, HostClass, WebHost};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue, ObjId};
use makepad_web_css::writing_mode::side_index;
use makepad_web_css::{ComputedStyle, LineHeight, Multiplier, Syntax, SyntaxType, serialize_computed_property, LengthOrAuto, LengthPercentage, LogicalProp, PropId, TransformOp};
use makepad_web_types::Size;

/// The first read of a global runs the prelude. Publish the same interfaces in
/// script, with a WebIDL constructor length where the script's arity differs.
macro_rules! interfaces {
    ($($name:ident $(: $length:literal)?),+ $(,)?) => {
        fn lazy_globals(vm: &mut Vm, global: ObjId) {
            $(accessor(vm, global, stringify!($name), Some(|cx, t, _| lazy_global(cx, t, stringify!($name))), None);)+
        }
        const INTERFACES: &str = stringify!(
            const all = { $($name,)+ };
            const LENGTHS = { $($($name: $length,)?)+ };
        );
    };
}

interfaces! {
    CSSStyleValue: 0, CSSUnparsedValue, CSSVariableReferenceValue, CSSKeywordValue,
    CSSNumericValue: 0, CSSUnitValue, CSSMathValue: 0, CSSMathSum, CSSMathProduct, CSSMathNegate, CSSMathInvert,
    CSSMathMin, CSSMathMax, CSSMathClamp, CSSNumericArray: 0, CSSImageValue: 0, CSSTransformValue,
    CSSTransformComponent: 0, CSSTranslate: 2, CSSRotate: 1, CSSScale: 2, CSSSkew, CSSSkewX, CSSSkewY,
    CSSPerspective, CSSMatrixComponent: 1, StylePropertyMapReadOnly: 0, StylePropertyMap: 0, CSSColorValue: 0,
    CSSRGB: 3, CSSHSL: 3, CSSHWB: 3, CSSLab: 3, CSSLCH: 3, CSSOKLab: 3, CSSOKLCH: 3, CSSColor: 2,
}

/// The `CSS` namespace factories (CSS Typed OM §5.6), by unit name.
macro_rules! lazy_factories {
    ($vm:expr, $obj:expr, $($name:literal),* $(,)?) => {
        $( accessor($vm, $obj, $name, Some(|cx, _, _| lazy_factory(cx, $name)), None); )*
    };
}

/// Accessors on an interface's prototype the prelude replaces: the first read runs it, then
/// reads the replacement.
macro_rules! lazy_accessors {
    ($vm:expr, $h:expr, $($proto:literal . $name:literal),* $(,)?) => {
        $( if let Some(proto) = $h.try_bootstrap_root_proto($proto) {
            accessor($vm, proto, $name, Some(|cx, t, _| lazy_accessor(cx, t, $name)), None);
        } )*
    };
}

pub(crate) fn install_typed_om(vm: &mut Vm, h: &mut WebHost, elem_proto: ObjId) {
    method(vm, elem_proto, "computedStyleMap", 0, computed_style_map);
    lazy_accessors!(vm, h, "HTMLElement"."attributeStyleMap", "SVGElement"."attributeStyleMap",
        "MathMLElement"."attributeStyleMap", "CSSStyleRule"."styleMap");
    let global = vm.global;
    lazy_globals(vm, global);
    let css = own(vm, global, "CSS");
    if let Some(css) = css.as_obj() {
        lazy_factories!(vm, css, "number", "percent", "em", "rem", "ex", "rex", "cap", "rcap", "ch", "rch", "ic", "ric",
            "lh", "rlh", "vw", "vh", "vi", "vb", "vmin", "vmax", "svw", "svh", "svi", "svb", "svmin", "svmax", "lvw", "lvh",
            "lvi", "lvb", "lvmin", "lvmax", "dvw", "dvh", "dvi", "dvb", "dvmin", "dvmax", "cqw", "cqh", "cqi", "cqb",
            "cqmin", "cqmax", "cm", "mm", "Q", "in", "pt", "pc", "px", "deg", "grad", "rad", "turn", "s", "ms", "Hz",
            "kHz", "dpi", "dpcm", "dppx", "fr");
    }
}

/// The `computedStyleMap` the prelude defines, which also marks a document's prelude as run.
const REPLACED: &str = "TypedOmComputedStyleMap";

/// The prelude's hooks, to which it adds `valueMap`: the `StylePropertyMapReadOnly` of a `Map`
/// from property names to their computed text and [`listing`].
const HOOKS: &str = "TypedOmHooks";

pub(crate) fn hooks(cx: &mut JsContext) -> JsResult<JsValue> {
    run_prelude(cx)?;
    let (vm, h) = host_parts(cx)?;
    let doc = crate::frames_nav::realm_doc(vm, h).unwrap_or(h.page.doc);
    Ok(h.frames.frame_protos.get(&(doc, HOOKS)).map_or(JsValue::UNDEFINED, |&hooks| JsValue::from_obj(hooks)))
}

/// Runs the prelude in the current realm, once per document, and answers its
/// `computedStyleMap`. The prelude closes over the native hooks.
fn run_prelude(cx: &mut JsContext) -> JsResult<ObjId> {
    let (doc, done) = with_host(cx, |vm, h| {
        let doc = crate::frames_nav::realm_doc(vm, h).unwrap_or(h.page.doc);
        Ok((doc, h.frames.frame_protos.get(&(doc, REPLACED)).copied()))
    })?;
    if let Some(done) = done {
        return Ok(done);
    }
    let vm = &mut *cx.vm;
    let hooks = vm.alloc_ordinary(None);
    method(vm, hooks, "computedText", 2, computed_text);
    method(vm, hooks, "customNames", 1, custom_names);
    method(vm, hooks, "writtenText", 2, written_text);
    method(vm, hooks, "parseColor", 1, parse_color);
    method(vm, hooks, "registeredSyntax", 1, registered_syntax);
    let hooks = cx.root(JsValue::from_obj(hooks));
    let source = [HEAD, values::VALUES, numeric::NUMERIC, color::COLOR, maps::MAPS, INTERFACES, TAIL].concat();
    let install = crate::cache_js::compile_function(cx, &source, "typed-om")?;
    cx.call(JsValue::from_obj(install), JsValue::UNDEFINED, &[hooks])?;
    let (vm, h) = host_parts(cx)?;
    let proto = h.proto(vm, "Element");
    let replaced = own(vm, proto, "computedStyleMap").as_obj().ok_or_else(|| vm.type_error("Typed OM is unavailable"))?;
    h.frames.frame_protos.insert((doc, REPLACED), replaced);
    h.frames.frame_protos.extend(hooks.as_obj().map(|hooks| ((doc, HOOKS), hooks)));
    Ok(replaced)
}

fn lazy_global(cx: &mut JsContext, t: JsValue, name: &str) -> JsResult<JsValue> {
    crate::cssom_extra::geometry::in_window_realm(cx, t, |cx| {
        run_prelude(cx)?;
        let global = cx.vm.global;
        Ok(own(cx.vm, global, name))
    })
}

fn lazy_factory(cx: &mut JsContext, name: &str) -> JsResult<JsValue> {
    run_prelude(cx)?;
    let global = cx.vm.global;
    let css = own(cx.vm, global, "CSS");
    Ok(css.as_obj().map_or(JsValue::UNDEFINED, |css| own(cx.vm, css, name)))
}

fn lazy_accessor(cx: &mut JsContext, t: JsValue, name: &str) -> JsResult<JsValue> {
    run_prelude(cx)?;
    prop(cx, t, name)
}

/// The first `computedStyleMap()` call: runs the prelude, which replaces this method, then
/// calls its replacement.
fn computed_style_map(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let replaced = run_prelude(cx)?;
    cx.call(JsValue::from_obj(replaced), t, a)
}

/// `(declarations, property)`: the value of the last declaration of `property` by name as it was
/// written, else `null`.
fn written_text(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let property = cx.to_string(arg(a, 1))?;
    let (vm, h) = host_parts(cx)?;
    let (_, css) = super::decl_text(vm, h, arg(a, 0))?;
    let declarations = super::parse_inline_style(&css);
    let last = declarations.iter().rev().find(|d| d.name.eq_ignore_ascii_case(&property));
    Ok(last.map_or(JsValue::NULL, |d| vm.new_string(d.declaration_value_text().trim())))
}

/// `(text)`: the `[r, g, b, a]` bytes of a CSS `<color>`, or `null` when it is none.
fn parse_color(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let text = cx.to_string(arg(a, 0))?;
    let Some(c) = makepad_web_css::parse_color_str(&text) else { return Ok(JsValue::NULL) };
    let items = [c.r, c.g, c.b, c.a].iter().map(|&v| JsValue::number(v.into())).collect();
    Ok(JsValue::from_obj(cx.vm.new_array(items)))
}

/// `(name)`: the [`listing`] of a registered custom property's syntax, `null` when unregistered.
fn registered_syntax(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let name = cx.to_string(arg(a, 0))?;
    let (vm, h) = host_parts(cx)?;
    Ok(h.engine.registry().get(&name).map_or(JsValue::NULL, |rule| vm.new_string(listing(&rule.syntax))))
}

/// How a value of a registered custom property is listed: `"one"`, `"space"` or `"comma"` for a
/// typed syntax, `"image "` before it when a value may be an image, `"*"` for the universal one.
pub(crate) fn listing(syntax: &Syntax) -> &'static str {
    let Syntax::Typed(alternatives) = syntax else { return "*" };
    let images = alternatives.iter().any(|(kind, _)| *kind == SyntaxType::Image);
    match (alternatives.iter().map(|(_, m)| *m).find(|m| *m != Multiplier::One), images) {
        (None | Some(Multiplier::One), false) => "one",
        (None | Some(Multiplier::One), true) => "image one",
        (Some(Multiplier::Space), false) => "space",
        (Some(Multiplier::Space), true) => "image space",
        (Some(Multiplier::Comma), false) => "comma",
        (Some(Multiplier::Comma), true) => "image comma",
    }
}

/// `(element)`: the names of the custom properties the element's computed style holds.
fn custom_names(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let n = h.node(vm, arg(a, 0), HostClass::Node)?;
    h.ensure_layout_for_js();
    let items = super::resolved::custom_properties(h, n, 0)
        .map(|p| p.keys().map(|name| vm.new_string(name)).collect())
        .unwrap_or_default();
    Ok(JsValue::from_obj(vm.new_array(items)))
}

/// `(element, property)`: the computed value text where it is not the resolved value
/// `getComputedStyle` reports, else `null`. A transform keeps its functions (CSS Transforms 2
/// §11); box sizes, margins, paddings, insets and gaps keep their computed length or
/// percentage (CSSOM §9 resolves them to used values).
fn computed_text(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let prop = cx.to_string(arg(a, 1))?.to_ascii_lowercase();
    let (vm, h) = host_parts(cx)?;
    let n = h.node(vm, arg(a, 0), HostClass::Node)?;
    h.ensure_layout_for_js();
    let Some(mut style) = style_for(h, n, 0) else { return Ok(JsValue::NULL) };
    if let Some(l) = h.paint_tree.find(crate::tree_build::layout_id(n)) { crate::anchor_used::take_chosen(&mut style, l); }
    let text = if prop == "transform" {
        let ops = &style.box_style.fx.transform;
        h.anim_engine(h.anim_owner_of_node(n)).and_then(|e| e.transform_text(n, ops)).or_else(|| transform_list(ops))
    } else {
        computed_value(&style, &prop)
    };
    Ok(text.filter(|s| !s.is_empty()).map_or(JsValue::NULL, |s| vm.new_string(&s)))
}

/// What [`computed_text`] gives for a property other than `transform` that `style` alone tells.
pub(crate) fn computed_value(style: &ComputedStyle, prop: &str) -> Option<String> {
    Some(match prop {
        "width" | "height" | "min-width" | "min-height" | "max-width" | "max-height" | "inline-size" | "block-size"
        | "min-inline-size" | "min-block-size" | "max-inline-size" | "max-block-size" => {
            let stored = PropId::from_name(prop).and_then(|id| style.box_style.ext.as_ref()?.extra(id).map(str::to_owned));
            stored.unwrap_or_else(|| serialize_computed_property(style, None, None, Size::ZERO, prop))
        }
        // The computed value keeps `auto`, which the resolved one reads as zero without a scroll timeline.
        "animation-duration" => {
            let durations = style.box_style.anim.as_deref().map_or(&[][..], |a| &a.animation_duration[..]);
            if durations.is_empty() { "auto".into() } else {
                durations.iter().map(|d| d.map_or_else(|| "auto".into(), |v| format!("{}s", num(v)))).collect::<Vec<String>>().join(", ")
            }
        }
        _ => {
            let ws = style.inherited.used_writing_space();
            let physical = LogicalProp::from_name(prop).map_or(prop, |l| l.resolve(ws).name());
            let b = &style.box_style;
            let paint = &*b.paint;
            let text = match physical.split_once('-') {
                // Widths keep their computed length where the style makes the used one zero, and a
                // color its currentcolor keyword.
                Some(("border", rest)) => match rest.split_once('-') {
                    Some((s, "width")) => side_index(s).map(|s| super::format_css_px(paint.border_width_computed.sides()[s])),
                    Some((s, "color")) => side_index(s).filter(|s| paint.border_color_current >> s & 1 == 1).map(|_| "currentcolor".into()),
                    _ => None,
                },
                Some(("outline", "width")) => Some(super::format_css_px(paint.outline_width_computed)),
                Some(("outline", "color")) => paint.outline_color_current.then(|| "currentcolor".into()),
                Some(("text", "decoration-color")) => paint.text_decoration_color.is_none().then(|| "currentcolor".into()),
                Some(("caret", "color")) => style.inherited.caret_color.is_none().then(|| "auto".into()),
                Some(("accent", "color")) => style.inherited.accent_color.is_none().then(|| "auto".into()),
                Some(("line", "height")) => match style.inherited.line_height {
                    LineHeight::Number(n) => Some(num(n)),
                    _ => None,
                },
                Some(("margin", s)) => side_index(s).and_then(|s| computed_size(b.margin.side(s))),
                Some(("padding", s)) => side_index(s).and_then(|s| computed_lp(b.padding.side(s))),
                _ if physical == "row-gap" => if b.limits.row_gap_normal { Some("normal".into()) } else { computed_lp(&b.limits.row_gap) },
                _ if physical == "column-gap" => if b.limits.column_gap_normal { Some("normal".into()) } else { computed_lp(&b.limits.column_gap) },
                _ => side_index(physical).and_then(|s| computed_size(b.pos.inset.side(s))),
            };
            text?
        }
    })
}

/// A computed `<length-percentage>`: percentages stay percentages; `None` for a `calc()`.
fn computed_lp(v: &LengthPercentage) -> Option<String> {
    match v {
        LengthPercentage::Px(px) => Some(super::format_css_px(*px)),
        LengthPercentage::Percent(p) => Some(format!("{}%", if *p == 0.0 { 0.0 } else { *p })),
        LengthPercentage::Calc(_) => None,
    }
}

fn computed_size(v: &LengthOrAuto) -> Option<String> {
    match v {
        LengthOrAuto::Auto => Some("auto".into()),
        LengthOrAuto::Length(l) => computed_lp(l),
        _ => None,
    }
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


/// The prelude's shared definitions: the private slots, and the helpers its parts use.
const HEAD: &str = r##"(function (hooks) {
"use strict";
const KEY = {}, TEXT = Symbol("text"), PROP = Symbol("property"), VALUE = Symbol("value"), UNIT = Symbol("unit"),
  LIST = Symbol("list"), TYPE = Symbol("type"), LOWER = Symbol("lower"), UPPER = Symbol("upper"), X = Symbol("x"),
  Y = Symbol("y"), Z = Symbol("z"), D2 = Symbol("is2D"), EL = Symbol("owner"), READ = Symbol("read"), NAMES = Symbol("names"),
  REIFY = Symbol("reify");
const def = (o, n, v) => Object.defineProperty(o, n, { value: v, writable: true, configurable: true, enumerable: false });
let scratch = null;
const abstract = key => { if (key !== KEY) throw new TypeError("Illegal constructor"); };
// WebIDL value iterators over a list-like value's members.
// A list-like value's iterable members are Array.prototype's, as WebIDL gives an indexed iterable.
const listMethods = C => {
  for (const m of ["keys", "values", "entries", "forEach"]) def(C.prototype, m, Array.prototype[m]);
  def(C.prototype, Symbol.iterator, Array.prototype.values);
};
"##;

/// Publishes the prelude's interfaces, factories and map accessors.
const TAIL: &str = r##"
// WebIDL members are enumerable. Accessors reject a receiver of the wrong interface.
const branded = (C, key, accessor) => Object.getOwnPropertyDescriptor({
  get [key]() { if (!(this instanceof C)) throw new TypeError("Illegal invocation"); return accessor.get.call(this); },
  set [key](v) { if (!(this instanceof C)) throw new TypeError("Illegal invocation"); accessor.set.call(this, v); },
}, key);
// An operation rejects a receiver of another interface before it looks at its arguments.
const guarded = (C, key, fn) => Object.defineProperty({ [key](...args) {
  if (!(this instanceof C)) throw new TypeError("Illegal invocation");
  return fn.apply(this, args);
} }[key], "length", { value: fn.length, configurable: true });
for (const [name, C] of Object.entries(all)) {
  if (name in LENGTHS) Object.defineProperty(C, "length", { value: LENGTHS[name], configurable: true });
  for (const o of [C, C.prototype]) for (const key of Object.getOwnPropertyNames(o)) {
    if (key === "constructor" || key === "prototype" || (o === C && (key === "length" || key === "name"))) continue;
    const d = Object.getOwnPropertyDescriptor(o, key);
    if (o === C.prototype && d.get) {
      const checked = branded(C, key, { get: d.get, set: d.set });
      d.get = checked.get;
      if (d.set) d.set = checked.set;
    } else if (o === C.prototype && typeof d.value === "function" && d.value !== Array.prototype[key]) d.value = guarded(C, key, d.value);
    d.enumerable = true;
    Object.defineProperty(o, key, d);
  }
  Object.defineProperty(C.prototype, Symbol.toStringTag, { value: name, configurable: true });
  def(globalThis, name, C);
}
// WebIDL iterables: a pair iterator's @@iterator is its `entries`.
def(StylePropertyMapReadOnly.prototype, Symbol.iterator, StylePropertyMapReadOnly.prototype.entries);
for (const unit of UNITS.keys()) {
  if (unit === "x") continue;
  const name = unit === "number" || unit === "percent" ? unit : UNIT_TEXT[unit] ?? unit;
  Object.defineProperty(CSS, name, { value: { [name](value) { return new CSSUnitValue(value, unit); } }[name], writable: true,
    enumerable: true, configurable: true });
}
// A registered custom property's computed value is typed by its syntax (Properties and Values §4.2).
const registeredReify = (p, t, kind = p.startsWith("--") ? hooks.registeredSyntax(p) : null) => {
  if (kind === null || kind === "*") return null;
  const toks = trim(tokenize(t));
  if (!toks.length || hasVar(toks)) return null;
  const parts = kind.endsWith("one") ? [toks] : splitComponents(toks, kind.endsWith("comma") ? "," : "ws");
  return parts.map(part => {
    const text = part.map(x => x.raw).join("");
    return reifyTokens(kind.startsWith("image") && /^url\(/i.test(text) ? "background-image" : "width", part, text);
  });
};
hooks.valueMap = values => {
  const m = computedStyleMap.call(values), plainReify = m[REIFY];
  return Object.assign(m, { [READ]: p => values.get(p)?.[0] ?? null, [NAMES]: () => [...values.keys()],
    [REIFY]: (p, t) => registeredReify(p, t, values.get(p)[1]) ?? plainReify(p, t) });
};
const computedStyleMapRegistered = { computedStyleMap() {
  if (!(this instanceof Element)) throw new TypeError("Illegal invocation");
  const known = computedMaps.has(this), m = computedStyleMap.call(this);
  if (!known) { const plainReify = m[REIFY]; m[REIFY] = (p, t) => registeredReify(p, t) ?? plainReify(p, t); }
  return m;
} }.computedStyleMap;
Object.defineProperty(Element.prototype, "computedStyleMap", { value: computedStyleMapRegistered, writable: true, enumerable: true, configurable: true });
const getter = (o, name) => ({ get: Object.getOwnPropertyDescriptor(o, name).get, enumerable: true, configurable: true });
const attributeMapOf = getter(attributeStyleMap, "attributeStyleMap").get;
for (const C of [globalThis.HTMLElement, globalThis.SVGElement, globalThis.MathMLElement])
  if (C) Object.defineProperty(C.prototype, "attributeStyleMap", { enumerable: true, configurable: true, get: Object.getOwnPropertyDescriptor({
    get attributeStyleMap() { if (!(this instanceof C)) throw new TypeError("Illegal invocation"); return attributeMapOf.call(this); } }, "attributeStyleMap").get });
if (globalThis.CSSStyleRule) Object.defineProperty(CSSStyleRule.prototype, "styleMap", getter(styleMap, "styleMap"));
});
"##;

#[cfg(test)]
mod tests {
    use super::super::resolved::tests::eval_on;

    #[test]
    fn lazy_web_interfaces_preserve_page_globals() {
        let source = r#"const names = ['__makepadSheets', '__makepadTypedOM', '__makepadGeometry'];
            for (const name of names) window[name] = name;
            [document.styleSheets[0].media.mediaText, String(CSS.px(3)), new DOMMatrix('scale(2)').a,
             names.every(name => window[name] === name)].join('|')"#;
        assert_eq!(eval_on("<style media='SCREEN'>p { color: red }</style>", source).as_deref(), Some("screen|3px|2|true"));
    }

    #[test]
    fn typed_om_lists_and_custom_values_retain_their_grammar() {
        let html = r#"<!doctype html><style>
            @property --space { syntax: "<length>+"; initial-value: 0px; inherits: false }
            @property --comma { syntax: "<length>#"; initial-value: 0px; inherits: false }
            </style><div id=d style="--space: 2px 3px; --comma: 4px, 5px"></div>"#;
        let source = r#"const m = d.computedStyleMap(), lengths = name => m.getAll(name).map(v => v.value).join(',');
            let rejected;
            try { d.attributeStyleMap.set('--space', CSS.px(7)); } catch (e) { rejected = e.name; }
            [lengths('--space'), lengths('--comma'), rejected, CSSStyleValue.length, CSSRotate.length,
             CSSTranslate.length, CSSRGB.length].join('|')"#;
        assert_eq!(eval_on(html, source).as_deref(), Some("2,3|4,5|TypeError|0|1|2|3"));
    }

    #[test]
    fn typed_om_numeric_math_property_maps_and_dom_matrix() {
        let html = r#"<!doctype html><div id="d"></div>"#;
        let source = r#"const sum = CSS.px(1).add(CSS.in(1)).toSum('px'), mm = CSS.cm(1).to('mm');
            d.attributeStyleMap.set('width', CSS.px(42));
            let rejected; try { d.attributeStyleMap.set('width', CSS.deg(1)); } catch (e) { rejected = e.name; }
            const m = new DOMMatrix('translate(10px, 20px) scale(2)'), p = m.transformPoint({x: 1, y: 1});
            [String(CSS.px(10).add(CSS.percent(5))), mm.value + mm.unit, sum.values[0].value,
             JSON.stringify(CSS.px(2).mul(CSS.px(3)).type()), d.style.width, rejected, `${p.x},${p.y}`, String(m),
             m.inverse().a].join('|')"#;
        assert_eq!(eval_on(html, source).as_deref(),
            Some(r#"calc(10px + 5%)|10mm|97|{"length":2}|42px|TypeError|12,22|matrix(2, 0, 0, 2, 10, 20)|0.5"#));
    }
}
