#![forbid(unsafe_code)]
//! CSSOM support: the camelCase property table, declaration validation for
//! `el.style` and `CSS.supports`, `@supports` condition text, computed value
//! serialization for `getComputedStyle` and `CSS.escape`.
//!
//! Each expanded longhand is validated by the cascade's own parser,
//! which reports success even when the value equals the current style.

use crate::parser::{parse_inline_style, Declaration};
use crate::shorthand::{expand, is_css_wide, is_css_wide_tokens, trim, Builder, Longhand};
use crate::style::*;
use crate::tokenizer::{block_end, serialize, serialize_into, tokenize, Token};
use crate::values::{comp_ident, lowercase};
use crate::cssom_serialize::sides;
use std::borrow::Cow;

pub use crate::cssom_serialize::{serialize_computed_property, serialize_computed_property_with_grid, serialize_computed_property_with_grid_range};

/// camelCase IDL attribute to CSS property name, for every longhand the
/// cascade computes, every shorthand it expands and every alias it maps.
pub const CSS_PROP_TABLE: &[(&str, &str)] = &[
    ("cssFloat", "float"), ("color", "color"), ("fontFamily", "font-family"), ("fontSize", "font-size"),
    ("fontWeight", "font-weight"), ("fontStyle", "font-style"), ("fontStretch", "font-stretch"), ("lineHeight", "line-height"),
    ("textAlign", "text-align"), ("whiteSpace", "white-space"), ("textTransform", "text-transform"),
    ("textIndent", "text-indent"), ("overflowWrap", "overflow-wrap"), ("wordBreak", "word-break"),
    ("visibility", "visibility"), ("cursor", "cursor"), ("pointerEvents", "pointer-events"),
    ("listStyleType", "list-style-type"), ("borderCollapse", "border-collapse"), ("direction", "direction"),
    ("display", "display"), ("position", "position"), ("interactivity", "interactivity"), ("clear", "clear"),
    ("boxSizing", "box-sizing"), ("width", "width"), ("height", "height"), ("minWidth", "min-width"),
    ("minHeight", "min-height"), ("maxWidth", "max-width"), ("maxHeight", "max-height"),
    ("marginTop", "margin-top"), ("marginRight", "margin-right"), ("marginBottom", "margin-bottom"),
    ("marginLeft", "margin-left"), ("paddingTop", "padding-top"), ("paddingRight", "padding-right"),
    ("paddingBottom", "padding-bottom"), ("paddingLeft", "padding-left"),
    ("borderTopWidth", "border-top-width"), ("borderRightWidth", "border-right-width"),
    ("borderBottomWidth", "border-bottom-width"), ("borderLeftWidth", "border-left-width"),
    ("borderTopStyle", "border-top-style"), ("borderRightStyle", "border-right-style"),
    ("borderBottomStyle", "border-bottom-style"), ("borderLeftStyle", "border-left-style"),
    ("borderTopColor", "border-top-color"), ("borderRightColor", "border-right-color"),
    ("borderBottomColor", "border-bottom-color"), ("borderLeftColor", "border-left-color"),
    ("borderTopLeftRadius", "border-top-left-radius"), ("borderTopRightRadius", "border-top-right-radius"),
    ("borderBottomRightRadius", "border-bottom-right-radius"),
    ("borderBottomLeftRadius", "border-bottom-left-radius"), ("top", "top"), ("right", "right"),
    ("bottom", "bottom"), ("left", "left"), ("zIndex", "z-index"), ("opacity", "opacity"),
    ("overflowX", "overflow-x"), ("overflowY", "overflow-y"), ("backgroundColor", "background-color"),
    ("backgroundImage", "background-image"), ("boxShadow", "box-shadow"), ("flexDirection", "flex-direction"),
    ("flexWrap", "flex-wrap"), ("justifyContent", "justify-content"), ("alignItems", "align-items"),
    ("alignSelf", "align-self"), ("alignContent", "align-content"), ("flexGrow", "flex-grow"),
    ("flexShrink", "flex-shrink"), ("flexBasis", "flex-basis"), ("order", "order"), ("rowGap", "row-gap"),
    ("columnGap", "column-gap"), ("verticalAlign", "vertical-align"),
    ("textDecorationLine", "text-decoration-line"), ("textDecorationColor", "text-decoration-color"),
    ("gridTemplateColumns", "grid-template-columns"), ("gridTemplateRows", "grid-template-rows"),
    ("gridAutoColumns", "grid-auto-columns"), ("gridAutoRows", "grid-auto-rows"),
    ("gridAutoFlow", "grid-auto-flow"), ("gridColumnStart", "grid-column-start"),
    ("gridColumnEnd", "grid-column-end"), ("gridRowStart", "grid-row-start"), ("gridRowEnd", "grid-row-end"),
    ("justifyItems", "justify-items"), ("justifySelf", "justify-self"), ("tableLayout", "table-layout"),
    ("transform", "transform"), ("transformOrigin", "transform-origin"), ("content", "content"),
    ("translate", "translate"), ("rotate", "rotate"), ("scale", "scale"),
    ("backfaceVisibility", "backface-visibility"), ("willChange", "will-change"),
    ("transitionProperty", "transition-property"), ("transitionDuration", "transition-duration"),
    ("transitionTimingFunction", "transition-timing-function"), ("transitionDelay", "transition-delay"),
    ("transitionBehavior", "transition-behavior"), ("animationComposition", "animation-composition"),
    ("animationName", "animation-name"), ("animationDuration", "animation-duration"),
    ("animationTimingFunction", "animation-timing-function"), ("animationDelay", "animation-delay"),
    ("animationIterationCount", "animation-iteration-count"), ("animationDirection", "animation-direction"),
    ("animationFillMode", "animation-fill-mode"), ("animationPlayState", "animation-play-state"),
    // Computed accessors must override the declared-only getters on CSSStyleDeclaration.
    ("animationRangeStart", "animation-range-start"), ("animationRangeEnd", "animation-range-end"),
    ("animationTimeline", "animation-timeline"),
    ("transition", "transition"), ("animation", "animation"), ("margin", "margin"), ("padding", "padding"),
    ("inset", "inset"), ("border", "border"), ("borderTop", "border-top"), ("borderRight", "border-right"),
    ("borderBottom", "border-bottom"), ("borderLeft", "border-left"), ("borderWidth", "border-width"),
    ("borderStyle", "border-style"), ("borderColor", "border-color"), ("borderRadius", "border-radius"),
    ("background", "background"), ("flex", "flex"), ("flexFlow", "flex-flow"), ("gap", "gap"),
    ("font", "font"), ("overflow", "overflow"), ("textDecoration", "text-decoration"),
    ("listStyle", "list-style"), ("gridColumn", "grid-column"),
    ("gridRow", "grid-row"), ("gridArea", "grid-area"), ("borderSpacing", "border-spacing"),
    ("marginInline", "margin-inline"),
    ("marginBlock", "margin-block"), ("paddingInline", "padding-inline"), ("paddingBlock", "padding-block"),
    ("insetInline", "inset-inline"), ("insetBlock", "inset-block"), ("scrollSnapAlign", "scroll-snap-align"),
    ("gridGap", "grid-gap"), ("gridRowGap", "grid-row-gap"), ("gridColumnGap", "grid-column-gap"),
    ("inlineSize", "inline-size"), ("blockSize", "block-size"), ("minInlineSize", "min-inline-size"),
    ("minBlockSize", "min-block-size"), ("maxInlineSize", "max-inline-size"),
    ("maxBlockSize", "max-block-size"), ("marginInlineStart", "margin-inline-start"),
    ("marginInlineEnd", "margin-inline-end"), ("marginBlockStart", "margin-block-start"),
    ("marginBlockEnd", "margin-block-end"), ("paddingInlineStart", "padding-inline-start"),
    ("paddingInlineEnd", "padding-inline-end"), ("paddingBlockStart", "padding-block-start"),
    ("paddingBlockEnd", "padding-block-end"), ("insetInlineStart", "inset-inline-start"),
    ("insetInlineEnd", "inset-inline-end"), ("insetBlockStart", "inset-block-start"),
    ("insetBlockEnd", "inset-block-end"), ("borderInlineStart", "border-inline-start"),
    ("borderInlineEnd", "border-inline-end"), ("borderBlockStart", "border-block-start"),
    ("borderBlockEnd", "border-block-end"), ("borderStartStartRadius", "border-start-start-radius"),
    ("borderStartEndRadius", "border-start-end-radius"), ("borderEndEndRadius", "border-end-end-radius"),
    ("borderEndStartRadius", "border-end-start-radius"), ("aspectRatio", "aspect-ratio"),
    ("backgroundClip", "background-clip"), ("all", "all"), ("gridTemplateAreas", "grid-template-areas"),
    ("objectFit", "object-fit"), ("objectPosition", "object-position"), ("backgroundSize", "background-size"),
    ("backgroundPosition", "background-position"), ("backgroundRepeat", "background-repeat"),
    ("backgroundPositionX", "background-position-x"), ("backgroundPositionY", "background-position-y"),
    ("backgroundOrigin", "background-origin"), ("textOverflow", "text-overflow"), ("isolation", "isolation"),
    ("outlineWidth", "outline-width"), ("outlineStyle", "outline-style"), ("outlineColor", "outline-color"),
    ("outlineOffset", "outline-offset"), ("outline", "outline"), ("borderInline", "border-inline"),
    ("borderBlock", "border-block"), ("borderInlineWidth", "border-inline-width"),
    ("borderInlineStyle", "border-inline-style"), ("borderInlineColor", "border-inline-color"),
    ("borderBlockWidth", "border-block-width"), ("borderBlockStyle", "border-block-style"),
    ("borderBlockColor", "border-block-color"), ("overflowInline", "overflow-inline"),
    ("overflowBlock", "overflow-block"), ("clipPath", "clip-path"), ("filter", "filter"),
    ("backdropFilter", "backdrop-filter"), ("containerType", "container-type"),
    ("containerName", "container-name"), ("container", "container"), ("counterReset", "counter-reset"),
    ("counterIncrement", "counter-increment"), ("counterSet", "counter-set"),
    ("quotes", "quotes"), ("clip", "clip"),
    ("textDecorationStyle", "text-decoration-style"),
    ("textDecorationThickness", "text-decoration-thickness"), ("textUnderlineOffset", "text-underline-offset"),
    ("textWrap", "text-wrap"), ("hyphens", "hyphens"), ("colorScheme", "color-scheme"),
    ("letterSpacing", "letter-spacing"), ("wordSpacing", "word-spacing"), ("tabSize", "tab-size"),
    ("textShadow", "text-shadow"), ("webkitLineClamp", "-webkit-line-clamp"), ("lineClamp", "line-clamp"), ("webkitBoxOrient", "-webkit-box-orient"),
    ("mask", "mask"), ("maskImage", "mask-image"), ("maskMode", "mask-mode"), ("maskSize", "mask-size"),
    ("maskPosition", "mask-position"), ("maskRepeat", "mask-repeat"), ("maskOrigin", "mask-origin"),
    ("maskClip", "mask-clip"), ("maskComposite", "mask-composite"), ("mixBlendMode", "mix-blend-mode"),
    ("accentColor", "accent-color"), ("caretColor", "caret-color"),
    ("backgroundAttachment", "background-attachment"), ("whiteSpaceCollapse", "white-space-collapse"),
    ("textWrapMode", "text-wrap-mode"), ("textWrapStyle", "text-wrap-style"), ("whiteSpaceTrim", "white-space-trim"),
    ("readingFlow", "reading-flow"), ("perspectiveOrigin", "perspective-origin"), ("textJustify", "text-justify"),
    ("transformBox", "transform-box"), ("clipRule", "clip-rule"), ("maskType", "mask-type"),
    ("floodColor", "flood-color"), ("lightingColor", "lighting-color"),
    ("colorInterpolationFilters", "color-interpolation-filters"), ("imageRendering", "image-rendering"),
];

