#![forbid(unsafe_code)]
//! CSS Typed OM §4.1–§4.2 and §4.5–§4.6 in script: `CSSStyleValue` and its non-numeric
//! subclasses (`CSSUnparsedValue`, `CSSVariableReferenceValue`, `CSSKeywordValue`,
//! `CSSImageValue`), the transform values (`CSSTransformValue` and its components, whose
//! `toMatrix()` builds on `DOMMatrix`), and the reification of CSS text (§5). Part of the
//! prelude [`super::prelude`] joins.

pub(super) const VALUES: &str = r##"
class CSSStyleValue {
  constructor(key) { abstract(key); }
  toString() { return this[TEXT] ?? ""; }
  static parse(property, cssText) { return parseValues(property, cssText, false); }
  static parseAll(property, cssText) { return parseValues(property, cssText, true); }
}
// A list-like value (§4.2, §4.6): indexed members a Proxy exposes, with the WebIDL indexed
// setter (replace, or append one past the end) when `check` converts a new member.
const indexed = (o, items, check) => {
  o[LIST] = items;
  return new Proxy(o, {
    get(t, k, r) { const i = index(k); return i === null ? Reflect.get(t, k, r) : t[LIST][i]; },
    set(t, k, v, r) {
      const i = index(k);
      if (i === null) return Reflect.set(t, k, v, r);
      if (!check) return false;
      if (i > t[LIST].length) throw new RangeError("Index out of range");
      t[LIST][i] = check(v);
      return true;
    },
    has(t, k) { const i = index(k); return i === null ? Reflect.has(t, k) : i < t[LIST].length; },
    getOwnPropertyDescriptor(t, k) {
      const i = index(k);
      if (i === null) return Reflect.getOwnPropertyDescriptor(t, k);
      return i < t[LIST].length ? { value: t[LIST][i], writable: !!check, enumerable: true, configurable: true } : undefined;
    },
    defineProperty(t, k, d) { return index(k) === null && Reflect.defineProperty(t, k, d); },
    deleteProperty(t, k) { return index(k) === null ? Reflect.deleteProperty(t, k) : !(index(k) < t[LIST].length); },
    ownKeys(t) { return [...t[LIST].keys()].map(String).concat(Reflect.ownKeys(t)); },
  });
};
const index = k => { if (typeof k !== "string") return null; const n = Number(k); return Number.isInteger(n) && n >= 0 && String(n) === k ? n : null; };

const segment = v => v instanceof CSSVariableReferenceValue ? v : String(v);
class CSSUnparsedValue extends CSSStyleValue {
  constructor(members) {
    super(KEY);
    if (members === undefined || members === null || typeof members[Symbol.iterator] !== "function") throw new TypeError("Expected a sequence");
    return indexed(this, Array.from(members, segment), segment);
  }
  get length() { return this[LIST].length; }
  // A fallback that leads back to a value being serialized contributes nothing.
  toString() {
    if (serializing.has(this)) return "";
    serializing.add(this);
    try {
      let out = "", last = null;
      for (const seg of this[LIST]) {
        const toks = seg instanceof CSSVariableReferenceValue ? [{ t: "fn" }, { t: ")" }] : tokenize(seg);
        if (!toks.length) continue;
        if (last && needsComment(last, toks[0])) out += "/**/";
        out += String(seg);
        last = toks[toks.length - 1];
      }
      return out;
    } finally { serializing.delete(this); }
  }
}
const serializing = new Set();
listMethods(CSSUnparsedValue);
// CSS Syntax 3 §9: whether serializing token `b` right after `a` needs a comment between
// them so the text tokenizes back the same.
function needsComment(a, b) {
  const k = t => t.t === "delim" ? t.v : t.t;
  const x = k(a), y = k(b);
  const identLike = ["ident", "fn", "url", "-", "num", "pct", "dim"];
  if (x === "ident") return identLike.includes(y) || y === "(";
  if (x === "hash" || x === "dim") return identLike.includes(y);
  if (x === "#" || x === "-") return identLike.includes(y);
  if (x === "num") return ["ident", "fn", "url", "num", "pct", "dim", "%"].includes(y);
  if (x === "@") return ["ident", "fn", "url", "-"].includes(y);
  if (x === "." || x === "+") return ["num", "pct", "dim"].includes(y);
  if (x === "/") return y === "*";
  return false;
}
const customName = v => { v = String(v); if (!v.startsWith("--")) throw new TypeError("Invalid custom property name: " + v); return v; };
class CSSVariableReferenceValue {
  constructor(variable, fallback = null) {
    this[VALUE] = customName(variable);
    if (fallback !== null && !(fallback instanceof CSSUnparsedValue)) throw new TypeError("The fallback must be a CSSUnparsedValue");
    this[LIST] = fallback;
  }
  get variable() { return this[VALUE]; }
  set variable(v) { this[VALUE] = customName(v); }
  get fallback() { return this[LIST]; }
  toString() { const name = CSS.escape(this[VALUE]); return this[LIST] === null ? `var(${name})` : `var(${name},${this[LIST]})`; }
}
class CSSKeywordValue extends CSSStyleValue {
  constructor(value) { super(KEY); this.value = value; }
  get value() { return this[VALUE]; }
  set value(v) { v = String(v); if (!v) throw new TypeError("A keyword cannot be empty"); this[VALUE] = v; }
  toString() { return CSS.escape(this[VALUE]); }
}
const keywordish = v => v instanceof CSSKeywordValue ? v : new CSSKeywordValue(v);
class CSSImageValue extends CSSStyleValue {
  constructor(key) { super(key); }
}

