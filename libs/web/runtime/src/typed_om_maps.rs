#![forbid(unsafe_code)]
//! CSS Typed OM §4 in script: `StylePropertyMapReadOnly` (an element's computed values,
//! `computedStyleMap()`) and `StylePropertyMap` (a declaration block's declared values,
//! `element.attributeStyleMap` and `CSSStyleRule.styleMap`), with the internal
//! representation a value takes when set (§4.4.1 "create an internal representation").
//! Part of the prelude [`super::prelude`] joins.

pub(super) const MAPS: &str = r##"
// Apply the declaration to the same scratch style for serialization and shorthand queries.
// With no property to read, report the number of longhands instead.
function probeStyle(property, text, key) {
  scratch ??= document.createElement("div").style;
  scratch.cssText = "";
  scratch.setProperty(property, text);
  const result = key === undefined ? scratch.length : scratch.getPropertyValue(key);
  scratch.cssText = "";
  return result;
}
function specified(property, text) {
  return probeStyle(property, text, property) || text;
}
const supports = (p, text) => p.startsWith("--") || CSS.supports(p, text);
// §4.4.1: the CSS text `value` sets `property` to, or a TypeError when it does not match
// the property's grammar. A numeric value out of the property's range is wrapped in calc().
// `listed`: one of several values of a list-valued property, which takes no CSS-wide keyword
// and no var() reference.
function internalText(p, v, listed) {
  // §4.4.2: a custom property takes only CSSUnparsedValue objects, whatever their origin.
  if (p.startsWith("--") && v instanceof CSSStyleValue) {
    if (!(v instanceof CSSUnparsedValue)) throw new TypeError(`Invalid value for ${p}: ${v}`);
    if (listed) throw new TypeError("Cannot append an unparsed value");
    return String(v);
  }
  if (!(v instanceof CSSStyleValue)) {
    const s = String(v);
    if (!supports(p, s) || (listed && (CSS_WIDE.includes(s.trim().toLowerCase()) || hasVar(tokenize(s)))))
      throw new TypeError(`Invalid value for ${p}: ${s}`);
    return s;
  }
  if (v[PROP] !== undefined && v[PROP] !== p) throw new TypeError(`A value of ${v[PROP]} cannot be set on ${p}`);
  // A shorthand takes keywords, var() references and its own unsupported values, not typed ones.
  if ((v instanceof CSSNumericValue || v instanceof CSSTransformValue) && !p.startsWith("--") && !PAIR_SHORTHAND.test(p) && isShorthand(p))
    throw new TypeError(`${p} is a shorthand`);
  if (v instanceof CSSNumericValue && NO_NUMBERS.has(p)) throw new TypeError(`${p} takes no number`);
  if (v instanceof CSSNumericValue && p === "shape-image-threshold" && v.type().percent) throw new TypeError(`${p} takes no percentage`);
  const text = String(v);
  if (v instanceof CSSUnparsedValue) { if (listed) throw new TypeError("Cannot append an unparsed value"); return text; }
  if (v instanceof CSSKeywordValue) {
    const wide = CSS_WIDE.includes(v.value.toLowerCase());
    if (wide && listed) throw new TypeError("Cannot append a CSS-wide keyword");
    if (wide || supports(p, text)) return text;
  } else if (v instanceof CSSUnitValue && !p.startsWith("--")) {
    const calc = `calc(${text})`;
    if (v.unit === "number" ? supports(p, text) && supports(p, calc) : supports(p, text)) return text;
    if (v.unit !== "fr" && supports(p, calc)) return calc;
  } else if (v[PROP] === p || supports(p, text)) return text;
  throw new TypeError(`Invalid value for ${p}: ${text}`);
}

class StylePropertyMapReadOnly {
  constructor(key) { abstract(key); }
  get(property) { const p = propertyName(property), t = this[READ](p); return t === null ? undefined : this[REIFY](p, t)[0]; }
  getAll(property) { const p = propertyName(property), t = this[READ](p); return t === null ? [] : this[REIFY](p, t); }
  [REIFY](p, t) { return iterations(p, t); }
  has(property) { return this[READ](propertyName(property)) !== null; }
  get size() { return this[NAMES]().length; }
  entries() { return this[NAMES]().map(n => [n, this.getAll(n)])[Symbol.iterator](); }
  keys() { return this[NAMES]()[Symbol.iterator](); }
  values() { return this[NAMES]().map(n => this.getAll(n))[Symbol.iterator](); }
  forEach(cb, ...self) { for (const [k, v] of this.entries()) cb.call(self[0], v, k, this); }
  [Symbol.iterator]() { return this.entries(); }
}
// The computed values of an element (§4.4): every standard property, then its custom ones.
// A disconnected element has none.
const pairLonghands = p => {
  const m = PAIR_SHORTHAND.exec(p);
  if (!m) return null;
  if (m[1]) return [`${m[1]}-${m[2]}-start`, `${m[1]}-${m[2]}-end`];
  return [`border-${m[3]}-start-${m[4]}`, `border-${m[3]}-end-${m[4]}`];
};
// Colors whose computed value stays the currentcolor keyword; the style system keeps that for
// borders, outlines and text decorations, and for these only an inline declaration shows it.
const KEEPS_CURRENTCOLOR = new Set(["accent-color", "background-color", "caret-color", "color", "column-rule-color", "fill-color", "flood-color",
  "lighting-color", "stop-color", "text-emphasis-color"]);
