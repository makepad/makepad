#![forbid(unsafe_code)]
//! CSSOM support: the camelCase property table, declaration validation for
//! `el.style` and `CSS.supports`, `@supports` condition text, computed value
//! serialization for `getComputedStyle` and `CSS.escape`.
//!
//! Each expanded longhand is validated by the cascade's own parser,
//! which reports success even when the value equals the current style.

use crate::parser::parse_inline_style;
use crate::selector::parse_selector_list;
use crate::shorthand::{expand, trim, Builder};
use crate::style::*;
use crate::tokenizer::{serialize, tokenize, Token};
use crate::values::comp_ident;
use crate::cssom_serialize::sides;

pub use crate::cssom_serialize::{serialize_computed_property, serialize_computed_property_with_grid, serialize_computed_property_with_grid_range};

/// camelCase IDL attribute to CSS property name, for every longhand the
/// cascade computes, every shorthand it expands and every alias it maps.
pub const CSS_PROP_TABLE: &[(&str, &str)] = &[
    ("cssFloat", "float"), ("color", "color"), ("fontFamily", "font-family"), ("fontSize", "font-size"),
    ("fontWeight", "font-weight"), ("fontStyle", "font-style"), ("lineHeight", "line-height"),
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
    ("transition", "transition"), ("animation", "animation"), ("margin", "margin"), ("padding", "padding"),
    ("inset", "inset"), ("border", "border"), ("borderTop", "border-top"), ("borderRight", "border-right"),
    ("borderBottom", "border-bottom"), ("borderLeft", "border-left"), ("borderWidth", "border-width"),
    ("borderStyle", "border-style"), ("borderColor", "border-color"), ("borderRadius", "border-radius"),
    ("background", "background"), ("flex", "flex"), ("flexFlow", "flex-flow"), ("gap", "gap"),
    ("font", "font"), ("overflow", "overflow"), ("textDecoration", "text-decoration"),
    ("listStyle", "list-style"), ("placeContent", "place-content"), ("gridColumn", "grid-column"),
    ("gridRow", "grid-row"), ("gridArea", "grid-area"), ("borderSpacing", "border-spacing"),
    ("placeItems", "place-items"), ("placeSelf", "place-self"), ("marginInline", "margin-inline"),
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
    ("appearance", "appearance"), ("accentColor", "accent-color"), ("caretColor", "caret-color"),
    ("backgroundAttachment", "background-attachment"), ("whiteSpaceCollapse", "white-space-collapse"),
    ("textWrapMode", "text-wrap-mode"), ("textWrapStyle", "text-wrap-style"), ("whiteSpaceTrim", "white-space-trim"),
    ("readingFlow", "reading-flow"), ("perspectiveOrigin", "perspective-origin"), ("textJustify", "text-justify"),
    ("transformBox", "transform-box"), ("clipRule", "clip-rule"), ("maskType", "mask-type"),
    ("floodColor", "flood-color"), ("lightingColor", "lighting-color"),
    ("colorInterpolationFilters", "color-interpolation-filters"), ("imageRendering", "image-rendering"),
];

/// The CSS property name for a camelCase (or already dashed) IDL name: a table row, any
/// longhand or shorthand the engine supports, or a `webkit`-prefixed one (`webkitTextFillColor`).
pub fn css_property_for_idl(idl: &str) -> Option<&'static str> {
    if matches!(idl, "wordWrap" | "word-wrap") { return Some("word-wrap"); }
    if let Some((_, css)) = CSS_PROP_TABLE.iter().find(|(camel, _)| *camel == idl) {
        return Some(css);
    }
    let mut name = String::new();
    for ch in idl.chars() {
        if ch.is_ascii_uppercase() {
            name.push('-');
            name.push(ch.to_ascii_lowercase());
        } else {
            name.push(ch);
        }
    }
    if name.starts_with("webkit-") {
        name.insert(0, '-');
    }
    if !crate::prop_id::is_supported_property(&name) {
        return None;
    }
    PropId::from_name(&name)
        .map(PropId::name)
        .or_else(|| crate::prop_id::SHORTHAND_NAMES.iter().find(|s| **s == name).copied())
}