// §4.7 transform components. A component checks each argument's type, as its constructor
// and setters do; `is2D` is writable except where the component fixes it.
const typed = (v, base, percent, what) => {
  v = rectify(v);
  if (!matchesType(typeOf(v), base, percent)) throw new TypeError(what + " has the wrong type");
  return v;
};
const lengthPct = v => { if (!(v instanceof CSSNumericValue)) throw new TypeError("Expected a CSSNumericValue"); return typed(v, "length", true, "A length-percentage"); };
const length = v => { if (!(v instanceof CSSNumericValue)) throw new TypeError("Expected a CSSNumericValue"); return typed(v, "length", false, "A length"); };
const angle = v => { if (!(v instanceof CSSNumericValue)) throw new TypeError("Expected a CSSNumericValue"); return typed(v, "angle", false, "An angle"); };
const number = v => typed(v, null, false, "A number");
// A component's argument in px, deg or a number for toMatrix(); TypeError when relative.
const resolved = (v, unit) => {
  const sum = sumValue(v), item = sum && sum.length === 1 && itemUnitValue(sum[0]), out = item && convertTo(item, unit);
  if (!out) throw new TypeError("Cannot resolve " + v + " without an element");
  return out.value;
};
class CSSTransformComponent {
  constructor(key) { abstract(key); this[D2] = true; }
  toString() { return ""; }
  get is2D() { return this[D2]; }
  set is2D(v) { this[D2] = !!v; }
  toMatrix() { const m = new DOMMatrix(); matrixOf(this, m); return m; }
}
class CSSTranslate extends CSSTransformComponent {
  constructor(x, y, z) {
    super(KEY);
    [this[X], this[Y]] = [lengthPct(x), lengthPct(y)];
    this[Z] = z === undefined ? new CSSUnitValue(0, "px") : length(z);
    this[D2] = z === undefined;
  }
  get x() { return this[X]; } set x(v) { this[X] = lengthPct(v); }
  get y() { return this[Y]; } set y(v) { this[Y] = lengthPct(v); }
  get z() { return this[Z]; } set z(v) { this[Z] = length(v); }
  toString() { return this[D2] ? `translate(${this[X]}, ${this[Y]})` : `translate3d(${this[X]}, ${this[Y]}, ${this[Z]})`; }
}
class CSSRotate extends CSSTransformComponent {
  constructor(...a) {
    super(KEY);
    if (a.length === 1) { [this[X], this[Y], this[Z]] = [0, 0, 1].map(v => new CSSUnitValue(v, "number")); this[VALUE] = angle(a[0]); }
    else if (a.length === 4) { [this[X], this[Y], this[Z]] = a.slice(0, 3).map(number); this[VALUE] = angle(a[3]); this[D2] = false; }
    else throw new TypeError("CSSRotate takes an angle or x, y, z and an angle");
  }
  get x() { return this[X]; } set x(v) { this[X] = number(v); }
  get y() { return this[Y]; } set y(v) { this[Y] = number(v); }
  get z() { return this[Z]; } set z(v) { this[Z] = number(v); }
  get angle() { return this[VALUE]; } set angle(v) { this[VALUE] = angle(v); }
  toString() { return this[D2] ? `rotate(${this[VALUE]})` : `rotate3d(${this[X]}, ${this[Y]}, ${this[Z]}, ${this[VALUE]})`; }
}
class CSSScale extends CSSTransformComponent {
  constructor(x, y, z) {
    super(KEY);
    [this[X], this[Y]] = [number(x), number(y)];
    this[Z] = z === undefined ? new CSSUnitValue(1, "number") : number(z);
    this[D2] = z === undefined;
  }
  get x() { return this[X]; } set x(v) { this[X] = number(v); }
  get y() { return this[Y]; } set y(v) { this[Y] = number(v); }
  get z() { return this[Z]; } set z(v) { this[Z] = number(v); }
  toString() { return this[D2] ? `scale(${this[X]}, ${this[Y]})` : `scale3d(${this[X]}, ${this[Y]}, ${this[Z]})`; }
}
const isZero = v => v instanceof CSSUnitValue && v.value === 0;
class CSSSkew extends CSSTransformComponent {
  constructor(ax, ay) { super(KEY); [this[X], this[Y]] = [angle(ax), angle(ay)]; }
  get ax() { return this[X]; } set ax(v) { this[X] = angle(v); }
  get ay() { return this[Y]; } set ay(v) { this[Y] = angle(v); }
  get is2D() { return true; } set is2D(v) {}
  toString() { return isZero(this[Y]) ? `skew(${this[X]})` : `skew(${this[X]}, ${this[Y]})`; }
}
class CSSSkewX extends CSSTransformComponent {
  constructor(ax) { super(KEY); this[X] = angle(ax); }
  get ax() { return this[X]; } set ax(v) { this[X] = angle(v); }
  get is2D() { return true; } set is2D(v) {}
  toString() { return `skewX(${this[X]})`; }
}
class CSSSkewY extends CSSTransformComponent {
  constructor(ay) { super(KEY); this[Y] = angle(ay); }
  get ay() { return this[Y]; } set ay(v) { this[Y] = angle(v); }
  get is2D() { return true; } set is2D(v) {}
  toString() { return `skewY(${this[Y]})`; }
}
const perspectiveLength = v => {
  if (v instanceof CSSNumericValue) return length(v);
  if (typeof v === "string" || v instanceof CSSKeywordValue) {
    const k = keywordish(v);
    if (k.value.toLowerCase() !== "none") throw new TypeError("The only keyword a perspective takes is none");
    return k;
  }
  throw new TypeError("Expected a length or none");
};
class CSSPerspective extends CSSTransformComponent {
  constructor(length) { super(KEY); this[VALUE] = perspectiveLength(length); this[D2] = false; }
  get length() { return this[VALUE]; } set length(v) { this[VALUE] = perspectiveLength(v); }
  get is2D() { return false; } set is2D(v) {}
  toString() {
    const l = this[VALUE];
    return `perspective(${l instanceof CSSUnitValue && l.value < 0 ? `calc(${l})` : l})`;
  }
}
// The `matrix` attribute is a DOMMatrix: a read-only argument is copied into one.
const matrixArg = m => {
  if (!(m instanceof DOMMatrixReadOnly)) throw new TypeError("Expected a DOMMatrixReadOnly");
  return m instanceof DOMMatrix ? m : DOMMatrix.fromMatrix(m);
};
class CSSMatrixComponent extends CSSTransformComponent {
  constructor(matrix, options) {
    super(KEY);
    this[VALUE] = matrixArg(matrix);
    const is2D = options === undefined || options === null ? undefined : options.is2D;
    this[D2] = is2D === undefined ? this[VALUE].is2D : !!is2D;
  }
  get matrix() { return this[VALUE]; } set matrix(v) { this[VALUE] = matrixArg(v); }
  toString() {
    const m = this[VALUE];
    return this[D2] ? `matrix(${[m.a, m.b, m.c, m.d, m.e, m.f].map(fmt).join(", ")})`
      : `matrix3d(${Array.from(m.toFloat64Array(), fmt).join(", ")})`;
  }
}
// §4.7: post-multiplies `m` by component `c`'s matrix, flattened to 2D when it is 2D.
function matrixOf(c, m) {
  const d2 = c.is2D;
  if (c instanceof CSSTranslate) m.translateSelf(resolved(c.x, "px"), resolved(c.y, "px"), d2 ? 0 : resolved(c.z, "px"));
  else if (c instanceof CSSRotate) {
    if (d2) m.rotateSelf(resolved(c.angle, "deg"));
    else m.rotateAxisAngleSelf(resolved(c.x, "number"), resolved(c.y, "number"), resolved(c.z, "number"), resolved(c.angle, "deg"));
  } else if (c instanceof CSSScale) m.scaleSelf(resolved(c.x, "number"), resolved(c.y, "number"), d2 ? 1 : resolved(c.z, "number"));
  else if (c instanceof CSSSkew) { const t = new DOMMatrix([1, Math.tan(resolved(c.ay, "rad")), Math.tan(resolved(c.ax, "rad")), 1, 0, 0]); m.multiplySelf(t); }
  else if (c instanceof CSSSkewX) m.skewXSelf(resolved(c.ax, "deg"));
  else if (c instanceof CSSSkewY) m.skewYSelf(resolved(c.ay, "deg"));
  else if (c instanceof CSSPerspective) {
    if (c.length instanceof CSSNumericValue) { const p = new DOMMatrix(); p.m34 = -1 / Math.max(1, resolved(c.length, "px")); m.multiplySelf(p); }
  } else {
    const x = c.matrix;
    m.multiplySelf(d2 ? new DOMMatrix([x.a, x.b, x.c, x.d, x.e, x.f]) : DOMMatrix.fromMatrix(x));
  }
}
const component = v => { if (!(v instanceof CSSTransformComponent)) throw new TypeError("Expected a CSSTransformComponent"); return v; };
class CSSTransformValue extends CSSStyleValue {
  constructor(transforms) {
    super(KEY);
    if (transforms === undefined || transforms === null || typeof transforms[Symbol.iterator] !== "function") throw new TypeError("Expected a sequence");
    const items = Array.from(transforms, component);
    if (!items.length) throw new TypeError("A transform needs a component");
    return indexed(this, items, component);
  }
  get length() { return this[LIST].length; }
  get is2D() { return this[LIST].every(c => c.is2D); }
  toMatrix() { const m = new DOMMatrix(); for (const c of this[LIST]) matrixOf(c, m); return m; }
  toString() { return this[LIST].map(String).join(" "); }
}
listMethods(CSSTransformValue);

