#![forbid(unsafe_code)]
//! CSS Typed OM §4.3 in script: units, numeric types, sum values, the `CSSNumericValue`
//! classes and their arithmetic, `to()` / `toSum()` / `equals()`, a CSS tokenizer (CSS
//! Syntax 3 §4, enough for component values) and `CSSNumericValue.parse()` (§4.3.1, with
//! the math-expression reification of §5.5). Part of the prelude [`super::prelude`] joins.

pub(super) const NUMERIC: &str = r##"
const SYNTAX = m => new DOMException(m, "SyntaxError");
const UNITS = new Map([["number", [null, 1, "number"]], ["percent", ["percent", 1, "percent"]]]);
for (const [u, r] of [["px", 1], ["cm", 96 / 2.54], ["mm", 96 / 25.4], ["q", 96 / 101.6], ["in", 96], ["pt", 96 / 72], ["pc", 16]])
  UNITS.set(u, ["length", r, "px"]);
for (const u of ["em", "rem", "ex", "rex", "cap", "rcap", "ch", "rch", "ic", "ric", "lh", "rlh", "vw", "vh", "vi", "vb", "vmin",
  "vmax", "svw", "svh", "svi", "svb", "svmin", "svmax", "lvw", "lvh", "lvi", "lvb", "lvmin", "lvmax", "dvw", "dvh", "dvi", "dvb",
  "dvmin", "dvmax", "cqw", "cqh", "cqi", "cqb", "cqmin", "cqmax"]) UNITS.set(u, ["length", 0, u]);
for (const [u, r] of [["deg", 1], ["grad", 0.9], ["rad", 180 / Math.PI], ["turn", 360]]) UNITS.set(u, ["angle", r, "deg"]);
for (const [u, r] of [["s", 1], ["ms", 0.001]]) UNITS.set(u, ["time", r, "s"]);
for (const [u, r] of [["hz", 1], ["khz", 1000]]) UNITS.set(u, ["frequency", r, "hz"]);
for (const [u, r] of [["dppx", 1], ["x", 1], ["dpi", 1 / 96], ["dpcm", 2.54 / 96]]) UNITS.set(u, ["resolution", r, "dppx"]);
UNITS.set("fr", ["flex", 0, "fr"]);
// Ratios to the canonical unit as integer fractions where they are exact, so a conversion
// between absolute units picks up no rounding (1cm is 10mm).
const FRACTIONS = { px: [1, 1], cm: [4800, 127], mm: [480, 127], q: [120, 127], in: [96, 1], pt: [4, 3], pc: [16, 1],
  dppx: [1, 1], x: [1, 1], dpi: [1, 96], dpcm: [127, 4800] };
const scale = (from, to) => {
  const a = FRACTIONS[from], b = FRACTIONS[to];
  return a && b ? a[0] * b[1] / (a[1] * b[0]) : UNITS.get(from)[1] / UNITS.get(to)[1];
};
const BASES = ["length", "angle", "time", "frequency", "resolution", "flex", "percent"];
const UNIT_TEXT = { number: "", percent: "%", q: "Q", hz: "Hz", khz: "kHz" };
// A unit as `CSSUnitValue` stores it (ASCII lowercase), or null when it is no unit.
const unitName = u => { const l = String(u).toLowerCase(); return UNITS.has(l) ? l : null; };
// CSSOM §6.7.2: a <number> with at most six significant digits and no negative zero.
const fmt = v => { const r = Number(v.toPrecision(6)); return String(r === 0 ? 0 : r); };
const finite = (v, what) => { v = Number(v); if (!Number.isFinite(v)) throw new TypeError(what + " must be a finite number"); return v; };