/// CSSOM converts an IDL attribute such as `additiveSymbols` to `additive-symbols`.
/// Property aliases and vendor prefixes are handled by the corresponding interface.
pub fn dashed_name(idl: &str) -> String {
    let mut name = String::with_capacity(idl.len() + 4);
    for ch in idl.chars() {
        if ch.is_ascii_uppercase() {
            name.push('-');
        }
        name.push(ch.to_ascii_lowercase());
    }
    name
}

/// The CSS property name for a camelCase (or already dashed) IDL name: a table row, any
/// longhand or shorthand the engine supports, or a `webkit`-prefixed one (`webkitTextFillColor`).
pub fn css_property_for_idl(idl: &str) -> Option<&'static str> {
    if matches!(idl, "wordWrap" | "word-wrap") { return Some("word-wrap"); }
    if idl == "font-stretch" { return Some("font-stretch"); }
    if matches!(idl, "colorAdjust" | "color-adjust") { return Some("print-color-adjust"); }
    if let Some((_, css)) = CSS_PROP_TABLE.iter().find(|(camel, _)| *camel == idl) {
        return Some(css);
    }
    let mut name = dashed_name(idl);
    if name.starts_with("webkit-") {
        name.insert(0, '-');
    }
    if name.starts_with("initial-letters") {
        return PropId::from_name(canonical_property(&name)).map(PropId::name);
    }
    if !crate::prop_id::is_supported_property(&name) {
        return None;
    }
    PropId::from_name(&name)
        .map(PropId::name)
        .or_else(|| crate::prop_id::SHORTHAND_NAMES.iter().find(|s| **s == name).copied())
}