// §5: reification. `text` is a serialized value of `property`; the result is the most
// specific CSSStyleValue CSS Typed OM 1 defines for it, else a plain CSSStyleValue.
const CSS_WIDE = ["initial", "inherit", "unset", "revert", "revert-layer"];
const plain = (property, text) => { const v = Object.create(CSSStyleValue.prototype); v[TEXT] = text; v[PROP] = property; return v; };
const hasVar = toks => toks.some(t => t.t === "fn" && (t.v.toLowerCase() === "var" || t.v.toLowerCase() === "env"));
// §5.4.1: tokens with var() references as a CSSUnparsedValue of strings and references.
function unparsed(toks) {
  const out = [];
  let text = "";
  for (let i = 0; i < toks.length; i++) {
    const t = toks[i];
    if (t.t === "fn" && t.v.toLowerCase() === "var") {
      const end = matchParen(toks, i), inner = toks.slice(i + 1, end);
      const comma = inner.findIndex(x => x.t === ",");
      const name = trim(comma < 0 ? inner : inner.slice(0, comma));
      if (name.length === 1 && name[0].t === "ident" && name[0].v.startsWith("--")) {
        if (text) out.push(text);
        text = "";
        out.push(new CSSVariableReferenceValue(name[0].v, comma < 0 ? null : unparsed(inner.slice(comma + 1))));
        i = end;
        continue;
      }
    }
    text += t.raw;
  }
  if (text) out.push(text);
  return new CSSUnparsedValue(out);
}
const IMAGE_PROPS = ["background-image", "border-image-source", "list-style-image", "mask-image", "mask-border-source",
  "shape-outside", "content", "cursor"];