function computedRead(p) {
  const el = this[EL];
  if (!el.isConnected) return null;
  const pair = pairLonghands(p);
  if (pair) { const a = computedRead.call(this, pair[0]); if (a !== null && a === computedRead.call(this, pair[1])) return a; }
  if (KEEPS_CURRENTCOLOR.has(p) && el.style?.getPropertyValue(p).trim().toLowerCase() === "currentcolor") return "currentcolor";
  let text = hooks.computedText(el, p);
  if (text === null) text = getComputedStyle(el).getPropertyValue(p);
  return p.startsWith("--") && text === "" ? null : text;
}
function computedNames() {
  const cs = getComputedStyle(this[EL]), names = [];
  for (let i = 0; i < cs.length; i++) if (!cs[i].startsWith("--")) names.push(cs[i]);
  names.sort((a, b) => a.startsWith("-") === b.startsWith("-") ? (a < b ? -1 : 1) : b.startsWith("-") ? -1 : 1);
  return names.concat(hooks.customNames(this[EL]).sort((a, b) => a < b ? -1 : a > b ? 1 : 0));
}
// Whether `decl` declares `p` through a var() reference, which leaves it no value to serialize
// by itself: it is declared as `p` itself, or as a shorthand that sets it.
const covers = (shorthand, p) => probeStyle(shorthand, "inherit", p) !== "";
const pendingSubstitution = (decl, p) => {
  for (let i = 0; i < decl.length; i++) {
    const n = decl[i];
    if (n === p || (isShorthand(n) && hasVar(tokenize(decl.getPropertyValue(n))) && covers(n, p))) return true;
  }
  return false;
};
// The kind of the one token `text` is, else null.
const loneKind = text => { const toks = trim(tokenize(text)); return toks.length === 1 ? toks[0].t : null; };
// The declared values of a declaration block (§4.3), in declaration order. A keyword stays one
// and a percentage too where the block serializes them as numbers (`opacity`, `step-end`).
class StylePropertyMap extends StylePropertyMapReadOnly {
  constructor(key, decl) { super(key); this[EL] = decl; }
  [READ](p) {
    const t = this[EL].getPropertyValue(p);
    if (t === "" || p.startsWith("--") || isShorthand(p)) return t === "" ? null : t;
    const written = hooks.writtenText(this[EL], p), kind = written === null ? null : loneKind(written);
    if (kind === "ident" && loneKind(t) !== "ident") return written.toLowerCase();
    return kind === "pct" && loneKind(t) === "num" ? written : t;
  }
  [NAMES]() { const d = this[EL], out = []; for (let i = 0; i < d.length; i++) out.push(d[i]); return out; }
  set(property, ...values) {
    const p = propertyName(property);
    if (values.length > 1 && !LIST_VALUED.has(p)) throw new TypeError(p + " takes one value");
    const text = values.map(v => internalText(p, v, values.length > 1)).join(", ");
    this[EL].setProperty(p, text);
  }
  append(property, ...values) {
    const p = propertyName(property), spaced = SPACE_LISTED.has(p);
    if (!spaced && !LIST_VALUED.has(p)) throw new TypeError(p + " is not list-valued");
    if (!values.length) return;
    const old = this[EL].getPropertyValue(p);
    if (old ? CSS_WIDE.includes(old.trim().toLowerCase()) || (spaced && old === "none") || hasVar(tokenize(old))
        : pendingSubstitution(this[EL], p))
      throw new TypeError("Cannot append to " + (old || "a value with a var() reference"));
    const join = spaced ? " " : ", ", text = values.map(v => internalText(p, v, true)).join(join);
    this[EL].setProperty(p, old ? old + join + text : text);
  }
  delete(property) { this[EL].removeProperty(propertyName(property)); }
  clear() { this[EL].cssText = ""; }
}

const SPACE_LISTED = new Set(["filter", "backdrop-filter"]);
const computedMaps = new WeakMap(), declaredMaps = new WeakMap();
const declaredMap = (owner, decl) => {
  let m = declaredMaps.get(owner);
  if (!m) { m = new StylePropertyMap(KEY, decl); declaredMaps.set(owner, m); }
  return m;
};
function computedStyleMap() {
  let m = computedMaps.get(this);
  if (!m) {
    m = Object.create(StylePropertyMapReadOnly.prototype);
    Object.assign(m, { [EL]: this, [READ]: computedRead, [NAMES]: computedNames,
      [REIFY]: (p, t) => UNREIFIED_COMPUTED.has(p) && !CSS_WIDE.includes(t) ? [plain(p, t)] : iterations(p, t) });
    computedMaps.set(this, m);
  }
  return m;
}
const attributeStyleMap = { get attributeStyleMap() { return declaredMap(this, this.style); } };
const styleMap = { get styleMap() {
  if (!(this instanceof CSSStyleRule)) throw new TypeError("Illegal invocation");
  return declaredMap(this, this.style);
} };
"##;