fn is_css_wide(v: &[Token]) -> bool {
    comp_ident(v).is_some_and(|w| {
        ["inherit", "initial", "unset", "revert", "revert-layer", "revert-rule"]
            .iter()
            .any(|k| w.eq_ignore_ascii_case(k))
    })
}

/// A value for every longhand that differs from its initial value.
#[cfg(test)]
const SAMPLES: &[(&str, &str)] = &[
    ("text-size-adjust", "150%"),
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
    ("background-image", "url(sample.png)"), ("box-shadow", "1px 2px 3px rgb(1, 2, 3)"),
    ("flex-direction", "column-reverse"), ("flex-wrap", "wrap-reverse"), ("justify-content", "space-evenly"),
    ("align-items", "baseline"), ("align-self", "baseline"), ("align-content", "space-evenly"),
    ("flex-grow", "7"), ("flex-shrink", "7"), ("flex-basis", "7.25px"), ("order", "7"), ("row-gap", "7.25px"),
    ("column-gap", "7.25px"), ("vertical-align", "text-bottom"), ("text-decoration-line", "line-through"),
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
    ("animation-play-state", "paused"), ("clip-path", "circle(7px at 9px 3px)"), ("filter", "blur(7px)"),
    ("backdrop-filter", "sepia(0.25)"), ("container-type", "inline-size"), ("container-name", "sample"),
    ("counter-reset", "sample 7"), ("counter-increment", "sample 7"), ("counter-set", "sample 7"),
    ("quotes", "\"<\" \">\""), ("clip", "rect(7px, 9px, 3px, auto)"),
    ("text-decoration-style", "wavy"), ("text-decoration-thickness", "7.25px"),
    ("text-underline-offset", "7.25px"), ("hyphens", "none"),
    ("letter-spacing", "7.25px"), ("word-spacing", "-7.25px"), ("tab-size", "3"),
    ("text-shadow", "rgb(1, 2, 3) 7px 9px 2px"), ("-webkit-line-clamp", "3"), ("line-clamp", "3 \"more\""), ("-webkit-box-orient", "vertical"),
    ("color-scheme", "only dark"), ("mask-image", "url(sample.png)"), ("mask-mode", "luminance"),
    ("mask-border-source", "url(b.png)"), ("mask-border-slice", "1 2 fill"), ("mask-border-width", "2px auto"),
    ("mask-border-outset", "1 2px"), ("mask-border-repeat", "round space"), ("mask-border-mode", "luminance"),
    ("mask-size", "7px 9px"), ("mask-position", "7px 9px"), ("mask-repeat", "space"), ("mask-origin", "content-box"),
    ("mask-clip", "no-clip"), ("mask-composite", "intersect"), ("mix-blend-mode", "color-dodge"),
    ("transform-style", "preserve-3d"), ("contain", "size layout"),
    ("content-visibility", "hidden"), ("caption-side", "bottom"),
    ("appearance", "none"), ("accent-color", "rgb(1, 2, 3)"), ("caret-color", "rgb(1, 2, 3)"),
    ("background-attachment", "fixed"), ("white-space-collapse", "preserve"), ("text-wrap-mode", "nowrap"),
    ("text-wrap-style", "balance"), ("white-space-trim", "discard-before"), ("reading-flow", "flex-visual"),
    ("perspective-origin", "7px 9px"), ("text-justify", "inter-word"), ("transform-box", "border-box"),
    ("clip-rule", "evenodd"), ("mask-type", "alpha"), ("flood-color", "rgb(1, 2, 3)"),
    ("lighting-color", "rgb(1, 2, 3)"), ("color-interpolation-filters", "srgb"), ("image-rendering", "pixelated"),
    ("scroll-snap-align", "end center"), ("interactivity", "inert"), ("writing-mode", "vertical-rl"), ("text-orientation", "upright"), ("hanging-punctuation", "first last"),
    ("text-combine-upright", "digits 3"),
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
    ("view-transition-name", "sample"), ("view-transition-class", "a b"),
    ("list-style-image", "url(m.png)"), ("list-style-position", "inside"), ("-webkit-text-fill-color", "rgb(1, 2, 3)"),
    ("orphans", "3"), ("widows", "3"), ("text-autospace-size", "-0.25"), ("math-depth", "add(2)"), ("border-image-source", "linear-gradient(red, blue)"), ("shape-outside", "circle(50%) margin-box"), ("unicode-bidi", "isolate"), ("background-blend-mode", "multiply, screen"),
    ("border-image-outset", "1 2px"), ("border-image-repeat", "round space"),
    ("border-image-slice", "10% 20 fill"), ("border-image-width", "auto 2"),
    ("column-count", "3"), ("column-width", "7px"), ("column-span", "all"), ("column-fill", "auto"),
    ("column-rule-width", "7px"), ("column-rule-style", "dotted"), ("column-rule-color", "rgb(1, 2, 3)"),
    ("break-before", "column"), ("break-after", "avoid-page"), ("break-inside", "avoid"),
];