function reifyTokens(property, toks, text) {
  if (property.startsWith("--") || hasVar(toks)) return unparsed(toks);
  // A size of one length or percentage serializes with its second `auto` axis.
  if (SIZE_PAIRS.has(property)) {
    const axes = splitComponents(toks, "ws");
    if (axes.length === 2 && axes[1].length === 1 && axes[1][0].t === "ident" && axes[1][0].v.toLowerCase() === "auto"
        && !(axes[0].length === 1 && axes[0][0].t === "ident")) toks = axes[0];
  }
  if (toks.length === 1 && toks[0].t === "ident" && CSS_WIDE.includes(toks[0].v.toLowerCase())) return new CSSKeywordValue(toks[0].v.toLowerCase());
  if (!toks.length || UNREIFIED.has(property) || (isShorthand(property) && !LOGICAL_SHORTHAND.test(property))) return plain(property, text);
  if (toks.length === 1 && toks[0].t === "ident") {
    const k = toks[0].v, l = k.toLowerCase();
    if (property === "transition-property" && l !== "none") return plain(property, text);
    if ((NO_KEYWORDS.has(property) && !GENERIC_KEYWORDS.has(l)) || (l !== "currentcolor" && CSS.supports("color", k))) return plain(property, text);
    return new CSSKeywordValue(k);
  }
  const numeric = !NO_NUMBERS.has(property) && reifyNumeric(toks);
  if (numeric) return numeric;
  if (property === "transform") { const t = reifyTransform(toks); if (t) return t; }
  if (IMAGE_PROPS.includes(property) && toks[0].t === "fn" && matchParen(toks, 0) === toks.length - 1 && /^(url|.*gradient)$/i.test(toks[0].v)
      || IMAGE_PROPS.includes(property) && toks.length === 1 && toks[0].t === "url") {
    const v = Object.create(CSSImageValue.prototype); v[TEXT] = text; v[PROP] = property; return v;
  }
  return plain(property, text);
}
// Whether `property` is a shorthand: setting it declares several properties. (A logical
// property declares its physical one, and the list-valued `background-position` its two
// axes; both reify as longhands.)
const shorthands = new Map();
const isShorthand = property => {
  let v = shorthands.get(property);
  if (v === undefined) {
    v = probeStyle(property, "inherit") > 1 && !LIST_VALUED.has(property);
    shorthands.set(property, v);
  }
  return v;
};
// Properties whose identifiers are names or colours CSS Typed OM 1 does not reify, and
// whose numbers it leaves as text (both the base CSSStyleValue).
const NO_KEYWORDS = new Set(["font-family", "font-feature-settings", "font-variation-settings", "grid-template-areas", "quotes",
  "will-change", "counter-reset", "counter-increment", "counter-set", "anchor-name", "position-anchor", "view-transition-name"]);