/// A value for every longhand that differs from its initial value.
#[cfg(test)]
const SAMPLES: &[(&str, &str)] = &[
    ("scroll-behavior", "smooth"), ("speak", "never"), ("font-presentation", "emoji"),
    ("touch-action", "pinch-zoom"), ("text-decoration-skip", "edges"), ("fill-color", "green"),
    ("d", "path('M1 1L4 4')"), ("color-interpolation", "linearrgb"),
    ("link-parameters", "param(--a: blue)"),
    ("text-size-adjust", "150%"), ("text-rendering", "optimizelegibility"),
    ("-webkit-text-stroke-width", "3px"), ("-webkit-text-stroke-color", "blue"),
    ("scrollbar-color", "red blue"), ("image-animation", "paused"), ("wrap-flow", "start"), ("wrap-through", "none"),
    ("empty-cells", "hide"), ("block-ellipsis", "ellipsis"), ("scrollbar-width", "none"),
    ("continue", "discard"), ("flex-line-count", "3"), ("frame-sizing", "content-height"), ("max-lines", "3"),
    ("color", "rgb(1, 2, 3)"), ("font-family", "sample-family"), ("font-size", "7.25px"),
    ("font-weight", "300"), ("font-style", "italic"), ("line-height", "3.5"), ("text-align", "justify"),
    ("text-transform", "uppercase"), ("text-indent", "7.25px"),
    ("overflow-wrap", "anywhere"), ("word-break", "break-all"), ("visibility", "hidden"), ("cursor", "pointer"),
    ("pointer-events", "none"), ("list-style-type", "square"), ("border-collapse", "collapse"),
    ("border-spacing-h", "7.25px"), ("border-spacing-v", "7.25px"), ("direction", "rtl"),
    ("display", "table-caption"), ("position", "sticky"), ("float", "right"), ("clear", "both"),
    ("box-sizing", "border-box"), ("width", "7.25px"), ("height", "7.25px"), ("min-width", "7.25px"),
    ("min-height", "7.25px"), ("max-width", "7.25px"), ("max-height", "7.25px"), ("margin-top", "7.25px"),
    ("margin-right", "7.25px"), ("margin-bottom", "7.25px"), ("margin-left", "7.25px"),
    ("padding-top", "7.25px"), ("padding-right", "7.25px"), ("padding-bottom", "7.25px"),
    ("padding-left", "7.25px"), ("border-top-width", "7.25px"), ("border-right-width", "7.25px"),
    ("border-bottom-width", "7.25px"), ("border-left-width", "7.25px"), ("border-top-style", "dotted"),
    ("border-right-style", "dotted"), ("border-bottom-style", "dotted"), ("border-left-style", "dotted"),
    ("border-top-color", "rgb(1, 2, 3)"), ("border-right-color", "rgb(1, 2, 3)"),
    ("border-bottom-color", "rgb(1, 2, 3)"), ("border-left-color", "rgb(1, 2, 3)"),
    ("border-top-left-radius", "7.25px"), ("border-top-right-radius", "7.25px"),
    ("border-bottom-right-radius", "7.25px"), ("border-bottom-left-radius", "7.25px"), ("top", "7.25px"),
    ("right", "7.25px"), ("bottom", "7.25px"), ("left", "7.25px"), ("z-index", "7"), ("opacity", "0.25"),
    ("overflow-x", "scroll"), ("overflow-y", "scroll"), ("background-color", "rgb(1, 2, 3)"),
    ("box-shadow-offset", "1px 2px"), ("box-shadow-color", "red"), ("box-shadow-blur", "1px"),
    ("box-shadow-spread", "-1px"), ("box-shadow-position", "inset"), ("border-clip", "1fr 10%"),
    ("background-image", "url(sample.png)"), ("box-shadow", "1px 2px 3px rgb(1, 2, 3)"),
    ("flex-direction", "column-reverse"), ("flex-wrap", "wrap-reverse"), ("justify-content", "space-evenly"),
    ("align-items", "baseline"), ("align-self", "baseline"), ("align-content", "space-evenly"),
    ("flex-grow", "7"), ("flex-shrink", "7"), ("flex-basis", "7.25px"), ("order", "7"), ("row-gap", "7.25px"),
    ("column-gap", "7.25px"), ("vertical-align", "text-bottom"), ("text-decoration-line", "line-through"),
    ("text-decoration-fill", "context-fill"), ("text-decoration-stroke", "none"),
    ("text-decoration-color", "rgb(1, 2, 3)"), ("grid-template-columns", "7px 9px"),
    ("grid-template-rows", "7px 9px"), ("grid-auto-columns", "7px"), ("grid-auto-rows", "7px"),
    ("grid-auto-flow", "column dense"), ("grid-column-start", "3"), ("grid-column-end", "3"),
    ("grid-row-start", "3"), ("grid-row-end", "3"), ("justify-items", "center"), ("justify-self", "center"),
    ("table-layout", "fixed"), ("transform", "translate(7px, 9px)"), ("transform-origin", "7px 9px"),
    ("translate", "7px 9px"), ("rotate", "x 30deg"), ("scale", "2 3"), ("backface-visibility", "hidden"),
    ("will-change", "transform, opacity"),
    ("content", "\"sample\""), ("aspect-ratio", "7 / 9"), ("background-clip", "content-box"),
    ("grid-template-areas", "\"s\""), ("object-fit", "cover"), ("object-position", "7px 9px"),
    ("background-size", "7px 9px"), ("background-position-x", "7px"), ("background-position-y", "9px"), ("font-feature-settings", "\"liga\" 0"), ("background-repeat", "space"),
    ("background-origin", "content-box"), ("text-overflow", "ellipsis"), ("isolation", "isolate"),
    ("outline-width", "7.25px"), ("outline-style", "dotted"), ("outline-color", "rgb(1, 2, 3)"),
    ("outline-offset", "7.25px"), ("transition-property", "margin, opacity"), ("transition-duration", "2s"),
    ("transition-timing-function", "linear"), ("transition-delay", "1s"), ("animation-name", "slide"),
    ("animation-duration", "2s"), ("animation-timing-function", "linear"), ("animation-delay", "1s"),
    ("animation-iteration-count", "3"), ("animation-direction", "reverse"), ("animation-fill-mode", "both"),
    ("transition-behavior", "allow-discrete"), ("animation-composition", "add"),
    ("animation-range-start", "entry 20%"), ("animation-range-end", "cover"), ("animation-timeline", "scroll()"),
    ("animation-play-state", "paused"), ("clip-path", "circle(7px at 9px 3px)"), ("filter", "blur(7px)"),
    ("backdrop-filter", "sepia(0.25)"), ("container-type", "inline-size"), ("container-name", "sample"),
    ("counter-reset", "sample 7"), ("counter-increment", "sample 7"), ("counter-set", "sample 7"),
    ("quotes", "\"<\" \">\""), ("clip", "rect(7px, 9px, 3px, auto)"),
    ("page", "Chapter"), ("bookmark-level", "1"), ("bookmark-state", "closed"),
    ("text-decoration-style", "wavy"), ("text-decoration-thickness", "7.25px"),
    ("text-underline-offset", "7.25px"), ("hyphens", "none"),
    ("text-emphasis-style", "open sesame"), ("text-emphasis-color", "rgb(1, 2, 3)"), ("text-emphasis-position", "under left"),
    ("text-underline-position", "under left"), ("text-decoration-skip-ink", "none"), ("text-decoration-skip-spaces", "all"),
    ("text-decoration-inset", "7px 9px"), ("caret-shape", "block"), ("caret-animation", "manual"),
    ("user-select", "none"),
    ("letter-spacing", "7.25px"), ("word-spacing", "-7.25px"), ("tab-size", "3"),
    ("text-shadow", "rgb(1, 2, 3) 7px 9px 2px"), ("-webkit-line-clamp", "3"), ("line-clamp", "3 \"more\""), ("-webkit-box-orient", "vertical"),
    ("color-scheme", "only dark"), ("mask-image", "url(sample.png)"), ("mask-mode", "luminance"),
    ("forced-color-adjust", "preserve-parent-color"), ("print-color-adjust", "exact"), ("field-sizing", "content"),
    ("mask-border-source", "url(b.png)"), ("mask-border-slice", "1 2 fill"), ("mask-border-width", "2px auto"),
    ("mask-border-outset", "1 2px"), ("mask-border-repeat", "round space"), ("mask-border-mode", "luminance"),
    ("mask-size", "7px 9px"), ("mask-position", "7px 9px"), ("mask-repeat", "space"), ("mask-origin", "content-box"),
    ("mask-clip", "no-clip"), ("mask-composite", "intersect"), ("mix-blend-mode", "color-dodge"),
    ("transform-style", "preserve-3d"), ("contain", "size layout"),
    ("content-visibility", "hidden"), ("caption-side", "bottom"),
    ("resize", "both"), ("nav-up", "#a"), ("nav-right", "#b"), ("nav-down", "#c"), ("nav-left", "#d"),
    ("appearance", "none"), ("accent-color", "rgb(1, 2, 3)"), ("caret-color", "rgb(1, 2, 3)"),
    ("background-attachment", "fixed"), ("white-space-collapse", "preserve"), ("text-wrap-mode", "nowrap"),
    ("text-wrap-style", "balance"), ("white-space-trim", "discard-before"), ("reading-flow", "flex-visual"),
    ("perspective-origin", "7px 9px"), ("text-justify", "inter-word"), ("transform-box", "border-box"),
    ("clip-rule", "evenodd"), ("mask-type", "alpha"), ("flood-color", "rgb(1, 2, 3)"),
    ("lighting-color", "rgb(1, 2, 3)"), ("color-interpolation-filters", "srgb"), ("image-rendering", "pixelated"),
    ("overflow-anchor", "none"), ("scroll-initial-target", "nearest"),
    ("scroll-snap-align", "end center"), ("scroll-snap-type", "x mandatory"), ("scroll-snap-stop", "always"),
    ("text-box-trim", "trim-both"), ("text-box-edge", "cap alphabetic"),
    ("overscroll-behavior-x", "contain"), ("overscroll-behavior-y", "none"), ("block-step-size", "10px"),
    ("block-step-insert", "padding-box"), ("block-step-align", "center"), ("block-step-round", "down"),
    ("x", "1px"), ("y", "2%"), ("cx", "3px"), ("cy", "4px"), ("r", "5px"), ("rx", "6px"), ("ry", "7px"),
    ("fill-rule", "evenodd"), ("fill-opacity", "0.5"), ("stroke-opacity", "0.5"), ("flood-opacity", "0.5"), ("stop-opacity", "0.5"), ("stop-color", "rgb(1, 2, 3)"),
    ("shape-rendering", "crispedges"), ("vector-effect", "non-scaling-stroke"),
    ("stroke-width", "2"), ("stroke-dashoffset", "-1px"), ("stroke-dasharray", "1 2"), ("stroke-linecap", "round"),
    ("stroke-linejoin", "bevel"), ("stroke-miterlimit", "2"), ("paint-order", "markers"), ("marker-start", "url(#a)"),
    ("marker-mid", "url(#b)"), ("marker-end", "url(#c)"), ("text-anchor", "middle"), ("dominant-baseline", "central"),
    ("alignment-baseline", "middle"), ("baseline-source", "last"), ("baseline-shift", "sub"), ("initial-letter", "3 drop"),
    ("initial-letter-align", "hanging"), ("initial-letter-wrap", "grid"),
    ("scroll-margin-top", "-1px"), ("scroll-margin-right", "1px"), ("scroll-margin-bottom", "2px"), ("scroll-margin-left", "3px"),
    ("scroll-padding-top", "1px"), ("scroll-padding-right", "10%"), ("scroll-padding-bottom", "0px"), ("scroll-padding-left", "calc(1px + 2%)"),
    ("interactivity", "inert"), ("writing-mode", "vertical-rl"), ("text-orientation", "upright"), ("hanging-punctuation", "first last"),
    ("text-combine-upright", "digits 3"),
    ("ruby-align", "center"), ("ruby-position", "under"), ("ruby-merge", "merge"), ("ruby-overhang", "spaces"),
    ("word-space-transform", "space"), ("hyphenate-character", "\"=\""), ("hyphenate-limit-chars", "5 2"),
    ("hyphenate-limit-lines", "3"), ("line-break", "strict"), ("text-align-last", "center"), ("text-align-all", "end"),
    ("text-spacing-trim", "trim-all"), ("text-autospace", "punctuation"), ("text-fit", "grow"),
("interpolate-size", "allow-keywords"), ("image-orientation", "none"),
    ("image-resolution", "2dppx snap"), ("margin-trim", "block"), ("contain-intrinsic-width", "auto 7px"),
    ("contain-intrinsic-height", "7px"), ("overflow-clip-margin", "content-box 7px"), ("object-view-box", "inset(7px)"),
    ("scrollbar-gutter", "stable"), ("perspective", "7px"),
    ("scroll-axis-lock", "none"), ("scroll-target-group", "auto"), ("scroll-marker-group", "after"), ("overlay", "auto"),
    ("reading-order", "3"), ("wrap-inside", "avoid"), ("text-group-align", "center"),
    ("grid-lanes-direction", "column fill-reverse"), ("grid-lanes-pack", "dense"), ("fit-tolerance", "7px"),
    ("view-transition-name", "sample"), ("view-transition-class", "a b"), ("view-transition-group", "nearest"),
    ("list-style-image", "url(m.png)"), ("list-style-position", "inside"), ("-webkit-text-fill-color", "rgb(1, 2, 3)"),
    ("orphans", "3"), ("widows", "3"), ("text-autospace-size", "-0.25"), ("math-depth", "add(2)"), ("math-style", "compact"), ("border-image-source", "linear-gradient(red, blue)"), ("shape-outside", "circle(50%) margin-box"), ("unicode-bidi", "isolate"), ("background-blend-mode", "multiply, screen"),
    ("border-image-outset", "1 2px"), ("border-image-repeat", "round space"),
    ("border-image-slice", "10% 20 fill"), ("border-image-width", "auto 2"),
    ("column-count", "3"), ("column-width", "7px"), ("column-span", "all"), ("column-fill", "auto"),
    ("font-width", "condensed"), ("font-variant-ligatures", "none"), ("font-variant-caps", "small-caps"),
    ("font-variant-alternates", "historical-forms"), ("font-variant-numeric", "ordinal"),
    ("font-variant-east-asian", "ruby"), ("font-variant-position", "sub"), ("font-variant-emoji", "text"),
    ("font-kerning", "none"), ("font-optical-sizing", "none"), ("font-size-adjust", "0.5"),
    ("font-variation-settings", "\"wght\" 700"), ("font-palette", "dark"), ("font-language-override", "\"SRB\""),
    ("font-synthesis-weight", "none"), ("font-synthesis-style", "oblique-only"), ("font-synthesis-small-caps", "none"),
    ("font-synthesis-position", "none"),
    ("corner-top-left-shape", "bevel"), ("corner-top-right-shape", "scoop"),
    ("corner-bottom-right-shape", "superellipse(3)"), ("corner-bottom-left-shape", "notch"),
    ("offset-position", "left top"), ("offset-path", "ray(45deg)"), ("offset-distance", "7px"), ("offset-rotate", "reverse"),
    ("offset-anchor", "right bottom"),
    ("column-height", "10em"), ("column-wrap", "wrap"),
    ("box-decoration-break", "clone"), ("border-shape", "circle() inset(1px) content-box"),
    ("column-rule-width", "7px"), ("column-rule-style", "dotted"), ("column-rule-color", "rgb(1, 2, 3)"),
    ("break-before", "column"), ("break-after", "avoid-page"), ("break-inside", "avoid"),
    ("anchor-name", "--a"), ("anchor-scope", "all"), ("position-anchor", "--a"), ("position-area", "top left"),
    ("position-try-order", "most-width"), ("position-try-fallbacks", "flip-block, --a"), ("position-visibility", "always"),
    ("shape-margin", "7px"), ("shape-image-threshold", "0.5"),
    ("row-rule-width", "7px, repeat(auto, 9px)"), ("row-rule-style", "dotted"), ("row-rule-color", "rgb(1, 2, 3)"),
    ("column-rule-break", "none"), ("row-rule-break", "intersection"), ("column-rule-visibility-items", "all"),
    ("row-rule-visibility-items", "around"), ("rule-overlap", "column-over-row"),
    ("column-rule-inset-cap-start", "7px"), ("column-rule-inset-cap-end", "7%"), ("column-rule-inset-junction-start", "overlap-join"),
    ("column-rule-inset-junction-end", "-7px"), ("row-rule-inset-cap-start", "7px"), ("row-rule-inset-cap-end", "7%"),
    ("row-rule-inset-junction-start", "overlap-join"), ("row-rule-inset-junction-end", "-7px"),
    ("dynamic-range-limit", "constrained"), ("zoom", "125%"), ("stroke-color", "green"),
    ("fill", "rgb(1, 2, 3)"), ("stroke", "rgb(4, 5, 6)"),
];