/// True when the cascade takes `v` for longhand `id`.
pub(crate) fn longhand_valid(id: PropId, v: &[Token]) -> bool {
    if v.is_empty() {
        return false;
    }
    if is_css_wide(v) {
        return true;
    }
    Builder::for_validation().apply_checked(id, v)
}

fn validate_tokens(name: &str, tokens: &[Token]) -> Option<String> {
    let mut quirked;
    let mut v = trim(tokens);
    if name.starts_with("-webkit-") || !name.starts_with("--") && v.iter().any(|t| matches!(t, Token::Function(_))) {
        quirked = v.to_vec();
        crate::transform::webkit_unitless_px(name, &mut quirked);
        crate::random_fn::canonicalize_random(name, &mut quirked);
        v = &quirked[..];
    }
    // CSS Syntax 3 §5.4.8: unclosed `(`, `[`, `{` auto-close at EOF; stray closers still fail.
    if !crate::values::valid_declaration_value(v, false) {
        return None;
    }
    let text = serialize(v).trim().to_owned();
    if let Some(custom) = name.strip_prefix("--") {
        if custom.is_empty() {
            return None;
        }
        return Some(if text.is_empty() && !tokens.is_empty() { " ".to_owned() } else { text });
    }
    if v.is_empty() {
        return None;
    }
    let lower = name.to_ascii_lowercase();
    if matches!(lower.as_str(), "border-spacing-h" | "border-spacing-v") {
        return None;
    }
    let canon = canonical_property(&lower);
    if PropId::from_name(canon).is_none() && shorthand_longhands(canon).is_none() {
        return None;
    }
    if crate::attr::contains_subst(v) {
        return crate::attr::valid_subst_calls(v, false).then_some(text);
    }
    if is_css_wide(v) {
        return Some(text);
    }
    let is_shorthand = PropId::from_name(canon).is_none();
    if is_shorthand && crate::values::split_components(v).iter().any(|c| is_css_wide(c)) {
        return None;
    }
    let mut longhands = Vec::new();
    if !expand(&lower, v, &mut longhands) {
        return None;
    }
    longhands.iter().all(|(id, value)| longhand_valid(*id, trim(value))).then_some(text)
}

/// Validates `name: value` for `CSS.supports(name, value)` and
/// `el.style.setProperty`. Returns the value as serialized tokens, or `None`
/// when the property is unknown or the value is invalid for it.
pub fn validate_declaration(name: &str, value: &str) -> Option<String> {
    validate_tokens(name.trim(), &tokenize(value))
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
                let end = crate::tokenizer::block_end(v, i);
                if end >= v.len() {
                    return None;
                }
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
                Some(validate_tokens(name, val).is_some())
            }
            _ => None,
        },
        _ => None,
    }
}