// §4.3.4.1 numeric types: a map of base type → power and a percent hint.
const unitType = u => { const t = { m: new Map(), hint: null }; const b = UNITS.get(u)[0]; if (b) t.m.set(b, 1); return t; };
const copyType = t => ({ m: new Map(t.m), hint: t.hint });
const applyHint = (t, hint) => {
  if (!t.m.has(hint)) t.m.set(hint, 0);
  if (t.m.has("percent")) { t.m.set(hint, t.m.get(hint) + t.m.get("percent")); t.m.set("percent", 0); }
  t.hint = hint;
};
const sameEntries = (a, b) => {
  for (const [k, v] of a.m) if (v !== 0 && (b.m.get(k) ?? 0) !== v) return false;
  for (const [k, v] of b.m) if (v !== 0 && (a.m.get(k) ?? 0) !== v) return false;
  return true;
};
const mergeTypes = (a, b, hint) => { const f = { m: new Map(a.m), hint }; for (const [k, v] of b.m) if (!f.m.has(k)) f.m.set(k, v); return f; };
const shareHint = (a, b) => {
  if (a.hint && b.hint && a.hint !== b.hint) return false;
  if (a.hint && !b.hint) applyHint(b, a.hint); else if (b.hint && !a.hint) applyHint(a, b.hint);
  return true;
};
function addTypes(t1, t2) {
  if (!t1 || !t2) return null;
  t1 = copyType(t1); t2 = copyType(t2);
  if (!shareHint(t1, t2)) return null;
  if (sameEntries(t1, t2)) return mergeTypes(t1, t2, t1.hint);
  const has = (t, pct) => [...t.m].some(([k, v]) => v !== 0 && (k === "percent") === pct);
  if ((has(t1, true) || has(t2, true)) && (has(t1, false) || has(t2, false))) {
    for (const hint of BASES) {
      if (hint === "percent") continue;
      const a = copyType(t1), b = copyType(t2);
      applyHint(a, hint); applyHint(b, hint);
      if (sameEntries(a, b)) return mergeTypes(a, b, hint);
    }
  }
  return null;
}
function multiplyTypes(t1, t2) {
  if (!t1 || !t2) return null;
  t1 = copyType(t1); t2 = copyType(t2);
  if (!shareHint(t1, t2)) return null;
  const f = { m: new Map(t1.m), hint: t1.hint };
  for (const [k, v] of t2.m) f.m.set(k, (f.m.get(k) ?? 0) + v);
  return f;
}
const invertType = t => ({ m: new Map([...t.m].map(([k, v]) => [k, -v])), hint: t.hint });
// §4.3.4.2: whether a type matches <base> (null: <number>), optionally also <percentage>.
const matchesType = (t, base, percent) => {
  const nz = [...t.m].filter(([, v]) => v !== 0);
  if (base === null) return nz.length === 0 && !t.hint;
  if (nz.length === 1 && nz[0][1] === 1) {
    if (nz[0][0] === base && (!t.hint || (percent && t.hint === base))) return true;
    if (percent && nz[0][0] === "percent" && !t.hint) return true;
  }
  return false;
};
const typeOf = v => v instanceof CSSUnitValue ? unitType(v.unit) : v[TYPE];

// §4.3.3: CSSNumberish to CSSNumericValue.
const rectify = v => v instanceof CSSNumericValue ? v : new CSSUnitValue(finite(v, "Value"), "number");