/// True when the cascade takes `v` for longhand `id`.
pub(crate) fn longhand_valid(id: PropId, v: &[Token]) -> bool {
    if v.is_empty() {
        return false;
    }
    if is_css_wide_tokens(v) {
        return true;
    }
    Builder::for_validation().apply_checked(id, v)
}

/// The normalized input and the longhands already parsed during validation.
/// Direct longhands, pending substitutions and CSS-wide keywords need no token expansion.
pub(crate) struct Validated<'a> {
    tokens: Cow<'a, [Token]>,
    expanded: Vec<Longhand>,
}

pub(crate) fn validate_tokens<'a>(name: &str, tokens: &'a [Token]) -> Option<Validated<'a>> {
    let mut result = Validated { tokens: Cow::Borrowed(trim(tokens)), expanded: Vec::new() };
    if name.starts_with("-webkit-") || !name.starts_with("--") &&
        (name.eq_ignore_ascii_case("-webkit-transform") || crate::random_fn::contains_random(&result.tokens))
    {
        let local = result.tokens.to_mut();
        crate::transform::webkit_unitless_px(name, local);
        crate::random_fn::canonicalize_random(name, local);
    }
    let v = result.tokens.as_ref();
    // CSS Syntax 3 §5.4.8: unclosed `(`, `[`, `{` auto-close at EOF; stray closers still fail.
    if !crate::values::valid_declaration_value(v, false) {
        return None;
    }
    if let Some(custom) = name.strip_prefix("--") {
        return (!custom.is_empty()).then_some(result);
    }
    let lower = lowercase(name);
    if v.is_empty() || matches!(lower.as_ref(), "border-spacing-h" | "border-spacing-v") { return None; }
    let direct = PropId::direct(&lower);
    let canon = if direct.is_some() { lower.as_ref() } else { canonical_property(&lower) };
    let is_shorthand = direct.is_none() && PropId::from_name(canon).is_none();
    if is_shorthand && shorthand_longhands(canon).is_none() {
        return None;
    }
    if crate::attr::contains_subst(v) {
        return crate::attr::valid_subst_calls(v, false).then_some(result);
    }
    if is_css_wide_tokens(v) { return Some(result); }
    if let Some(id) = direct {
        return longhand_valid(id, trim(v)).then_some(result);
    }
    // A CSS-wide keyword never combines with other values, though a word of a multi-word
    // `font` family name may spell one (CSS Fonts 4 §3.1.1); `font` checks its family itself.
    if is_shorthand && canon != "font" && crate::values::components(v).any(|c| is_css_wide_tokens(c)) {
        return None;
    }
    if !expand(&lower, v, &mut result.expanded) {
        return None;
    }
    result.expanded.iter().all(|(id, value)| longhand_valid(*id, trim(value))).then_some(result)
}

/// Validates `name: value` for `CSS.supports(name, value)` and
/// `el.style.setProperty`. Returns the value as serialized tokens, or `None`
/// when the property is unknown or the value is invalid for it.
pub fn validate_declaration(name: &str, value: &str) -> Option<String> {
    let name = name.trim();
    let tokens = tokenize(value);
    let valid = validate_tokens(name, &tokens)?;
    let text = serialize(&valid.tokens);
    let text = text.trim();
    let custom_space = name.starts_with("--") && text.is_empty() && !tokens.is_empty();
    Some(if custom_space { " ".into() } else { text.to_owned() })
}

/// One condition operand: a parenthesized block, a function or a word.
enum Item<'a> {
    Parens(&'a [Token]),
    Function(&'a str, &'a [Token]),
    Word(&'a str),
}

fn items(v: &[Token]) -> Option<Vec<Item<'_>>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < v.len() {
        match &v[i] {
            Token::Whitespace => i += 1,
            Token::LeftParen | Token::Function(_) => {
                // End of input closes an open block (CSS Syntax 3 §5).
                let end = crate::tokenizer::block_end(v, i).min(v.len());
                out.push(match &v[i] {
                    Token::Function(name) => Item::Function(name, &v[i + 1..end]),
                    _ => Item::Parens(&v[i + 1..end]),
                });
                i = end + 1;
            }
            Token::Ident(word) => {
                out.push(Item::Word(word));
                i += 1;
            }
            _ => return None,
        }
    }
    Some(out)
}

fn supports_declaration(v: &[Token]) -> Option<bool> {
    match trim(v) {
        [Token::Ident(name), rest @ ..] => match trim(rest) {
            [Token::Colon, value @ ..] => {
                // CSS Conditional 3 §2: `@supports (prop: val !important)` allows a single trailing `!important`.
                let mut val = trim(value);
                if let [head @ .., Token::Ident(word)] = val {
                    if word.eq_ignore_ascii_case("important") {
                        if let [before @ .., Token::Delim('!')] = trim(head) {
                            val = trim(before);
                        }
                    }
                }
                // `attr(prefix|name)` needs its prefix declared (CSS Namespaces 3 §3).
                let mut local = Vec::new();
                let mut i = 0;
                while i < val.len() {
                    if let (Token::Ident(prefix), Some(Token::Delim('|'))) = (&val[i], val.get(i + 1)) {
                        if crate::selector::declared_prefix(prefix).is_none() { return Some(false); }
                        i += 2;
                        continue;
                    }
                    local.push(val[i].clone());
                    i += 1;
                }
                Some(validate_tokens(name, &local).is_some())
            }
            _ => None,
        },
        _ => None,
    }
}

fn in_parens(item: &Item) -> Option<bool> {
    match item {
        Item::Parens(inner) => Some(supports_condition(inner).or_else(|| supports_declaration(inner)).unwrap_or(false)),
        Item::Function(name, args) if name.eq_ignore_ascii_case("selector") => Some(crate::selector::supports_selector(args)),
        Item::Function(name, args) if name.eq_ignore_ascii_case("font-tech") => {
            let ok = comp_ident(trim(args)).is_some_and(|w| matches!(
                w.to_ascii_lowercase().as_str(),
                "features-opentype" | "features-aat" | "features-graphite" | "variations"
                    | "color-colrv0" | "color-colrv1" | "color-svg" | "color-sbix"
                    | "color-cbdt" | "palettes" | "incremental"
            ));
            Some(ok)
        }
        Item::Function(name, args) if name.eq_ignore_ascii_case("font-format") => {
            let ok = match trim(args) {
                [Token::Ident(w)] => matches!(
                    w.to_ascii_lowercase().as_str(),
                    "collection" | "embedded-opentype" | "opentype" | "svg" | "truetype" | "woff" | "woff2"
                ),
                _ => false,
            };
            Some(ok)
        }
        Item::Function(name, args) if name.eq_ignore_ascii_case("at-rule") => {
            let ok = match trim(args) {
                // `@charset` is not an at-rule (CSS Syntax 3 §3.2).
                [Token::AtKeyword(at)] => matches!(
                    at.to_ascii_lowercase().as_str(),
                    "swash" | "annotation" | "ornaments" | "stylistic" | "styleset" | "character-variant"
                        | "historical-forms" | "import" | "namespace" | "media" | "supports" | "layer" | "scope"
                        | "container" | "keyframes" | "font-face" | "property" | "page"
                        | "starting-style" | "counter-style" | "font-palette-values" | "view-transition"
                ),
                _ => false,
            };
            Some(ok)
        }
        // Named features (CSS Conditional 5): anchor positions follow transforms here.
        Item::Function(name, args) if name.eq_ignore_ascii_case("named-feature") => {
            Some(matches!(trim(args), [Token::Ident(w)] if w.eq_ignore_ascii_case("anchor-position-follows-transforms")))
        }
        Item::Function(..) => Some(false),
        Item::Word(_) => None,
    }
}

/// CSS Conditional Rules 3 §2: `not <in-parens>`, or in-parens joined by
/// one operator (`and` or `or`). `None` when the text is not a condition.
fn supports_condition(v: &[Token]) -> Option<bool> {
    let items = items(v)?;
    match items.as_slice() {
        [] => None,
        [Item::Word(w), operand] if w.eq_ignore_ascii_case("not") => in_parens(operand).map(|b| !b),
        [first, rest @ ..] => {
            let mut value = in_parens(first)?;
            if rest.len() % 2 != 0 {
                return None;
            }
            let mut op: Option<bool> = None;
            for pair in rest.chunks(2) {
                let Item::Word(w) = &pair[0] else { return None };
                let is_and = if w.eq_ignore_ascii_case("and") {
                    true
                } else if w.eq_ignore_ascii_case("or") {
                    false
                } else {
                    return None;
                };
                if op.is_some_and(|o| o != is_and) {
                    return None;
                }
                op = Some(is_and);
                let rhs = in_parens(&pair[1])?;
                value = if is_and { value && rhs } else { value || rhs };
            }
            Some(value)
        }
    }
}

/// Evaluates an `@supports` prelude (CSS Conditional 3 §2).
pub(crate) fn eval_supports_tokens(tokens: &[Token]) -> bool {
    crate::tokenizer::within_nesting_limit(tokens) && supports_condition(trim(tokens)).unwrap_or(false)
}