fn in_parens(item: &Item) -> Option<bool> {
    match item {
        Item::Parens(inner) => Some(supports_condition(inner).or_else(|| supports_declaration(inner)).unwrap_or(false)),
        Item::Function(name, args) if name.eq_ignore_ascii_case("selector") => Some(parse_selector_list(trim(args)).is_ok()),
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
                [Token::Ident(w)] | [Token::String(w)] => matches!(
                    w.to_ascii_lowercase().as_str(),
                    "collection" | "embedded-opentype" | "opentype" | "svg" | "truetype" | "woff" | "woff2"
                ),
                _ => false,
            };
            Some(ok)
        }
        Item::Function(name, args) if name.eq_ignore_ascii_case("at-rule") => {
            let ok = match trim(args) {
                [Token::AtKeyword(at)] => matches!(
                    at.to_ascii_lowercase().as_str(),
                    "charset" | "import" | "namespace" | "media" | "supports" | "layer" | "scope"
                        | "container" | "keyframes" | "font-face" | "property" | "page"
                        | "starting-style" | "counter-style" | "font-palette-values" | "view-transition"
                ),
                _ => false,
            };
            Some(ok)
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
    supports_condition(trim(tokens)).unwrap_or(false)
}

/// Evaluates an `@import ... supports(...)` argument: a supports condition or a bare declaration.
/// Returns `None` when the argument is syntactically invalid (dropping the `@import`).
pub(crate) fn eval_supports_import(tokens: &[Token]) -> Option<bool> {
    let t = trim(tokens);
    supports_condition(t).or_else(|| supports_declaration(t))
}

/// Evaluates `@supports` condition text, or the one-argument
/// `CSS.supports(conditionText)`, which also takes a bare declaration.
pub fn eval_supports_str(condition: &str) -> bool {
    let tokens = tokenize(condition);
    supports_condition(&tokens).or_else(|| supports_declaration(&tokens)).unwrap_or(false)
}