// §4.3.6 sum values: a list of (value, unit map) items, or null when this has none.
const sameUnits = (a, b) => a.size === b.size && [...a].every(([u, p]) => b.get(u) === p);
function sumValue(v) {
  if (v instanceof CSSUnitValue) {
    let u = v.unit, value = v.value;
    const [, ratio, canonical] = UNITS.get(u);
    if (ratio && canonical !== u) { value *= scale(u, canonical); u = canonical; }
    return [{ value, units: u === "number" ? new Map() : new Map([[u, 1]]) }];
  }
  if (v instanceof CSSMathSum) {
    const out = [];
    for (const x of v[LIST][LIST]) {
      const s = sumValue(x);
      if (!s) return null;
      for (const item of s) {
        const same = out.find(o => sameUnits(o.units, item.units));
        if (same) same.value += item.value; else out.push({ value: item.value, units: new Map(item.units) });
      }
    }
    return out;
  }
  if (v instanceof CSSMathNegate) { const s = sumValue(v[VALUE]); if (s) for (const i of s) i.value = -i.value; return s; }
  if (v instanceof CSSMathProduct) {
    let acc = [{ value: 1, units: new Map() }];
    for (const x of v[LIST][LIST]) {
      const s = sumValue(x);
      if (!s) return null;
      const next = [];
      for (const a of acc) for (const b of s) {
        const units = new Map(a.units);
        for (const [u, p] of b.units) { const q = (units.get(u) ?? 0) + p; if (q === 0) units.delete(u); else units.set(u, q); }
        next.push({ value: a.value * b.value, units });
      }
      acc = next;
    }
    return acc;
  }
  if (v instanceof CSSMathInvert) {
    const s = sumValue(v[VALUE]);
    if (!s || s.length !== 1) return null;
    return [{ value: 1 / s[0].value, units: new Map([...s[0].units].map(([u, p]) => [u, -p])) }];
  }
  const args = v instanceof CSSMathClamp ? [v[LOWER], v[VALUE], v[UPPER]] : [...v[LIST][LIST]];
  const sums = args.map(sumValue);
  if (sums.some(s => !s || s.length !== 1) || !sums.every(s => sameUnits(s[0].units, sums[0][0].units))) return null;
  const vals = sums.map(s => s[0].value);
  const value = v instanceof CSSMathMin ? Math.min(...vals) : v instanceof CSSMathMax ? Math.max(...vals)
    : Math.max(vals[0], Math.min(vals[1], vals[2]));
  return [{ value, units: sums[0][0].units }];
}
// A unit value a conversion computed: unlike the constructor, it keeps an infinite or NaN
// result such as 1 / 0.
const computedUnit = (value, unit) => { const o = Object.create(CSSUnitValue.prototype); o[VALUE] = value; o[UNIT] = unit; return o; };
// A sum value item as a CSSUnitValue, or null when its units are not a single unit.
const itemUnitValue = item => {
  if (item.units.size === 0) return computedUnit(item.value, "number");
  if (item.units.size > 1) return null;
  const [[u, p]] = item.units;
  return p === 1 ? computedUnit(item.value, u) : null;
};
const compatible = (a, b) => { if (a === b) return true; const x = UNITS.get(a), y = UNITS.get(b); return !!(x[1] && y[1] && x[2] === y[2]); };
const convertTo = (v, unit) => compatible(v.unit, unit) ? computedUnit(v.unit === unit ? v.value : v.value * scale(v.unit, unit), unit) : null;

// §4.3.5: equality of numeric values.
function numericEquals(a, b) {
  if (a.constructor !== b.constructor) return false;
  if (a instanceof CSSUnitValue) return a.value === b.value && a.unit === b.unit;
  if (a instanceof CSSMathClamp) return numericEquals(a[LOWER], b[LOWER]) && numericEquals(a[VALUE], b[VALUE]) && numericEquals(a[UPPER], b[UPPER]);
  if (a instanceof CSSMathNegate || a instanceof CSSMathInvert) return numericEquals(a[VALUE], b[VALUE]);
  const x = a[LIST][LIST], y = b[LIST][LIST];
  return x.length === y.length && x.every((v, i) => numericEquals(v, y[i]));
}
const negate = v => v instanceof CSSUnitValue ? new CSSUnitValue(-v.value, v.unit) : v instanceof CSSMathNegate ? v[VALUE] : new CSSMathNegate(v);
const invert = v => {
  if (v instanceof CSSUnitValue && v.unit === "number") {
    if (v.value === 0) throw new RangeError("Cannot divide by zero");
    return new CSSUnitValue(1 / v.value, "number");
  }
  return v instanceof CSSMathInvert ? v[VALUE] : new CSSMathInvert(v);
};
const allUnits = (vs, unit) => vs.every(v => v instanceof CSSUnitValue && v.unit === (unit ?? vs[0].unit));
// §4.3.2 min() / max(): one CSSUnitValue when every value has the same unit.
const extreme = (self, C, f, values) => {
  values = [...(self instanceof C ? self[LIST][LIST] : [self]), ...values.map(rectify)];
  if (allUnits(values)) return new CSSUnitValue(f(...values.map(v => v.value)), values[0].unit);
  if (!typesOf(values, addTypes)) throw new TypeError("Incompatible types");
  return new C(...values);
};
const typesOf = (vs, op) => vs.slice(1).reduce((t, v) => op(t, typeOf(v)), typeOf(vs[0]));