/// Evaluates an `@import ... supports(...)` argument: a supports condition or a bare declaration.
/// Returns `None` when the argument is syntactically invalid (dropping the `@import`).
pub(crate) fn eval_supports_import(tokens: &[Token]) -> Option<bool> {
    let t = trim(tokens);
    if !crate::tokenizer::within_nesting_limit(t) { return None; }
    supports_condition(t).or_else(|| supports_declaration(t))
}

/// Evaluates `@supports` condition text, or the one-argument
/// `CSS.supports(conditionText)`, which also takes a bare declaration.
pub fn eval_supports_str(condition: &str) -> bool {
    let tokens = tokenize(condition);
    eval_supports_import(&tokens).unwrap_or(false)
}

/// Re-escape decoded names before emitting CSS that will be tokenized again.
pub(crate) fn escaped_token(t: &Token) -> Token {
    match t {
        Token::Ident(n) => Token::Ident(css_escape(n).into()),
        Token::Function(n) => Token::Function(css_escape(n).into()),
        Token::AtKeyword(n) => Token::AtKeyword(css_escape(n).into()),
        Token::Hash { value, is_id } => Token::Hash { value: css_escape(value).into(), is_id: *is_id },
        t => t.clone(),
    }
}

pub(crate) fn serialize_escaped(tokens: &[Token]) -> String {
    serialize(&tokens.iter().map(escaped_token).collect::<Vec<_>>())
}

/// CSSOM §4.2 "serialize a group of selectors" over an already valid selector list:
/// combinators and commas take canonical spacing, names are escaped, attribute values
/// quoted, legacy pseudo-elements take `::`, and a universal selector or `*|` prefix that
/// changes nothing is dropped. `default_namespace` says the sheet declares one.
pub fn serialize_selector(selector: &str, default_namespace: bool) -> String {
    let mut out = String::with_capacity(selector.len());
    selector_list(&tokenize(selector), default_namespace, &mut out);
    out
}

fn selector_list(tokens: &[Token], default_ns: bool, out: &mut String) {
    let tokens = trim(tokens);
    let is_boundary = |t: Option<&Token>| matches!(t, None | Some(Token::Whitespace | Token::Comma | Token::Delim('>' | '+' | '~')));
    let mut i = 0;
    while i < tokens.len() {
        match &tokens[i] {
            Token::Whitespace | Token::Comma | Token::Delim('>' | '+' | '~') => {
                let (mut comma, mut combinator) = (false, None);
                while let Some(t) = tokens.get(i) {
                    match t {
                        Token::Comma => comma = true,
                        Token::Delim(c @ ('>' | '+' | '~')) => combinator = Some(*c),
                        Token::Whitespace => {}
                        _ => break,
                    }
                    i += 1;
                }
                match (comma, combinator) {
                    (true, _) => out.push_str(", "),
                    // A relative selector starts with its combinator.
                    (_, Some(c)) => {
                        if !out.is_empty() && !out.ends_with('(') && !out.ends_with(' ') { out.push(' '); }
                        out.push(c);
                        out.push(' ');
                    }
                    _ => out.push(' '),
                }
                continue;
            }
            Token::Delim('*') if i >= 2 && tokens[i - 2] == Token::Delim('.')
                && matches!(&tokens[i - 1], Token::Ident(n) if n.ends_with('-')) => out.push('*'),
            Token::Delim('*') => {
                // `*|x`, `*|*`: the prefix says "any namespace", which is the default without
                // a default namespace.
                if tokens.get(i + 1) == Some(&Token::Delim('|')) {
                    let universal = tokens.get(i + 2) == Some(&Token::Delim('*'));
                    let alone = is_boundary(tokens.get(i + 3));
                    if !default_ns {
                        i += 2;
                        continue;
                    }
                    out.push_str("*|");
                    i += 2;
                    if universal && !alone {
                        // `*|*.c` keeps the universal selector: the prefix needs it.
                        out.push('*');
                        i += 1;
                    }
                    continue;
                }
                let prefixed = out.ends_with('|') || tokens.get(i + 1) == Some(&Token::Delim('|'));
                if prefixed || is_boundary(tokens.get(i + 1)) { out.push('*'); }
            }
            Token::Ident(name) => out.push_str(&css_escape(name)),
            Token::Hash { value, .. } => {
                out.push('#');
                out.push_str(&css_escape(value));
            }
            Token::LeftBracket => {
                let end = block_end(tokens, i).min(tokens.len());
                attribute_selector(&tokens[i + 1..end], out);
                i = end + 1;
                continue;
            }
            Token::Colon => {
                let double = tokens.get(i + 1) == Some(&Token::Colon);
                let at = i + if double { 2 } else { 1 };
                let legacy = matches!(tokens.get(at), Some(Token::Ident(n))
                    if ["before", "after", "first-line", "first-letter"].iter().any(|p| n.eq_ignore_ascii_case(p)));
                out.push(':');
                if double || legacy { out.push(':'); }
                i = at;
                match tokens.get(at) {
                    Some(Token::Ident(name)) => {
                        out.push_str(&css_escape(&name.to_ascii_lowercase()));
                        i += 1;
                    }
                    Some(Token::Function(name)) => {
                        let end = block_end(tokens, at).min(tokens.len());
                        let name = name.to_ascii_lowercase();
                        out.push_str(&name);
                        out.push('(');
                        let args = trim(&tokens[at + 1..end]);
                        if matches!(name.as_str(), "not" | "is" | "where" | "has" | "host" | "host-context" | "slotted" | "cue") {
                            selector_list(args, default_ns, out);
                        } else if name.starts_with("nth-") {
                            let of = args.iter().position(|t| matches!(t, Token::Ident(w) if w.eq_ignore_ascii_case("of")));
                            match of {
                                Some(of) => {
                                    serialize_into(out, trim(&args[..of]));
                                    out.push_str(" of ");
                                    selector_list(&args[of + 1..], default_ns, out);
                                }
                                None => serialize_into(out, args),
                            }
                        } else {
                            for t in args {
                                match t {
                                    Token::Ident(n) => out.push_str(&css_escape(n)),
                                    t => serialize_into(out, std::slice::from_ref(t)),
                                }
                            }
                        }
                        out.push(')');
                        i = end + 1;
                    }
                    _ => {}
                }
                continue;
            }
            t => serialize_into(out, std::slice::from_ref(t)),
        }
        i += 1;
    }
}

/// `[name]` / `[name op "value" flag]`; an empty namespace prefix is the default for attributes.
fn attribute_selector(tokens: &[Token], out: &mut String) {
    let mut tokens = tokens.iter().filter(|t| !matches!(t, Token::Whitespace)).peekable();
    tokens.next_if(|t| matches!(t, Token::Delim('|')));
    out.push('[');
    let mut value_next = false;
    let mut after_value = false;
    for t in tokens {
        match t {
            Token::Ident(name) | Token::String(name) if value_next => {
                crate::tokenizer::push_string(out, name);
                value_next = false;
                after_value = true;
            }
            Token::Ident(flag) if after_value => {
                out.push(' ');
                out.push_str(&flag.to_ascii_lowercase());
            }
            Token::Ident(name) => out.push_str(&css_escape(name)),
            Token::Delim('=') => {
                out.push('=');
                value_next = true;
            }
            Token::Delim(c) => out.push(*c),
            t => serialize_into(out, std::slice::from_ref(t)),
        }
    }
    out.push(']');
}

/// CSSOM §2.1 `CSS.escape(ident)`.
pub fn css_escape(ident: &str) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(ident.len());
    for (i, c) in ident.char_indices() {
        let code = c as u32;
        if c == '\0' {
            out.push('\u{FFFD}');
        } else if (1..=0x1F).contains(&code) || code == 0x7F
            || (i == 0 && c.is_ascii_digit())
            || (i == 1 && c.is_ascii_digit() && ident.starts_with('-'))
        {
            write!(out, "\\{code:x} ").unwrap();
        } else if ident == "-" {
            out.push_str("\\-");
        } else if code >= 0x80 || c == '-' || c == '_' || c.is_ascii_alphanumeric() {
            out.push(c);
        } else {
            out.push('\\');
            out.push(c);
        }
    }
    out
}

/// A metric descriptor's value (CSS Fonts 4 §4.9): a non-negative percentage, and `normal` for
/// the overrides.
fn face_percentage(name: &str, value: &[Token]) -> Option<String> {
    match value {
        [Token::Ident(w)] if name != "size-adjust" && w.eq_ignore_ascii_case("normal") => Some("normal".to_owned()),
        _ => {
            crate::font_face::parse_face_percentage(value)?;
            if matches!(value, [Token::Percentage(_)]) { Some(serialize(value)) }
            else { crate::calc_serialize::canonicalize_math_in_tokens(value) }
        }
    }
}

/// The value of `prop` in an inline style attribute, as `el.style` reads it:
/// a declared longhand, a longhand set by a declared shorthand, or a
/// shorthand rebuilt from its declared longhands.
pub fn get_inline_property(style_attr: &str, prop: &str) -> String {
    inline_property(&parse_inline_style(style_attr), prop)
}

fn specified_value(name: &str, tokens: &[Token]) -> String {
    crate::cssom_specified::serialize_specified_property(name, tokens).unwrap_or_else(|| {
        crate::calc_serialize::canonicalize_math_in_tokens(tokens).unwrap_or_else(|| serialize(tokens)).trim().to_owned()
    })
}

/// A component of a reconstructed shorthand has no surrounding whitespace.
pub(crate) fn specified_longhand(id: PropId, tokens: &[Token]) -> String {
    let value = specified_value(id.name(), tokens);
    let trimmed = value.trim();
    if trimmed.len() == value.len() { value } else { trimmed.to_owned() }
}