/// CSSOM §2.1 `CSS.escape(ident)`.
pub fn css_escape(ident: &str) -> String {
    let chars: Vec<char> = ident.chars().collect();
    let mut out = String::with_capacity(ident.len());
    for (i, &c) in chars.iter().enumerate() {
        let code = c as u32;
        if c == '\0' {
            out.push('\u{FFFD}');
        } else if (1..=0x1F).contains(&code) || code == 0x7F
            || (i == 0 && c.is_ascii_digit())
            || (i == 1 && c.is_ascii_digit() && chars[0] == '-')
        {
            out.push_str(&format!("\\{code:x} "));
        } else if i == 0 && c == '-' && chars.len() == 1 {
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

/// The value of `prop` in an inline style attribute, as `el.style` reads it:
/// a declared longhand, a longhand set by a declared shorthand, or a
/// shorthand rebuilt from its declared longhands.
pub fn get_inline_property(style_attr: &str, prop: &str) -> String {
    let decls = parse_inline_style(style_attr);
    let key = if prop.starts_with("--") { prop.to_owned() } else { prop.to_ascii_lowercase() };
    // Cascade order within one declaration block: normal declarations in source order,
    // then `!important` declarations in source order.
    let ordered: Vec<(usize, &crate::parser::Declaration)> = decls
        .iter()
        .enumerate()
        .filter(|(_, d)| !d.important)
        .chain(decls.iter().enumerate().filter(|(_, d)| d.important))
        .collect();
    if key.starts_with("--") {
        return ordered
            .iter()
            .rev()
            .find(|(_, d)| d.name == key)
            .map(|(_, d)| {
                let s = d.declaration_value_text();
                let t = s.trim();
                if t.is_empty() { " ".to_owned() } else { t.to_owned() }
            })
            .unwrap_or_default();
    }
    let canon = canonical_property(&key);
    let ids: Vec<PropId> = match (PropId::from_name(canon), shorthand_longhands(canon)) {
        (Some(id), _) => vec![id],
        (None, Some(ids)) => ids.to_vec(),
        _ => Vec::new(),
    };
    let mut direct: Option<usize> = None;
    // The last declaration (in cascade order) that sets each longhand: `None` value means pending substitution.
    let mut last: Vec<Option<(usize, bool, Option<String>)>> = vec![None; ids.len()];
    for (ord, (_, d)) in ordered.iter().enumerate() {
        if d.name.starts_with("--") {
            continue;
        }
        let d_canon = canonical_property(&d.name);
        let relevant = d.name == key
            || d_canon == canon
            || PropId::from_name(d_canon).is_some_and(|id| ids.contains(&id))
            || shorthand_longhands(d_canon).is_some_and(|sh| sh.iter().any(|id| ids.contains(id)));
        if !relevant {
            continue;
        }
        let trimmed = trim(&d.value);
        if validate_tokens(&d.name, trimmed).is_none() {
            continue;
        }
        if d.name == key || d_canon == canon {
            direct = Some(ord);
        }
        if crate::attr::contains_subst(trimmed) {
            if let Some(id) = PropId::from_name(d_canon) {
                if let Some(i) = ids.iter().position(|x| *x == id) {
                    last[i] = Some((ord, d.important, Some(d.declaration_value_text().trim().to_owned())));
                }
            } else if let Some(sh_ids) = shorthand_longhands(d_canon) {
                for &id in sh_ids {
                    if let Some(i) = ids.iter().position(|x| *x == id) {
                        last[i] = Some((ord, d.important, None));
                    }
                }
            }
            continue;
        }
        let mut out = Vec::new();
        if !expand(&d.name, trimmed, &mut out) {
            continue;
        }
        for (longhand, value) in out {
            if let Some(i) = ids.iter().position(|id| *id == longhand) {
                let vt = trim(&value);
                let ser = crate::cssom_specified::serialize_specified_property(longhand.name(), vt)
                    .or_else(|| crate::calc_serialize::canonicalize_math_in_tokens(vt))
                    .unwrap_or_else(|| serialize(vt))
                    .trim()
                    .to_owned();
                last[i] = Some((ord, d.important, Some(ser)));
            }
        }
    }
    let raw = |ord: usize| {
        if let Some(raw) = &ordered[ord].1.raw { return raw.to_string(); }
        let toks = trim(&ordered[ord].1.value);
        if let Some(s) = crate::cssom_specified::serialize_specified_property(canon, toks) {
            return s;
        }
        crate::calc_serialize::canonicalize_math_in_tokens(toks)
            .unwrap_or_else(|| serialize(toks))
            .trim()
            .to_owned()
    };
    match direct {
        Some(ord) if !ids.is_empty() && last.iter().all(|l| l.as_ref().is_none_or(|(a, _, _)| *a <= ord)) => {
            return raw(ord);
        }
        _ => {}
    }
    let first_imp = last.first().and_then(|l| l.as_ref().map(|(_, imp, _)| *imp));
    let mut values = Vec::with_capacity(last.len());
    for slot in last {
        let Some((_, imp, Some(v))) = slot else { return String::new() };
        if Some(imp) != first_imp {
            return String::new();
        }
        values.push(v);
    }
    if let Some(first) = values.first() {
        if values.iter().all(|v| v == first)
            && ["inherit", "initial", "unset", "revert", "revert-layer", "revert-rule"]
                .iter()
                .any(|k| first.eq_ignore_ascii_case(k))
        {
            return first.to_ascii_lowercase();
        }
    }
    match canon {
        "white-space" if values.len() == 3 => {
            return crate::extra_props::format_white_space_shorthand(&values[0], &values[1], &values[2]);
        }
        "text-wrap" if values.len() == 2 => {
            return crate::extra_props::format_text_wrap_shorthand(&values[0], &values[1]);
        }
        "contain-intrinsic-size" if values.len() == 2 => return crate::props_ext::format_pair(&values[0], &values[1]),
        "text-spacing" if values.len() == 2 => return crate::props_ext::format_text_spacing(&values[0], &values[1]),
        "columns" if values.len() == 2 => return crate::multicol_props::format_columns(&values[0], &values[1]),
        "column-rule" if values.len() == 3 => {
            return crate::multicol_props::format_column_rule(&values[0], &values[1], &values[2]);
        }
        "list-style" if values.len() == 3 => return crate::counters::format_list_style(&values[0], &values[1], &values[2]),
        "background" if values.len() == 9 => return crate::extra_props::rebuild_background(&values),
        "background-position" if values.len() == 2 => {
            return crate::cssom_specified_fx::pair_position_axes(&values[0], &values[1]);
        }
        "mask" if values.len() == 14 => return crate::mask::rebuild_mask(&values),
        "mask-border" if values.len() == 6 => return crate::mask_border::rebuild(&values),
        "flex" if values.len() == 3 => return crate::cssom_specified::rebuild_flex(&values[0], &values[1], &values[2]),
        "flex-flow" if values.len() == 2 => {
            return match (values[0].as_str(), values[1].as_str()) {
                ("row", "nowrap") => "row".to_owned(),
                ("row", w) => w.to_owned(),
                (d, "nowrap") => d.to_owned(),
                (d, w) => format!("{d} {w}"),
            };
        }
        "grid-column" | "grid-row" if values.len() == 2 => {
            let joined = format!("{} / {}", values[0], values[1]);
            let t = tokenize(&joined);
            return crate::cssom_specified::serialize_specified_property(canon, &t).unwrap_or(joined);
        }
        "grid-area" if values.len() == 4 => {
            let joined = values.join(" / ");
            let t = tokenize(&joined);
            return crate::cssom_specified::serialize_specified_property(canon, &t).unwrap_or(joined);
        }
        "grid-template" if values.len() == 3 => {
            return crate::grid_shorthand::rebuild_grid_template(&values[0], &values[1], &values[2]);
        }
        "grid-lanes" if values.len() == 4 => {
            return crate::grid_shorthand::format_grid_lanes_shorthand(&values[0], &values[1], &values[2], &values[3]);
        }
        "grid" if values.len() == 6 => {
            return crate::grid_shorthand::rebuild_grid(&values[0], &values[1], &values[2], &values[3], &values[4], &values[5]);
        }
        "place-content" | "place-items" | "place-self" if values.len() == 2 => {
            return crate::align::format_place(&values[0], &values[1], canon == "place-content");
        }
        _ => {}
    }
    match values.len() {
        1 => values[0].clone(),
        4 if !matches!(canon, "grid-area") => sides(values.try_into().expect("four values")),
        2 if values[0] == values[1] => values[0].clone(),
        2 => values.join(" "),
        _ => String::new(),
    }
}

/// The longhands an inline style declares, in order, each once (at its last
/// position), for `CSSStyleDeclaration.length` and `item()`.
pub fn declared_longhands(style_attr: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for d in parse_inline_style(style_attr) {
        let mut out = Vec::new();
        let longhands: Vec<String> = if d.name.starts_with("--") {
            vec![d.name.clone()]
        } else if expand(&d.name, trim(&d.value), &mut out) {
            out.iter().map(|(id, _)| id.name().to_owned()).collect()
        } else {
            continue;
        };
        for name in longhands {
            names.retain(|n| *n != name);
            names.push(name);
        }
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::values::LengthOrAuto;
    use makepad_web_types::{Color, Size};

    #[test]
    fn idl_names_resolve_shorthands_and_webkit_prefixes() {
        for (idl, css) in [
            ("columns", Some("columns")), ("columnRule", Some("column-rule")), ("gridLanes", Some("grid-lanes")),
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
        assert_eq!(declared_longhands("color: red; padding: 1px 2px; --x: 1; color: blue").len(), 6);
    }

    #[test]
    fn computed_values_serialize_in_cssom_form() {
        let mut s = ComputedStyle::default();
        s.box_style.max_width = LengthOrAuto::Auto;
        s.box_style.margin.left = LengthOrAuto::px(4.0);
        s.box_style.content = Content::Text("hi".into());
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