class CSSNumericValue extends CSSStyleValue {
  constructor(key) { super(key); }
  add(...values) {
    values = [...(this instanceof CSSMathSum ? this[LIST][LIST] : [this]), ...values.map(rectify)];
    if (allUnits(values)) return new CSSUnitValue(values.reduce((s, v) => s + v.value, 0), values[0].unit);
    if (!typesOf(values, addTypes)) throw new TypeError("Incompatible types");
    return new CSSMathSum(...values);
  }
  sub(...values) { return this.add(...values.map(v => negate(rectify(v)))); }
  mul(...values) {
    values = [...(this instanceof CSSMathProduct ? this[LIST][LIST] : [this]), ...values.map(rectify)];
    if (allUnits(values, "number")) return new CSSUnitValue(values.reduce((p, v) => p * v.value, 1), "number");
    if (values.every(v => v instanceof CSSUnitValue)) {
      const other = values.filter(v => v.unit !== "number");
      if (other.length === 1) return new CSSUnitValue(values.reduce((p, v) => p * v.value, 1), other[0].unit);
    }
    if (!typesOf(values, multiplyTypes)) throw new TypeError("Incompatible types");
    return new CSSMathProduct(...values);
  }
  div(...values) { return this.mul(...values.map(v => invert(rectify(v)))); }
  min(...values) { return extreme(this, CSSMathMin, Math.min, values); }
  max(...values) { return extreme(this, CSSMathMax, Math.max, values); }
  equals(...values) { return values.map(rectify).every(v => numericEquals(this, v)); }
  to(unit) {
    if (!arguments.length) throw new TypeError("to() requires a unit");
    const u = unitName(unit);
    if (!u) throw SYNTAX("Invalid unit: " + unit);
    const sum = sumValue(this);
    if (!sum || sum.length !== 1) throw new TypeError("Cannot convert to a single unit");
    const item = itemUnitValue(sum[0]), out = item && convertTo(item, u);
    if (!out) throw new TypeError("Cannot convert to " + unit);
    return out;
  }
  toSum(...units) {
    units = units.map(unit => { const u = unitName(unit); if (!u) throw SYNTAX("Invalid unit: " + unit); return u; });
    const sum = sumValue(this);
    if (!sum) throw new TypeError("Cannot convert to a sum");
    let values = sum.map(itemUnitValue);
    if (values.some(v => !v)) throw new TypeError("Cannot convert to a sum");
    if (!units.length) {
      values.sort((a, b) => a.unit < b.unit ? -1 : a.unit > b.unit ? 1 : 0);
      return new CSSMathSum(...values);
    }
    const result = units.map(u => {
      let total = 0;
      values = values.filter(v => { const c = convertTo(v, u); if (c) total += c.value; return !c; });
      return new CSSUnitValue(total, u);
    });
    if (values.length) throw new TypeError("Leftover units");
    return new CSSMathSum(...result);
  }
  type() {
    const t = typeOf(this), out = {};
    for (const b of BASES) { const v = t.m.get(b) ?? 0; if (v !== 0) out[b] = v; }
    if (t.hint) out.percentHint = t.hint;
    return out;
  }
  static parse(cssText) {
    const toks = trim(tokenize(String(cssText)));
    const end = toks.length && toks[0].t === "fn" ? matchParen(toks, 0) + 1 : 1;
    if (!toks.length || end !== toks.length) throw SYNTAX("Not a single component value");
    const v = reifyNumeric(toks);
    if (!v) throw SYNTAX("Not a numeric value");
    return v;
  }
}
class CSSUnitValue extends CSSNumericValue {
  constructor(value, unit) {
    super(KEY);
    const u = unitName(unit);
    if (!u) throw new TypeError("Invalid unit: " + unit);
    this[VALUE] = finite(value, "Value");
    this[UNIT] = u;
  }
  get value() { return this[VALUE]; }
  set value(v) { this[VALUE] = finite(v, "Value"); }
  get unit() { return this[UNIT]; }
  toString() {
    const v = this[VALUE], unit = UNIT_TEXT[this[UNIT]] ?? this[UNIT];
    if (Number.isFinite(v)) return fmt(v) + unit;
    const n = Number.isNaN(v) ? "NaN" : v < 0 ? "-infinity" : "infinity";
    return `calc(${n}${unit ? ` * 1${unit}` : ""})`;
  }
}
class CSSMathValue extends CSSNumericValue {
  constructor(key) { super(key); }
  // Every subclass defines its own; the member also belongs to this prototype.
  get operator() { return undefined; }
  toString() { return mathText(this, false, false); }
}
// The variadic math values: a CSSNumericArray of their arguments and the combined type.
const variadic = (o, args, combine) => {
  const values = args.map(rectify);
  if (!values.length) throw SYNTAX("A math value needs an argument");
  const t = typesOf(values, combine);
  if (!t) throw new TypeError("Incompatible types");
  o[LIST] = new CSSNumericArray(KEY, values);
  o[TYPE] = t;
};
class CSSMathSum extends CSSMathValue {
  constructor(...args) { super(KEY); variadic(this, args, addTypes); }
  get values() { return this[LIST]; }
  get operator() { return "sum"; }
}
class CSSMathProduct extends CSSMathValue {
  constructor(...args) { super(KEY); variadic(this, args, multiplyTypes); }
  get values() { return this[LIST]; }
  get operator() { return "product"; }
}
class CSSMathMin extends CSSMathValue {
  constructor(...args) { super(KEY); variadic(this, args, addTypes); }
  get values() { return this[LIST]; }
  get operator() { return "min"; }
}
class CSSMathMax extends CSSMathValue {
  constructor(...args) { super(KEY); variadic(this, args, addTypes); }
  get values() { return this[LIST]; }
  get operator() { return "max"; }
}
class CSSMathNegate extends CSSMathValue {
  constructor(arg) { super(KEY); this[VALUE] = rectify(arg); this[TYPE] = typeOf(this[VALUE]); }
  get value() { return this[VALUE]; }
  get operator() { return "negate"; }
}
class CSSMathInvert extends CSSMathValue {
  constructor(arg) { super(KEY); this[VALUE] = rectify(arg); this[TYPE] = invertType(typeOf(this[VALUE])); }
  get value() { return this[VALUE]; }
  get operator() { return "invert"; }
}
class CSSMathClamp extends CSSMathValue {
  constructor(lower, value, upper) {
    super(KEY);
    [this[LOWER], this[VALUE], this[UPPER]] = [lower, value, upper].map(rectify);
    this[TYPE] = addTypes(addTypes(typeOf(this[LOWER]), typeOf(this[VALUE])), typeOf(this[UPPER]));
    if (!this[TYPE]) throw new TypeError("Incompatible types");
  }
  get lower() { return this[LOWER]; }
  get value() { return this[VALUE]; }
  get upper() { return this[UPPER]; }
  get operator() { return "clamp"; }
}
class CSSNumericArray {
  constructor(key, items) { abstract(key); this[LIST] = items; items.forEach((v, i) => Object.defineProperty(this, i, { value: v, enumerable: true })); }
  get length() { return this[LIST].length; }
}
listMethods(CSSNumericArray);