/// Reads a property of a parsed block, including its shorthand and priority rules.
/// Callers serializing several longhands only need to parse the source once.
pub fn inline_property(decls: &[Declaration], prop: &str) -> String {
    // Cascade order within a block is source order, with important declarations last.
    let ordered = decls.iter().filter(|d| !d.important).chain(decls.iter().filter(|d| d.important));
    if prop.starts_with("--") {
        return ordered.rev().find(|d| d.name == prop)
            .map(|d| {
                let s = d.declaration_value_text();
                let t = s.trim();
                if t.is_empty() { " ".to_owned() } else { t.to_owned() }
            })
            .unwrap_or_default();
    }
    let lower = lowercase(prop);
    let key = lower.as_ref();
    // The `@font-face` descriptors that name no property; a rule's `style` reads them here.
    if key == "unicode-range" {
        return ordered.rev().filter(|d| d.name == key)
            .find_map(|d| crate::parse_unicode_range(&d.value))
            .map(|ranges| ranges.into_iter().map(|r| serialize(&[Token::UnicodeRange(r.start, r.end)]))
                .collect::<Vec<_>>().join(", ")).unwrap_or_default();
    }
    if matches!(key, "ascent-override" | "descent-override" | "line-gap-override" | "size-adjust") {
        return ordered.rev().filter(|d| d.name == key)
            .find_map(|d| face_percentage(key, trim(&d.value)))
            .unwrap_or_default();
    }
    let canon = canonical_property(key);
    let longhand = PropId::from_name(canon);
    let ids = match longhand {
        None | Some(PropId::VerticalAlign) => shorthand_longhands(canon).unwrap_or_default(),
        _ => longhand.as_slice(),
    };
    // A complete shorthand can sometimes be read directly. Others always
    // serialize from their canonical longhands, unless awaiting substitution.
    let rebuild = (matches!(canon, "margin" | "padding" | "list-style" | "animation" | "transition") || crate::corner_props::longhands(canon).is_some())
        && !decls.iter().any(|d| crate::attr::contains_subst(&d.value));
    // Visit winners first. A filled slot holds its importance and specified
    // text, or no text if its shorthand is still waiting for substitution.
    let mut last = vec![None; ids.len()];
    for d in ordered.rev() {
        if last.iter().all(Option::is_some) { break; }
        if d.name.starts_with("--") { continue; }
        let source = canonical_property(&d.name);
        let direct = d.name == key || source == canon;
        let one = PropId::from_name(source);
        let group = shorthand_longhands(source);
        if !direct && !one.is_some_and(|id| ids.contains(&id))
            && !group.is_some_and(|sh| sh.iter().any(|id| ids.contains(id))) { continue; }
        let trimmed = trim(&d.value);
        let Some(mut valid) = validate_tokens(&d.name, trimmed) else { continue };
        if direct && !rebuild && last.iter().all(Option::is_none) {
            return d.raw.as_ref().map_or_else(|| specified_value(canon, trimmed), |raw| raw.to_string());
        }
        let pending = crate::attr::contains_subst(trimmed);
        let wide = comp_ident(trimmed).and_then(crate::prepared_fast::CssWideKeyword::from_word);
        if source == "vertical-align" {
            let parts = if pending {
                [None, None, None]
            } else if wide.is_some() {
                crate::svg_props::VERTICAL.map(|_| Some(serialize(trimmed)))
            } else {
                let Some(parsed) = crate::svg_props::vertical_align(trimmed, &Default::default()) else { continue };
                parsed.map(|p| Some(p.spec))
            };
            for (id, value) in crate::svg_props::VERTICAL.into_iter().zip(parts) {
                if let Some(i) = ids.iter().position(|x| *x == id) {
                    last[i].get_or_insert((d.important, value));
                }
            }
            continue;
        }
        // A system font has no individually specified longhands. Its
        // font-variant shorthand still starts with all features normal.
        let system_font = source == "font" && crate::fonts_props::system_font(trimmed).is_some();
        if pending || system_font || wide.is_some() {
            // The legacy line clamp is both a stored value and a shorthand.
            // A pending value occupies its own slot. A keyword resets the group.
            let written = if wide.is_none() && one.is_some() { one.as_slice() } else { group.unwrap_or(one.as_slice()) };
            for (slot, id) in last.iter_mut().zip(ids) {
                if slot.is_some() || !written.contains(id) { continue; }
                let value = if let Some(kw) = wide { Some(kw.name().to_owned()) }
                    else if one.is_some() && ids.len() == 1 { Some(d.declaration_value_text().trim().to_owned()) }
                    else { (system_font && canon == "font-variant").then(|| "normal".to_owned()) };
                *slot = Some((d.important, value));
            }
            continue;
        }
        // Direct longhands need expansion only for reconstruction. Read original
        // tokens when a compatibility rule changed them for validation.
        if valid.expanded.is_empty() || matches!(&valid.tokens, Cow::Owned(local) if local.as_slice() != trimmed)
            || d.name.bytes().any(|b| b.is_ascii_uppercase())
        {
            valid.expanded.clear();
            if !expand(&d.name, trimmed, &mut valid.expanded) { continue; }
        }
        for (longhand, value) in valid.expanded.into_iter().rev() {
            let Some(i) = ids.iter().position(|id| *id == longhand) else { continue };
            if last[i].is_some() { continue; }
            let vt = trim(&value);
            // Border shorthands reset their omitted parts to the initial keyword.
            let name = longhand.name();
            let text = if source.starts_with("border") && matches!(vt, [Token::Ident(w)] if w.eq_ignore_ascii_case("initial")) {
                match name {
                    n if n.ends_with("-width") => "medium",
                    n if n.ends_with("-style") => "none",
                    n if n.ends_with("-color") => "currentcolor",
                    _ => "initial",
                }.to_owned()
            } else { specified_longhand(longhand, vt) };
            last[i] = Some((d.important, Some(text)));
        }
    }
    let first_imp = last.first().and_then(|l| l.as_ref().map(|(imp, _)| *imp));
    let mut values = Vec::with_capacity(last.len());
    for slot in last {
        let Some((imp, Some(v))) = slot else { return String::new() };
        if Some(imp) != first_imp {
            return String::new();
        }
        values.push(v);
    }
    if let Some(first) = values.first() {
        if values.iter().all(|v| v == first) && is_css_wide(first) {
            return first.to_ascii_lowercase();
        }
        // A CSS-wide keyword stands for a whole shorthand or not at all.
        if values.len() > 1 && canon != "all" && values.iter().any(|v| is_css_wide(v)) {
            return String::new();
        }
    }
    if canon.starts_with("page-break-") && values.len() == 1 {
        return crate::multicol_props::page_break(&values[0]).to_owned();
    }
    if let Some(s) = crate::gaps_props::format(canon, &values, false) {
        return s;
    }
    if let Some(s) = crate::fonts_props::format(canon, &values, false) {
        return s;
    }
    if let Some(s) = crate::corner_props::format(canon, &values) {
        return s;
    }
    if let Some(s) = crate::motion_props::format(canon, &values) {
        return s;
    }
    let border_side = |width: &str, style: &str, color: &str| {
        crate::cssom_specified::format_border_side(Some(width), Some(style), Some(color)).unwrap_or_default()
    };
    match (canon, values.as_slice()) {
        ("-webkit-text-stroke", [_, _]) => values.join(" "),
        ("vertical-align", [source, align, shift]) => crate::svg_props::format_vertical([source, align, shift]),
        ("white-space", [collapse, mode, trim]) => crate::extra_props::format_white_space_shorthand(collapse, mode, trim),
        ("text-wrap", [mode, style]) => crate::extra_props::format_text_wrap_shorthand(mode, style),
        ("contain-intrinsic-size", [width, height]) => crate::props_ext::format_pair(width, height),
        ("animation-range", [start, end]) => crate::anim::range::format_range(start, end),
        ("container", [_, kind]) => if kind == "normal" { values.remove(0) } else { values.join(" / ") },
        ("animation" | "transition", parts) => crate::anim::specified_shorthand(parts),
        ("text-spacing", [trim, space]) => crate::props_ext::format_text_spacing(trim, space),
        ("position-try", [order, fallbacks]) => crate::anchor_props::format_position_try(order, fallbacks),
        ("columns", [width, count, height, wrap]) => {
            // The shorthand cannot express a `column-wrap` other than the one it resets to.
            if wrap != "auto" { return String::new(); }
            crate::multicol_props::format_columns(width, count, height)
        }
        ("list-style", [kind, position, image]) => crate::counters::format_list_style(kind, position, image),
        ("background" | "mask", layers) => crate::extra_props::rebuild_layers(canon, layers),
        ("background-position", [x, y]) => crate::cssom_specified_fx::pair_position_axes(x, y),
        ("mask-border" | "border-image", parts) => crate::mask_border::rebuild(parts),
        ("border", parts) => {
            let (sides, image) = parts.split_at(12);
            if image != crate::mask_border::BORDER_INITIAL || !sides.chunks_exact(4).all(|v| v.iter().all(|s| *s == v[0])) {
                return String::new();
            }
            border_side(&sides[0], &sides[4], &sides[8])
        }
        ("border-block" | "border-inline", [width, end_width, style, end_style, color, end_color]) => {
            if width != end_width || style != end_style || color != end_color { return String::new(); }
            border_side(width, style, color)
        }
        ("outline" | "border-top" | "border-right" | "border-bottom" | "border-left", [width, style, color]) => {
            border_side(width, style, color)
        }
        ("flex", [grow, shrink, basis]) => crate::cssom_specified::rebuild_flex(grow, shrink, basis),
        ("flex-flow", [direction, wrap]) => crate::extra_props::format_flex_flow(direction, wrap),
        ("grid-column" | "grid-row", [_, _]) | ("grid-area", [_, _, _, _]) => {
            let joined = values.join(" / ");
            crate::cssom_specified::serialize_specified_property(canon, &tokenize(&joined)).unwrap_or(joined)
        }
        ("grid-template" | "grid" | "grid-lanes", parts) => crate::grid_shorthand::format_shorthand(canon, parts).unwrap_or_default(),
        (_, [_]) => values.remove(0),
        (_, [_, _, _, _]) => sides::<String>(values.try_into().expect("four values")),
        (_, [first, second]) if first == second => values.remove(0),
        (_, [_, _]) => values.join(" "),
        _ => String::new(),
    }
}