// The keywords of a property that takes names or colours, which are keywords all the same.
const GENERIC_KEYWORDS = new Set(["none", "normal", "auto"]);
// The block and inline shorthands of the margin, padding, inset and border sides behave as
// longhands: their value is one typed value when both sides agree. `PAIR_SHORTHAND` are those
// that take a numeric value; the others (`border-block` and its sides) take keywords only.
const LOGICAL_SHORTHAND = /^(?:(?:margin|padding|inset|border)-(?:block|inline)(?:-(?:start|end))?|border-(?:block|inline)-(?:width|style|color))$/;
const PAIR_SHORTHAND = /^(?:(margin|padding|inset)-(block|inline)|border-(block|inline)-(width|style|color))$/;
const SIZE_PAIRS = new Set(["background-size", "mask-size"]);
const NO_NUMBERS = new Set(["font-feature-settings", "font-variation-settings", "grid-row-start", "grid-row-end", "grid-column-start",
  "grid-column-end"]);
// Longhands whose grammar CSS Typed OM 1 reifies no value of.
const UNREIFIED = new Set(["vertical-align"]);
// Properties whose computed value is a list Typed OM 1 has no type for, though it may serialize as one value.
const UNREIFIED_COMPUTED = new Set(["border-image-outset", "border-image-repeat", "border-image-slice", "border-image-width",
  "border-top-left-radius", "border-top-right-radius", "border-bottom-left-radius", "border-bottom-right-radius",
  "column-rule-style", "column-rule-width", "scroll-snap-align"]);
