#![forbid(unsafe_code)]
//! CSS Typed OM color values in script (the `CSSColorValue` section of the Typed OM draft):
//! `CSSColorValue.parse()` and the `CSSRGB`, `CSSHSL`, `CSSHWB`, `CSSLab`, `CSSLCH`,
//! `CSSOKLab` and `CSSOKLCH` channel objects. Each channel rectifies its input as the IDL
//! typedefs say (a bare number is a percentage, a number or an angle, by channel) and
//! throws a `SyntaxError` for a value of the wrong type. Part of the prelude
//! [`super::prelude`] joins.

pub(super) const COLOR: &str = r##"
const colorSyntax = what => { throw SYNTAX(what); };
// A channel's keyword: `none` (or any keyword, for a hue), else a SyntaxError.
const colorKeyword = (v, any) => {
  const k = keywordish(v);
  return any || k.value.toLowerCase() === "none" ? k : colorSyntax("Invalid color keyword: " + k.value);
};
const channelOf = (v, ok) => matchesTypeOf(v, ok) ? v : colorSyntax("Invalid color channel: " + v);
const matchesTypeOf = (v, ok) => ok.some(base => matchesType(typeOf(v), base, false));
// CSSColorRGBComp: a number is a percentage of 1; numbers and percentages are kept.
const rgbComp = v => typeof v === "number" ? new CSSUnitValue(v * 100, "percent")
  : v instanceof CSSNumericValue ? channelOf(v, [null, "percent"]) : colorKeyword(v, false);
// CSSColorPercent: a number is a percentage of 1; only percentages are kept.
const percentComp = v => typeof v === "number" ? new CSSUnitValue(v * 100, "percent")
  : v instanceof CSSNumericValue ? channelOf(v, ["percent"]) : colorKeyword(v, false);
// CSSColorNumber: a number; only numbers are kept.
const numberComp = v => typeof v === "number" ? new CSSUnitValue(v, "number")
  : v instanceof CSSNumericValue ? channelOf(v, [null]) : colorKeyword(v, false);
// CSSColorAngle: a number is degrees; only angles are kept.
const angleComp = v => typeof v === "number" ? new CSSUnitValue(v, "deg")
  : v instanceof CSSNumericValue ? channelOf(v, ["angle"]) : colorKeyword(v, true);
// The IDL union of a channel: a number, a CSSNumericValue or CSSKeywordValue, else a string.
const idl = v => typeof v === "number" || v instanceof CSSNumericValue || v instanceof CSSKeywordValue ? v : String(v);

class CSSColorValue extends CSSStyleValue {
  constructor(key) { super(key); }
  static parse(cssText) {
    const text = String(cssText), toks = trim(tokenize(text));
    if (toks.length === 1 && toks[0].t === "ident") {
      const k = toks[0].v.toLowerCase();
      if (SYSTEM_COLORS.includes(k)) return new CSSKeywordValue(k);
      if (CSS_WIDE.includes(k) || k.startsWith("--")) colorSyntax("Not a color: " + text);
    }
    if (toks.length && toks[0].t === "fn" && matchParen(toks, 0) === toks.length - 1) {
      const name = toks[0].v.toLowerCase();
      if (name === "hsl" || name === "hsla" || name === "hwb") {
        const args = toks.slice(1, -1).filter(t => t.t !== "ws" && t.t !== "," && !(t.t === "delim" && t.v === "/")).map(t => reifyNumeric([t]));
        if (args.length >= 3 && args.length <= 4 && args.every(Boolean)) {
          const [h, a, b, alpha] = args;
          const hue = h.unit === "number" ? new CSSUnitValue(h.value, "deg") : h;
          const pct = v => v === undefined ? 1 : v.unit === "number" ? v.value : v;
          return name === "hwb" ? new CSSHWB(hue, a, b, pct(alpha)) : new CSSHSL(hue, a, b, pct(alpha));
        }
      }
    }
    const rgba = hooks.parseColor(text);
    if (!rgba) colorSyntax("Not a color: " + text);
    const [r, g, b, a] = rgba;
    return new CSSRGB(new CSSUnitValue(r, "number"), new CSSUnitValue(g, "number"), new CSSUnitValue(b, "number"), new CSSUnitValue(a / 255 * 100, "percent"));
  }
}
const SYSTEM_COLORS = ["accentcolor", "accentcolortext", "activetext", "buttonborder", "buttonface", "buttontext", "canvas",
  "canvastext", "field", "fieldtext", "graytext", "highlight", "highlighttext", "linktext", "mark", "marktext", "selecteditem",
  "selecteditemtext", "visitedtext", "activeborder", "activecaption", "appworkspace", "background", "buttonhighlight",
  "buttonshadow", "captiontext", "inactiveborder", "inactivecaption", "inactivecaptiontext", "infobackground", "infotext",
  "menu", "menutext", "scrollbar", "threeddarkshadow", "threedface", "threedhighlight", "threedlightshadow", "threedshadow",
  "window", "windowframe", "windowtext"];