/// The two axes of `border-spacing` are internal cascade slots.
fn listed_name(id: PropId) -> Option<&'static str> {
    match id {
        PropId::BorderSpacingH => Some("border-spacing"),
        PropId::BorderSpacingV => None,
        _ => Some(id.name()),
    }
}

/// A CSS-wide keyword and a pending substitution cover the same longhands.
fn property_ids(canonical: &str) -> impl DoubleEndedIterator<Item = PropId> {
    let group = shorthand_longhands(canonical);
    let single = if group.is_none() { PropId::from_name(canonical) } else { None };
    group.unwrap_or_default().iter().copied().chain(single)
}

/// The listed physical longhands of a plain property name. Custom properties,
/// escapes and other CSS syntax need the caller's original declaration parser.
pub fn listed_longhands(name: &str) -> Option<impl Iterator<Item = &'static str>> {
    if name.starts_with("--") || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
        return None;
    }
    Some(property_ids(canonical_property(&lowercase(name))).filter_map(listed_name))
}

/// The physical longhands of a `name: initial;` declaration.
pub fn initial_longhands(name: &str) -> Vec<String> {
    match listed_longhands(name) {
        Some(names) => names.map(str::to_owned).collect(),
        None => declared_longhands(&format!("{name}: initial;")),
    }
}

/// The longhands an inline style declares, in order, each once (at its last
/// position), for `CSSStyleDeclaration.length` and `item()`.
pub fn declared_longhands(style_attr: &str) -> Vec<String> {
    inline_longhands(&parse_inline_style(style_attr))
}