// §6.7.3: serialize a math value; `nested` drops calc(), `parenless` the parentheses too.
function mathText(v, nested, parenless) {
  if (!(v instanceof CSSMathValue)) return String(v);
  const inner = x => mathText(x, true, false);
  if (v instanceof CSSMathMin || v instanceof CSSMathMax)
    return (v instanceof CSSMathMin ? "min(" : "max(") + v[LIST][LIST].map(x => mathText(x, true, true)).join(", ") + ")";
  if (v instanceof CSSMathClamp) return "clamp(" + [v[LOWER], v[VALUE], v[UPPER]].map(x => mathText(x, true, true)).join(", ") + ")";
  let s = "";
  if (v instanceof CSSMathSum) {
    v[LIST][LIST].forEach((x, i) => {
      if (i === 0) s += inner(x);
      else if (x instanceof CSSMathNegate) s += " - " + inner(x[VALUE]);
      else s += " + " + inner(x);
    });
  } else if (v instanceof CSSMathNegate) s = "-" + inner(v[VALUE]);
  else if (v instanceof CSSMathProduct) {
    v[LIST][LIST].forEach((x, i) => {
      if (i === 0) s += inner(x);
      else if (x instanceof CSSMathInvert) s += " / " + inner(x[VALUE]);
      else s += " * " + inner(x);
    });
  } else s = "1 / " + inner(v[VALUE]);
  return !nested ? "calc(" + s + ")" : parenless ? s : "(" + s + ")";
}