function reifyTransform(toks) {
  const items = [];
  for (let i = 0; i < toks.length; i++) {
    if (toks[i].t === "ws") continue;
    if (toks[i].t !== "fn") return null;
    const end = matchParen(toks, i), c = transformComponent(toks.slice(i, end + 1));
    if (!c) return null;
    items.push(c);
    i = end;
  }
  return items.length ? new CSSTransformValue(items) : null;
}
// §5.2: a transform function as its CSSTransformComponent.
function transformComponent(toks) {
  const name = toks[0].v.toLowerCase(), args = splitComponents(toks.slice(1, -1));
  if (name === "perspective" && args.length === 1 && args[0].length === 1 && args[0][0].t === "ident" && args[0][0].v.toLowerCase() === "none")
    return new CSSPerspective(new CSSKeywordValue("none"));
  const a = args.map(reifyNumeric);
  if (a.some(v => !v)) return null;
  const px0 = () => new CSSUnitValue(0, "px"), n = v => new CSSUnitValue(v, "number");
  try {
    switch (name) {
      case "translate": return new CSSTranslate(a[0], a[1] ?? px0());
      case "translatex": return new CSSTranslate(a[0], px0());
      case "translatey": return new CSSTranslate(px0(), a[0]);
      case "translatez": return new CSSTranslate(px0(), px0(), a[0]);
      case "translate3d": return new CSSTranslate(a[0], a[1], a[2]);
      case "rotate": return a.length === 1 ? new CSSRotate(a[0]) : null;
      case "rotatez": return new CSSRotate(n(0), n(0), n(1), a[0]);
      case "rotatex": return new CSSRotate(n(1), n(0), n(0), a[0]);
      case "rotatey": return new CSSRotate(n(0), n(1), n(0), a[0]);
      case "rotate3d": return new CSSRotate(a[0], a[1], a[2], a[3]);
      case "scale": return new CSSScale(a[0], a[1] ?? a[0]);
      case "scalex": return new CSSScale(a[0], n(1));
      case "scaley": return new CSSScale(n(1), a[0]);
      case "scalez": return new CSSScale(n(1), n(1), a[0]);
      case "scale3d": return new CSSScale(a[0], a[1], a[2]);
      case "skew": return new CSSSkew(a[0], a[1] ?? new CSSUnitValue(0, "deg"));
      case "skewx": return new CSSSkewX(a[0]);
      case "skewy": return new CSSSkewY(a[0]);
      case "perspective": return new CSSPerspective(a[0]);
      case "matrix": case "matrix3d": {
        const vals = a.map(v => v instanceof CSSUnitValue && v.unit === "number" ? v.value : NaN);
        if (vals.some(Number.isNaN) || (vals.length !== 6 && vals.length !== 16)) return null;
        return new CSSMatrixComponent(new DOMMatrixReadOnly(vals), { is2D: name === "matrix" });
      }
    }
  } catch (e) { if (!(e instanceof TypeError)) throw e; }
  return null;
}
const reify = (property, text) => reifyTokens(property, trim(tokenize(text)), text.trim());
// The iterations of a list-valued property's value (§5.1 "subdivide into iterations").
const iterations = (property, text) => {
  const toks = trim(tokenize(text));
  if (!LIST_VALUED.has(property) || hasVar(toks)) return [reifyTokens(property, toks, text.trim())];
  const parts = splitComponents(toks).map(part => reifyTokens(property, part, part.map(t => t.raw).join("")));
  // A list of values Typed OM 1 has no type for is one unsupported value, not several.
  return parts.length > 1 && parts.every(v => Object.getPrototypeOf(v) === CSSStyleValue.prototype) ? [plain(property, text.trim())] : parts;
};
const LIST_VALUED = new Set(["animation-composition", "animation-delay", "animation-direction", "animation-duration",
  "animation-fill-mode", "animation-iteration-count", "animation-name", "animation-play-state", "animation-timing-function",
  "animation-timeline", "animation-range-start", "animation-range-end", "background-attachment", "background-blend-mode",
  "background-clip", "background-image", "background-origin", "background-position", "background-position-x",
  "background-position-y", "background-repeat", "background-size", "mask-clip", "mask-composite", "mask-image", "mask-mode",
  "mask-origin", "mask-position", "mask-repeat", "mask-size", "transition-behavior", "transition-delay", "transition-duration",
  "transition-property", "transition-timing-function", "scroll-timeline-axis", "scroll-timeline-name", "view-timeline-axis",
  "view-timeline-inset", "view-timeline-name", "box-shadow", "text-shadow", "font-family", "will-change"]);

// §4.1 property names: a custom property as written, else ASCII lowercase and supported.
const propertyName = property => {
  property = String(property);
  if (property.startsWith("--")) return property;
  const p = property.toLowerCase();
  if (!CSS.supports(p, "inherit")) throw new TypeError("Invalid property: " + property);
  return p;
};
function parseValues(property, cssText, all) {
  const p = propertyName(property);
  const text = String(cssText);
  if ((p.startsWith("--") && !text.trim()) || !CSS.supports(p, text)) throw new TypeError(`Invalid value for ${p}: ${text}`);
  const values = iterations(p, specified(p, text));
  for (const v of values) if (v instanceof CSSStyleValue && !(v instanceof CSSNumericValue)) v[PROP] ??= p;
  return all ? values : values[0];
}
"##;