/// Listed longhands of a parsed block, preserving shorthand expansion order.
pub fn inline_longhands(decls: &[Declaration]) -> Vec<String> {
    let mut names = Vec::<String>::new();
    let mut expanded = Vec::new();
    let mut seen = [false; PropId::COUNT];
    // Walk backwards so the last declaration of each name wins without a
    // quadratic scan of the properties listed by `all`.
    for d in decls.iter().rev() {
        if d.name.starts_with("--") {
            if !names.iter().any(|name| d.name == *name) { names.push(d.name.to_string()); }
            continue;
        }
        let mut add = |id: PropId| {
            if !seen[id as usize] {
                seen[id as usize] = true;
                names.extend(listed_name(id).map(str::to_owned));
            }
        };
        let canon = canonical_property(&d.name);
        if canon == "vertical-align" {
            if validate_tokens(&d.name, &d.value).is_none() { continue; }
        } else if crate::attr::contains_subst(&d.value) {
            // Individual longhand values remain unavailable until substitution.
            if !crate::attr::valid_subst_calls(&d.value, false) { continue; }
        } else if let Some(id) = PropId::direct(canon) {
            add(id);
            continue;
        } else if canon != "all" || !is_css_wide_tokens(trim(&d.value)) {
            expanded.clear();
            if expand(&d.name, trim(&d.value), &mut expanded) {
                for (id, _) in expanded.iter().rev() { add(*id); }
            }
            continue;
        }
        property_ids(canon).rev().for_each(add);
    }
    names.reverse();
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_longhands_leave_the_declared_tokens_unchanged() {
        let mut expanded = Vec::new();
        for &(name, sample) in SAMPLES {
            let Some(id) = PropId::direct(name) else { continue };
            let value = tokenize(sample);
            expanded.clear();
            assert!(expand(name, &value, &mut expanded), "{name}");
            assert_eq!(expanded, [(id, value)], "{name}");
        }
        for name in ["-webkit-line-clamp", "-webkit-mask-composite", "word-wrap", "margin-inline-start"] {
            assert_eq!(PropId::direct(name), None, "{name}");
        }
        expanded.clear();
        assert!(expand("all", &tokenize("initial"), &mut expanded));
        assert_eq!(declared_longhands("all: initial"), expanded.into_iter().filter_map(|(id, _)| listed_name(id)).collect::<Vec<_>>());
    }

    #[test]
    fn initial_longhands_match_the_declaration_parser() {
        let edge_cases = [
            "", "--", "--X", "--💡", "1width", "-9", "_", "Color", " width", "width/**/", "height;",
            r"w\69 dth", r"--a\ b", "padding:1px; color", "-webkit-mask-composite", "-moz-transform",
            "border-spacing-h", "border-spacing-v", "word-wrap", "grid-gap", "unknown", "vertical-align",
        ];
        for name in computed_longhand_names().iter().chain(SHORTHAND_NAMES)
            .copied().chain(CSS_PROP_TABLE.iter().map(|row| row.1)).chain(edge_cases)
        {
            let parsed = declared_longhands(&format!("{name}: initial;"));
            assert_eq!(initial_longhands(name), parsed, "{name}");
            if let Some(names) = listed_longhands(name) {
                assert_eq!(names.collect::<Vec<_>>(), declared_longhands(&format!("{name}: initial")), "{name}");
            }
        }
        for name in ["--X", "width/**/", "padding:1px; color", r"w\69 dth"] {
            assert!(listed_longhands(name).is_none());
        }
        let mixed = "margin: 0; --x:1; color: red; --y:1; margin-top: 1px; --x: 2; border-spacing: 3px";
        assert_eq!(declared_longhands(mixed), ["margin-right", "margin-bottom", "margin-left", "color", "--y",
            "margin-top", "--x", "border-spacing"]);
        for name in ["-webkit-line-clamp", "vertical-align"] {
            assert!(listed_longhands(name).unwrap().count() > 1, "{name}");
        }
    }

    #[test]
    fn declarations_keep_the_winning_priority_and_pending_values() {
        for (text, name, expected) in [
            ("margin: 1px 2px !important; margin-left: 4px", "margin", "1px 2px"),
            ("margin: 1px 2px; margin-left: 4px !important", "margin", ""),
            ("margin: 1px 2px; margin-left: bad", "margin", "1px 2px"),
            ("margin: var(--d); margin-left:0", "margin", ""),
            ("margin-left: 3px; margin: var(--d)", "margin-left", ""),
            ("all:INITIAL", "border-left-width", "initial"),
            ("direction: rtl; all:initial", "direction", "rtl"),
            ("color: red !important; all: initial", "color", "red"),
            ("border: solid; border-top-color:red", "border-bottom-width", "medium"),
            ("all: unset; border-left-width: 2px", "border-width", ""),
        ] {
            assert_eq!(get_inline_property(text, name), expected, "{text}: {name}");
        }
    }

    #[test]
    fn pending_shorthand_declares_its_constituents() {
        assert_eq!(declared_longhands("transition:var(--timing)"), declared_longhands("transition:initial"));
        assert!(declared_longhands("transition:var()").is_empty());
        assert_eq!(declared_longhands("transition:var(foo)"), declared_longhands("transition:initial"));
        assert_eq!(declared_longhands("margin:var(--s); margin-left:3px").len(), 4);
        assert_eq!(get_inline_property("transition:var(--timing)", "transition-property"), "");
        assert_eq!(get_inline_property("transition:var(--timing)", "transition"), "var(--timing)");
        for name in ["speak", "scroll-behavior", "font-presentation"] {
            assert!(validate_declaration(name, "inherit").is_some());
            assert!(validate_declaration(name, "bogus").is_none());
        }
        assert!(validate_declaration("unsupported-property", "inherit").is_none());
    }

    #[test]
    fn declared_spacing_and_rebuilt_logical_shorthands() {
        assert_eq!(declared_longhands("border-spacing:3px 4px"), ["border-spacing"]);
        assert_eq!(declared_longhands("border-spacing:var(--space)"), ["border-spacing"]);
        assert_eq!(get_inline_property("container-name:card; container-type:normal", "container"), "card");
        assert_eq!(get_inline_property("container-type:size; container-name:card", "container"), "card / size");
        let sides = "border-width:2px; border-style:none; border-color:currentcolor";
        assert_eq!(get_inline_property(sides, "border-inline"), "2px");
        assert_eq!(get_inline_property(sides, "border-block"), "2px");
        assert_eq!(get_inline_property(&format!("{sides};border-top:solid"), "border-block"), "");
    }

    #[test]
    fn border_shorthand_requires_uniform_sides_and_initial_image() {
        let sides = "border-width:1px; border-style:none; border-color:currentcolor";
        assert_eq!(get_inline_property(sides, "border"), "");
        assert_eq!(get_inline_property(&format!("{sides};border-image:none"), "border"), "1px");
        assert_eq!(get_inline_property("border:1px; border-image-slice:20%", "border"), "");
        assert_eq!(get_inline_property("border:solid; border-style:dotted", "border"), "dotted");
        assert_eq!(get_inline_property("border:solid; border-left:1px solid", "border"), "");
        assert_eq!(get_inline_property("border-image-width:7; border:inherit", "border-image-width"), "inherit");
        assert_eq!(get_inline_property("outline-width:2px; outline-style:dotted; outline-color:blue", "outline"), "2px dotted blue");
    }
    use crate::values::LengthOrAuto;
    use makepad_web_types::{Color, Size};

    #[test]
    fn idl_names_resolve_shorthands_and_webkit_prefixes() {
        for (idl, css) in [
            ("colorAdjust", Some("print-color-adjust")), ("fieldSizing", Some("field-sizing")),
            ("fontStretch", Some("font-stretch")), ("appearance", Some("appearance")),
            ("columns", Some("columns")), ("columnRule", Some("column-rule")), ("gridLanes", Some("grid-lanes")),
            ("placeContent", Some("place-content")), ("placeItems", Some("place-items")), ("placeSelf", Some("place-self")),
            ("webkitTextFillColor", Some("-webkit-text-fill-color")), ("transformStyle", Some("transform-style")),
            ("gridLanesDirection", Some("grid-lanes-direction")), ("bogusName", None), ("webkitBogus", None),
        ] {
            assert_eq!(css_property_for_idl(idl), css, "{idl}");
        }
        assert!(CSS_PROP_TABLE.len() <= 260, "the runtime's per-row table holds 260 rows");
    }

    #[test]
    fn table_covers_every_property_and_samples_are_valid() {
        let names: Vec<&str> = CSS_PROP_TABLE.iter().map(|p| p.1).collect();
        let mut missing: std::collections::HashSet<_> = shorthand_longhands("all").unwrap().iter().copied().collect();
        missing.insert(PropId::Direction); // Excluded from the `all` shorthand.
        missing.insert(PropId::UnicodeBidi);
        let bogus = tokenize("! bogus");
        for (name, value) in SAMPLES {
            let id = PropId::from_name(name).expect("sample names a longhand");
            assert!(missing.remove(&id), "duplicate sample for {name}");
            // Extended longhands are reached through the style and computed-style proxies.
            let proxied = name.starts_with("border-spacing-") || crate::props_ext::def(id).is_some();
            assert!(proxied || names.contains(name), "table misses {name}");
            assert!(longhand_valid(id, trim(&tokenize(value))), "{name} rejects sample {value}");
            assert!(!longhand_valid(id, &bogus), "{name} accepts ! bogus");
        }
        assert!(missing.is_empty(), "missing samples for {missing:?}");
        assert_eq!(css_property_for_idl("cssFloat"), Some("float"));
        assert_eq!(css_property_for_idl("borderTopLeftRadius"), Some("border-top-left-radius"));
    }

    #[test]
    fn declarations_validate_like_the_cascade() {
        let ok = |n: &str, v: &str| validate_declaration(n, v).is_some();
        for (n, v) in [("display", "inline"), ("display", "flex"), ("width", "auto"), ("width", "100px"),
            ("color", "black"), ("opacity", "1"), ("position", "static"), ("z-index", "auto"), ("z-index", "-3"),
            ("transform", "none"), ("flex-grow", "0"), ("margin", "10px 20px"), ("border", "1px solid red"),
            ("transition", "opacity 1s"), ("animation-duration", "2s"), ("grid-template-columns", "1fr 2fr"),
            ("width", "inherit"), ("width", "var(--w)"), ("--x", "anything [ ok ]"), ("cursor", "url(a.png), pointer"),
            ("pointer-events", "none"), ("list-style", "square inside"), ("font", "12px/1 Ahem"), ("margin-top", "-5px")] {
            assert!(ok(n, v), "{n}: {v} must be valid");
        }
        for (n, v) in [("display", "bogus"), ("width", "bogus"), ("width", "-1px"), ("padding", "-5px"),
            ("line-height", "-2px"), ("z-index", "1.5"), ("order", "2.5"), ("cursor", "bogus"),
            ("pointer-events", "maybe"), ("list-style", "square bogus"), ("color", "red !important"),
            ("border-spacing-h", "2px"), ("outline-bogus", "1px"), ("border", "1px solid nope"),
            ("width", "var()"), ("width", "10px)"), ("--", "x"), ("display", "")] {
            assert!(!ok(n, v), "{n}: {v} must be invalid");
        }
    }

    #[test]
    fn supports_conditions_and_escape() {
        assert!(eval_supports_str("(display: flex)"));
        assert!(!eval_supports_str("(display: bogus)"));
        assert!(eval_supports_str("(width: 10px) and (not (color: nope))"));
        assert!(eval_supports_str("(color: nope) or (color: red)"));
        assert!(!eval_supports_str("(color: red) and (color: red) or (color: red)"));
        assert!(eval_supports_str("selector(div > p)"));
        assert!(!eval_supports_str("selector(div >>> p)"));
        assert!(eval_supports_str("display: grid"));
        assert!(!eval_supports_str("unknown-fn(x)"));
        assert_eq!(css_escape("1a:b"), "\\31 a\\:b");
        assert_eq!(css_escape("-"), "\\-");
        assert_eq!(css_escape("-2x"), "-\\32 x");
        assert_eq!(css_escape("a\u{0}b\u{7f}"), "a\u{FFFD}b\\7f ");
    }

    #[test]
    fn inline_properties_read_through_shorthands() {
        let style = "margin: 10px 20px; padding-top: 1px; padding-right: 2px; padding-bottom: 1px; padding-left: 2px";
        assert_eq!(get_inline_property(style, "margin-top"), "10px");
        assert_eq!(get_inline_property(style, "margin-left"), "20px");
        assert_eq!(get_inline_property(style, "margin"), "10px 20px");
        assert_eq!(get_inline_property(style, "padding"), "1px 2px");
        assert_eq!(get_inline_property(style, "border"), "");
        assert_eq!(get_inline_property("margin-top: 5px; margin: 1px", "margin-top"), "1px");
        assert_eq!(get_inline_property("transition: opacity 1s", "transition"), "opacity 1s");
        assert_eq!(get_inline_property("transition:allow-discrete display 3s 1s, normal opacity", "transition"),
            "display 3s 1s allow-discrete, opacity");
        assert_eq!(get_inline_property("transition:all 0s -1s; transition-property: --Color", "transition"), "--Color 0s -1s");
        assert_eq!(get_inline_property("transition:opacity 1s; transition-delay:1s, 2s", "transition"), "");
        assert_eq!(declared_longhands("color: red; padding: 1px 2px; --x: 1; color: blue").len(), 6);
    }

    #[test]
    fn logical_pairs_serialize_start_to_end() {
        use crate::ua::tests::{read, El};
        let engine = crate::StyleEngine::new();
        let css = "writing-mode: vertical-rl; direction: rtl; margin: 1px 2px 3px 4px; padding: 8px; \
            inset-inline: auto 20%; border-block: 3px double red; border-inline-color: blue red; \
            scroll-margin: 1px 2px 3px 4px; scroll-padding-inline: auto 6%";
        let style = engine.compute_style(El("div"), None, &crate::parse_inline_style(css), Default::default());
        assert_eq!(read(&style, "margin-block"), "2px 4px");
        assert_eq!(read(&style, "margin-inline"), "3px 1px");
        assert_eq!(read(&style, "padding-inline"), "8px");
        assert_eq!(read(&style, "scroll-margin-block"), "2px 4px");
        assert_eq!(read(&style, "scroll-padding-inline"), "auto 6%");
        assert_eq!(read(&style, "inset-inline"), "auto 20%");
        assert_eq!(read(&style, "border-block"), "3px double rgb(255, 0, 0)");
        assert_eq!(read(&style, "border-block-width"), "3px");
        assert_eq!(read(&style, "border-block-style"), "double");
        assert_eq!(read(&style, "border-inline-color"), "rgb(0, 0, 255) rgb(255, 0, 0)");
        assert_eq!(read(&style, "border-inline"), "");
        assert_eq!(get_inline_property(css, "border-block-start"), "3px double red");
        assert_eq!(get_inline_property("border-block-color: #123 #123", "border-block-color"), "rgb(17, 34, 51)");
        assert_eq!(get_inline_property("border-inline-style: hidden hidden", "border-inline-style"), "hidden");
        assert_eq!(get_inline_property("border-block-width: 2px 2px", "border-block-width"), "2px");
        assert_eq!(get_inline_property("margin-inline-start: var(--a); margin-inline-end: 2px", "margin-inline"), "");
        assert_eq!(get_inline_property("margin-inline: var(--a) 2px", "margin-inline"), "var(--a) 2px");
    }

    #[test]
    fn written_forms_survive_where_the_used_value_is_coarser() {
        use crate::ua::tests::{read, El};
        let engine = crate::StyleEngine::new();
        let style = |css: &str| engine.compute_style(El("div"), None, &crate::parse_inline_style(css), Default::default());
        for (css, property, want) in [
            ("border: groove 0.5px", "border-top-style", "groove"),
            ("border: groove 0.5px", "border-top-width", "1px"),
            ("border: solid 2.7px", "border-top-width", "2px"),
            ("border-style: solid; border-width: hairline", "border-left-width", "1px"),
            ("outline: ridge 2px", "outline-style", "ridge"),
            ("list-style-type: '-'", "list-style-type", "\"-\""),
            ("font-family: 'serif', serif", "font-family", "\"serif\", serif"),
        ] {
            assert_eq!(read(&style(css), property), want, "{css}");
        }
        assert_eq!(get_inline_property("border-left: red solid medium", "border-left"), "solid red");
        assert_eq!(get_inline_property("border-color: red red red red", "border-color"), "red");
        assert_eq!(get_inline_property("border: 1px solid", "border-image-source"), "none");
    }

    #[test]
    fn computed_values_serialize_in_cssom_form() {
        let mut s = ComputedStyle::default();
        s.box_style.limits_mut().max_width = LengthOrAuto::Auto;
        s.box_style.margin.left = LengthOrAuto::px(4.0);
        s.box_style.misc_mut().content = Content::Text("hi".into());
        let get = |s: &ComputedStyle, p| serialize_computed_property(s, None, None, Size::new(100.0, 50.0), p);
        assert_eq!(get(&s, "max-width"), "none");
        assert_eq!(get(&s, "display"), "inline");
        assert_eq!(get(&s, "color"), "rgb(0, 0, 0)");
        assert_eq!(get(&s, "margin"), "0px 0px 0px 4px");
        assert_eq!(get(&s, "content"), "\"hi\"");
        assert_eq!(get(&s, "transform"), "none");
        assert_eq!(get(&s, "border-top-width"), "0px");
        assert_eq!(get(&s, "transition-duration"), "0s");
        for (a, text) in [(128, "0.5"), (77, "0.3"), (1, "0.004")] {
            std::sync::Arc::make_mut(&mut s.inherited).color = Color::rgba(0, 0, 255, a);
            assert_eq!(get(&s, "color"), format!("rgba(0, 0, 255, {text})"), "alpha {a} in its shortest round-trip form");
        }
    }
}