// CSS Syntax 3 §4: tokens with their source text, `t` one of ws num pct dim ident fn str hash
// url ( ) [ ] { } , : ; delim.
function tokenize(s) {
  const out = [], n = s.length;
  let i = 0;
  const digit = c => c >= "0" && c <= "9";
  const nameStart = c => c !== undefined && (/[A-Za-z_]/.test(c) || c.charCodeAt(0) >= 0x80);
  const nameChar = c => nameStart(c) || digit(c) || c === "-";
  const escape = j => s[j] === "\\" && j + 1 < n && s[j + 1] !== "\n";
  const identStart = j => s[j] === "-" ? nameStart(s[j + 1]) || s[j + 1] === "-" || escape(j + 1) : nameStart(s[j]) || escape(j);
  const numStart = j => digit(s[j]) || (s[j] === "." && digit(s[j + 1]))
    || ((s[j] === "+" || s[j] === "-") && (digit(s[j + 1]) || (s[j + 1] === "." && digit(s[j + 2]))));
  const name = () => {
    let r = "";
    while (i < n) {
      if (nameChar(s[i])) r += s[i++];
      else if (escape(i)) {
        i++;
        let hex = "";
        while (hex.length < 6 && /[0-9a-fA-F]/.test(s[i] ?? "")) hex += s[i++];
        if (!hex) { r += s[i++]; continue; }
        if (/[ \t\n]/.test(s[i] ?? "")) i++;
        const cp = parseInt(hex, 16);
        r += cp === 0 || cp > 0x10ffff || (cp >= 0xd800 && cp <= 0xdfff) ? "�" : String.fromCodePoint(cp);
      } else break;
    }
    return r;
  };
  while (i < n) {
    const start = i, c = s[i];
    let tok;
    if (/[ \t\n\r\f]/.test(c)) { while (i < n && /[ \t\n\r\f]/.test(s[i])) i++; tok = { t: "ws" }; }
    else if (c === "/" && s[i + 1] === "*") { const e = s.indexOf("*/", i + 2); i = e < 0 ? n : e + 2; continue; }
    else if (numStart(i)) {
      const m = /^[+-]?(?:\d+(?:\.\d+)?|\.\d+)(?:[eE][+-]?\d+)?/.exec(s.slice(i));
      i += m[0].length;
      const v = Number(m[0]);
      if (identStart(i)) tok = { t: "dim", v, unit: name() };
      else if (s[i] === "%") { i++; tok = { t: "pct", v }; }
      else tok = { t: "num", v };
    } else if (identStart(i)) {
      const v = name();
      if (s[i] === "(") { i++; tok = { t: "fn", v }; } else tok = { t: "ident", v };
    } else if (c === '"' || c === "'") {
      i++;
      let v = "";
      while (i < n && s[i] !== c && s[i] !== "\n") {
        if (s[i] === "\\" && i + 1 < n) { if (s[i + 1] === "\n") { i += 2; continue; } v += escape(i) ? name() : s[++i]; continue; }
        v += s[i++];
      }
      if (s[i] === c) i++;
      tok = { t: "str", v };
    } else if (c === "#" && (nameChar(s[i + 1]) || escape(i + 1))) { i++; tok = { t: "hash", v: name() }; }
    else { i++; tok = "()[]{},:;".includes(c) ? { t: c } : { t: "delim", v: c }; }
    tok.raw = s.slice(start, i);
    out.push(tok);
  }
  return out;
}
const trim = toks => { let a = 0, b = toks.length; while (a < b && toks[a].t === "ws") a++; while (b > a && toks[b - 1].t === "ws") b--; return toks.slice(a, b); };
// The index of the `)` that closes the block opened at `i` (or the last index).
function matchParen(toks, i) {
  let depth = 0;
  for (let j = i; j < toks.length; j++) {
    const t = toks[j].t;
    if (t === "fn" || t === "(" || t === "[" || t === "{") depth++;
    else if (t === ")" || t === "]" || t === "}") { if (--depth === 0) return j; }
  }
  return toks.length - 1;
}
// Only top-level separators split the list. Commas preserve missing arguments,
// while adjacent whitespace between components counts as a single break.
function splitComponents(toks, separator = ",") {
  const out = [];
  let start = 0;
  for (let i = 0; i < toks.length; i++) {
    const t = toks[i].t;
    if (t === separator) {
      out.push(toks.slice(start, i));
      start = i + 1;
    } else if (t === "fn" || t === "(" || t === "[" || t === "{") i = matchParen(toks, i);
  }
  out.push(toks.slice(start));
  return separator === "ws" ? out.filter(part => part.length) : out.map(trim);
}