// CSSHWB's hue is a CSSNumericValue alone: a bare number or nothing is a TypeError.
const hueComp = v => v instanceof CSSNumericValue || v instanceof CSSKeywordValue ? angleComp(v)
  : (() => { throw new TypeError("The hue must be a CSSNumericValue"); })();
// Defines a color class: its channel names and the rectifier of each, alpha last.
const colorClass = (name, channels) => {
  const C = class extends CSSColorValue {
    constructor(...args) {
      super(KEY);
      this[LIST] = channels.map(([, rectify], i) => rectify(idl(i === channels.length - 1 && args[i] === undefined ? 1 : args[i])));
    }
  };
  Object.defineProperty(C, "name", { value: name });
  channels.forEach(([channel, rectify], i) => Object.defineProperty(C.prototype, channel, Object.getOwnPropertyDescriptor({
    get [channel]() { return this[LIST][i]; },
    set [channel](v) { this[LIST][i] = rectify(idl(v)); },
  }, channel)));
  return C;
};
const CSSRGB = colorClass("CSSRGB", [["r", rgbComp], ["g", rgbComp], ["b", rgbComp], ["alpha", percentComp]]);
const CSSHSL = colorClass("CSSHSL", [["h", angleComp], ["s", percentComp], ["l", percentComp], ["alpha", percentComp]]);
const CSSHWB = colorClass("CSSHWB", [["h", hueComp], ["w", percentComp], ["b", percentComp], ["alpha", percentComp]]);
const CSSLab = colorClass("CSSLab", [["l", percentComp], ["a", numberComp], ["b", numberComp], ["alpha", percentComp]]);
const CSSLCH = colorClass("CSSLCH", [["l", percentComp], ["c", percentComp], ["h", angleComp], ["alpha", percentComp]]);
const CSSOKLab = colorClass("CSSOKLab", [["l", percentComp], ["a", numberComp], ["b", numberComp], ["alpha", percentComp]]);
const CSSOKLCH = colorClass("CSSOKLCH", [["l", percentComp], ["c", percentComp], ["h", angleComp], ["alpha", percentComp]]);
// `color(<space> ...)`: a named color space and its channels.
class CSSColor extends CSSColorValue {
  constructor(colorSpace, channels, alpha = 1) {
    super(KEY);
    if (arguments.length < 2) throw new TypeError("CSSColor requires a color space and channels");
    this[VALUE] = keywordish(colorSpace);
    this[LIST] = Array.from(channels, v => percentComp(idl(v)));
    this[UPPER] = percentComp(idl(alpha));
  }
  get colorSpace() { return this[VALUE]; } set colorSpace(v) { this[VALUE] = keywordish(v); }
  get channels() { return this[LIST]; } set channels(v) { this[LIST] = Array.from(v, c => percentComp(idl(c))); }
  get alpha() { return this[UPPER]; } set alpha(v) { this[UPPER] = percentComp(idl(v)); }
}
"##;