// §5.5: a numeric token or math function as a CSSNumericValue, null when it is neither.
function reifyNumeric(toks) {
  if (toks.length === 1) {
    const t = toks[0];
    if (t.t === "num") return new CSSUnitValue(t.v, "number");
    if (t.t === "pct") return new CSSUnitValue(t.v, "percent");
    if (t.t === "dim") { const u = unitName(t.unit); return u && u !== "number" && u !== "percent" ? new CSSUnitValue(t.v, u) : null; }
    return null;
  }
  if (toks[0].t !== "fn" || matchParen(toks, 0) !== toks.length - 1) return null;
  try { const node = mathFunction(toks); return node instanceof CSSMathValue ? node : null; } catch (e) { return null; }
}
// A math function's tokens (name through its `)`) as a CSSMathValue; throws when invalid.
function mathFunction(toks) {
  const name = toks[0].v.toLowerCase(), args = splitComponents(toks.slice(1, -1));
  if (name === "calc") { if (args.length !== 1) throw SYNTAX("calc() takes one argument"); const v = calcSum(args[0]); return v instanceof CSSUnitValue ? new CSSMathSum(v) : v; }
  if (name === "min" || name === "max") { const vs = args.map(calcSum); return name === "min" ? new CSSMathMin(...vs) : new CSSMathMax(...vs); }
  if (name === "clamp" && args.length === 3) return new CSSMathClamp(...args.map(calcSum));
  throw SYNTAX("Unsupported math function: " + name);
}
// A calculation (CSS Values 4 §10.1) as a CSSNumericValue: sums and products are N-ary, a
// subtraction negates and a division inverts its right side. Plain values of compatible
// units in a sum combine (`1px + 1in` is `97px`), as the specified value simplifies them.
function calcSum(toks) {
  toks = trim(toks);
  if (!toks.length) throw SYNTAX("Empty calculation");
  const terms = [];
  let i = 0, sign = 1;
  while (i < toks.length) {
    const start = i;
    while (i < toks.length && !(toks[i].t === "delim" && (toks[i].v === "+" || toks[i].v === "-") && toks[i - 1]?.t === "ws")) {
      if (toks[i].t === "fn" || toks[i].t === "(") i = matchParen(toks, i);
      i++;
    }
    const term = calcProduct(toks.slice(start, i));
    terms.push(sign < 0 ? new CSSMathNegate(term) : term);
    if (i < toks.length) { sign = toks[i].v === "-" ? -1 : 1; i++; }
  }
  if (terms.length === 1) return terms[0];
  const out = [];
  // A nested sum joins this one, and a product of numbers with at most one dimension is one value.
  const flat = t => t instanceof CSSMathSum ? [...t[LIST][LIST]].flatMap(flat) : [folded(t)];
  for (const t of terms.flatMap(flat)) {
    const same = t instanceof CSSUnitValue && out.find(o => o instanceof CSSUnitValue && compatible(o.unit, t.unit));
    if (!same) { out.push(t); continue; }
    const canonical = same.unit === t.unit ? t.unit : UNITS.get(t.unit)[2];
    out[out.indexOf(same)] = new CSSUnitValue(convertTo(same, canonical).value + convertTo(t, canonical).value, canonical);
  }
  return new CSSMathSum(...out);
}
const folded = t => {
  if (!(t instanceof CSSMathProduct)) return t;
  const parts = [...t[LIST][LIST]], dims = parts.filter(v => !(v instanceof CSSUnitValue && v.unit === "number"));
  if (!parts.every(v => v instanceof CSSUnitValue) || dims.length > 1) return t;
  return new CSSUnitValue(parts.reduce((p, v) => p * v.value, 1), dims.length ? dims[0].unit : "number");
};
function calcProduct(toks) {
  toks = trim(toks);
  const factors = [];
  let i = 0, inv = false;
  while (i < toks.length) {
    if (toks[i].t === "ws") { i++; continue; }
    let end = i;
    if (toks[i].t === "fn" || toks[i].t === "(") end = matchParen(toks, i);
    const part = toks.slice(i, end + 1);
    let v;
    if (part[0].t === "(") v = calcSum(part.slice(1, -1));
    else if (part[0].t === "fn") v = mathFunction(part);
    else v = reifyNumeric(part);
    if (!v) throw SYNTAX("Not a numeric value");
    factors.push(inv ? new CSSMathInvert(v) : v);
    i = end + 1;
    while (i < toks.length && toks[i].t === "ws") i++;
    if (i < toks.length) {
      if (toks[i].t !== "delim" || (toks[i].v !== "*" && toks[i].v !== "/")) throw SYNTAX("Expected * or /");
      inv = toks[i].v === "/";
      i++;
    }
  }
  if (!factors.length) throw SYNTAX("Empty product");
  return factors.length === 1 ? factors[0] : new CSSMathProduct(...factors);
}
"##;
