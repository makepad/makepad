//! Downloadable font descriptors and the font selection syntax shared with FontFaceSet.
#![forbid(unsafe_code)]
use crate::shorthand::{parse_font_family, trim};
use crate::values::{parse_angle, comma_items, components, split_components, unit_to_px, LengthCtx};
use crate::url_mod::UrlRequestSpec;
use crate::{tokenize, CssRule, FontFaceRule, Token};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum FontSrc {
    Url { url: String, format: Option<String> },
    Local(String),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum FontDisplay {
    #[default]
    Auto,
    Block,
    Swap,
    Fallback,
    Optional,
}

impl FontDisplay {
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s.to_ascii_lowercase().as_str() {
            "auto" => Self::Auto,
            "block" => Self::Block,
            "swap" => Self::Swap,
            "fallback" => Self::Fallback,
            "optional" => Self::Optional,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct UnicodeRange {
    pub start: u32,
    pub end: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ParsedFontFace {
    pub family: String,
    pub srcs: Vec<FontSrc>,
    pub weight_min: u16,
    pub weight_max: u16,
    pub italic: bool,
    pub display: FontDisplay,
    pub unicode_ranges: Vec<UnicodeRange>,
    /// The `font-weight`, `font-style` and `font-width` descriptors as `FontFace` reads them.
    pub weight_text: String,
    pub style_text: String,
    pub width_text: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ParsedCssFont {
    pub families: Vec<String>,
    pub weight: u16,
    pub italic: bool,
    pub size_px: f32,
}

/// How far a face's weight range is from the desired weight, in CSS Fonts 4 §5.2 search
/// order; lower is tried first. From 400 to 500 heavier faces up to 500 come first, then
/// lighter ones; below 400 lighter ones come first, above 500 heavier ones.
pub fn font_weight_rank(want: u16, (lo, hi): (u16, u16)) -> (u8, u16) {
    let (lighter, heavier) = (hi < want, lo > want);
    if !lighter && !heavier {
        (0, 0)
    } else if (400..=500).contains(&want) {
        match heavier {
            true if lo <= 500 => (1, lo - want),
            true => (3, lo - want),
            false => (2, want - hi),
        }
    } else if lighter == (want < 400) {
        (1, if lighter { want - hi } else { lo - want })
    } else {
        (2, if lighter { want - hi } else { lo - want })
    }
}

/// A negative literal is invalid. A calculation is clamped at computed-value time.
pub(crate) fn parse_face_percentage(value: &[Token]) -> Option<f32> {
    if matches!(value, [Token::Percentage(p)] if *p < 0.0) { return None; }
    crate::calc::parse_percentage(value, &LengthCtx::default()).map(|p| p.max(0.0) / 100.0)
}

/// CSS Fonts §4.9 overrides are fractions of the used font size. They change line
/// layout, while the origin of the face's glyphs relative to its baseline stays put.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FontMetricOverrides {
    ascent: Option<f32>,
    descent: Option<f32>,
    line_gap: Option<f32>,
    pub(crate) size_adjust: Option<f32>,
}

impl FontMetricOverrides {
    fn parse(rule: &FontFaceRule) -> Option<std::sync::Arc<Self>> {
        let mut metrics = Self::default();
        for d in &rule.declarations {
            let slot = match d.name.as_str() {
                "size-adjust" => {
                    if let Some(scale) = parse_face_percentage(trim(&d.value)) {
                        metrics.size_adjust = (scale != 1.0).then_some(scale);
                    }
                    continue;
                }
                "ascent-override" => &mut metrics.ascent,
                "descent-override" => &mut metrics.descent,
                "line-gap-override" => &mut metrics.line_gap,
                _ => continue,
            };
            let value = trim(&d.value);
            if matches!(value, [Token::Ident(w)] if w.eq_ignore_ascii_case("normal")) {
                *slot = None;
            } else if let Some(ratio) = parse_face_percentage(value) {
                *slot = Some(ratio);
            }
        }
        (metrics != Self::default()).then(|| std::sync::Arc::new(metrics))
    }

    pub fn apply(&self, em: f32, metrics: makepad_web_types::FontMetrics) -> makepad_web_types::FontMetrics {
        let ascent = self.ascent.map_or(metrics.ascent, |a| a * em);
        let descent = self.descent.map_or(metrics.descent, |d| d * em);
        let gap = self.line_gap.map_or(metrics.line_height - metrics.ascent - metrics.descent, |g| g * em);
        makepad_web_types::FontMetrics { ascent, descent, line_height: ascent + descent + gap }
    }
}

/// The descriptors needed to select font metrics.
#[derive(Clone)]
pub(crate) struct MetricFace {
    width: (f32, f32),
    weight: (u16, u16),
    style: FaceStyle,
    ahem: bool,
    metrics: Option<std::sync::Arc<FontMetricOverrides>>,
}

#[derive(Clone, Copy, PartialEq)]
enum FaceStyle { Normal, Oblique, Italic }

impl FaceStyle {
    fn from_style(slanted: bool, text: &str) -> Self {
        if !slanted { Self::Normal } else if text.starts_with("oblique") { Self::Oblique } else { Self::Italic }
    }

    fn rank(self, face: Self) -> u8 {
        if face == self { return 0; }
        // Italic can use an oblique face. For oblique, prefer an upright
        // face that can be slanted before falling back to italic.
        match (self, face) {
            (Self::Italic | Self::Normal, Self::Oblique) | (Self::Oblique, Self::Normal) => 1,
            _ => 2,
        }
    }
}

/// CSS Fonts 4 §5.2. Width is matched before style and weight. At or below
/// normal, narrower faces come first. Above normal, wider faces do.
fn width_rank(want: f32, (lo, hi): (f32, f32)) -> (bool, u32) {
    let nearest = want.clamp(lo, hi);
    let other_side = if want <= 100.0 { nearest > want } else { nearest < want };
    (other_side, (nearest - want).abs().to_bits())
}

fn face_width_range(text: &str) -> (f32, f32) {
    let tokens = tokenize(text);
    let mut widths = components(&tokens).filter_map(|part| {
        if let [Token::Ident(word)] = part {
            crate::fonts_props::width_percentage(word)?.strip_suffix('%')?.parse().ok()
        } else {
            parse_face_percentage(part).map(|ratio| ratio * 100.0)
        }
    });
    let a = widths.next().unwrap_or(100.0);
    let b = widths.next().unwrap_or(a);
    (a.min(b), a.max(b))
}

impl crate::RuleSet {
    pub(crate) fn add_font_face(&mut self, rule: &FontFaceRule) {
        let Some(face) = parse_font_face_rule(rule) else { return };
        // The first available font must cover SPACE.
        if !face.unicode_ranges.iter().any(|r| r.start <= 0x20 && 0x20 <= r.end) { return; }
        let ahem = face.srcs.iter().any(|src| match src {
            FontSrc::Url { url, .. } => url.split(['?', '#']).next().and_then(|path| path.rsplit('/').next())
                .is_some_and(|file| file.split('.').next().is_some_and(|name| name.eq_ignore_ascii_case("ahem"))),
            FontSrc::Local(local) => local.eq_ignore_ascii_case("ahem"),
        });
        self.metric_faces.entry(face.family.to_ascii_lowercase()).or_default().push(MetricFace {
            width: face_width_range(&face.width_text), weight: (face.weight_min, face.weight_max),
            style: FaceStyle::from_style(face.italic, &face.style_text), ahem, metrics: FontMetricOverrides::parse(rule),
        });
    }

    pub(crate) fn primary_font(&self, style: &crate::InheritedStyle) -> (bool, Option<&std::sync::Arc<FontMetricOverrides>>) {
        let families = &style.font_family;
        if self.metric_faces.is_empty() && !families.iter().any(|f| f.eq_ignore_ascii_case("ahem")) {
            return (false, None);
        }
        const KNOWN: &[&str] = &[
            "serif", "sans-serif", "monospace", "cursive", "fantasy", "system-ui",
            "ui-serif", "ui-sans-serif", "ui-monospace", "ui-rounded",
            "arial", "helvetica", "helvetica neue", "times", "times new roman",
            "courier", "courier new", "georgia", "verdana", "tahoma", "trebuchet ms",
            "dejavu sans", "dejavu serif", "dejavu sans mono", "liberation sans",
            "liberation serif", "liberation mono", "noto sans", "roboto",
        ];
        for family in families.iter() {
            if let Some(faces) = self.metric_faces.get(crate::values::lowercase(family).as_ref()) {
                // Later rules win ties.
                let width = style.ext.as_ref().and_then(|e| e.extra(crate::PropId::FontWidth))
                    .and_then(|s| s.strip_suffix('%')?.parse().ok()).unwrap_or(100.0);
                let requested = FaceStyle::from_style(style.font_italic,
                    style.ext.as_ref().and_then(|e| e.extra(crate::PropId::FontStyle)).unwrap_or_default());
                let rank = |f: &&MetricFace| (width_rank(width, f.width), requested.rank(f.style),
                    font_weight_rank(style.font_weight, f.weight));
                if let Some(face) = faces.iter().rev().min_by_key(rank) {
                    return (face.ahem, face.metrics.as_ref());
                }
            }
            if family.eq_ignore_ascii_case("ahem") { return (true, None); }
            if KNOWN.iter().any(|name| family.eq_ignore_ascii_case(name)) { break; }
        }
        (false, None)
    }
}

/// Separates a tree-scoped font family from the key of the tree that declares it.
const FAMILY_SCOPE: char = '\u{1}';

/// The stored form of a family written as a string. One that spells a generic keyword is a
/// name, not the keyword (CSS Fonts 4 §3.1): it carries the empty scope so no lookup reads it
/// as the generic.
pub(crate) fn quoted_family(name: &str) -> std::sync::Arc<str> {
    if !crate::fonts_props::is_generic(name) { return name.into() }
    format!("{name}{FAMILY_SCOPE}").into()
}

/// The family name as authored, without the scope [`scope_font_families`] adds.
pub fn unscoped_font_family(family: &str) -> &str {
    family.split(FAMILY_SCOPE).next().unwrap_or(family)
}

/// Makes the families `sheet` declares with `@font-face` private to its tree (CSS Scoping
/// §3.5): the rules and every `font-family` and `font` value naming one of them take the
/// family's name in scope `key`. Returns whether the sheet declares any.
pub fn scope_font_families(sheets: &mut [crate::Stylesheet], key: u64) -> bool {
    let mut families = Vec::new();
    for sheet in sheets.iter() {
        collect_families(&sheet.rules, &mut families);
    }
    if families.is_empty() { return false; }
    for sheet in sheets {
        scope_rules(&mut sheet.rules, &families, key);
    }
    true
}

fn collect_families(rules: &[CssRule], out: &mut Vec<String>) {
    for rule in rules {
        match rule {
            CssRule::FontFace(face) => if let Some(face) = parse_font_face_rule(face) { out.push(face.family); },
            CssRule::Media(r) => collect_families(&r.rules, out),
            CssRule::Supports(r) => collect_families(&r.rules, out),
            CssRule::Container(r) => collect_families(&r.rules, out),
            CssRule::LayerBlock(r) => collect_families(&r.rules, out),
            CssRule::Scope(r) => collect_families(&r.rules, out),
            _ => {}
        }
    }
}

fn scope_rules(rules: &mut [CssRule], families: &[String], key: u64) {
    for rule in rules {
        match rule {
            CssRule::Style(r) => for d in &mut r.declarations {
                if d.name == "font-family" || d.name == "font" {
                    scope_value(&mut d.value, families, key, d.name == "font");
                }
            },
            CssRule::FontFace(r) => for d in &mut r.declarations {
                if d.name == "font-family" { scope_value(&mut d.value, families, key, false); }
            },
            _ => if let Some(inner) = rule.children_mut() { scope_rules(inner, families, key); },
        }
    }
}

/// Renames the items of a comma-separated family list; `shorthand` lets the first item carry
/// the `font` shorthand's other words ahead of its family.
fn scope_value(value: &mut Vec<Token>, families: &[String], key: u64, shorthand: bool) {
    let mut out = Vec::with_capacity(value.len());
    for (i, item) in value.split(|t| *t == Token::Comma).enumerate() {
        if i > 0 { out.push(Token::Comma); }
        // The name is the whole item, except ahead of `font`'s first family, where it is the
        // string, or a tail of the identifiers, that ends the item.
        let end = item.iter().rposition(|t| *t != Token::Whitespace).map_or(0, |p| p + 1);
        let candidates = if shorthand && i == 0 {
            let start = match item[..end].last() {
                Some(Token::String(_)) => end - 1,
                _ => item[..end].iter().rposition(|t| !matches!(t, Token::Ident(_) | Token::Whitespace)).map_or(0, |p| p + 1),
            };
            start..end
        } else {
            let first = item[..end].iter().position(|t| *t != Token::Whitespace).unwrap_or(end);
            first..end.min(first + 1)
        };
        let found = candidates.filter(|&from| item[from] != Token::Whitespace).find_map(|from| {
            let n = name(&item[from..end])?;
            families.iter().any(|f| f.eq_ignore_ascii_case(&n)).then_some((from, n))
        });
        match found {
            Some((from, n)) => {
                out.extend_from_slice(&item[..from]);
                out.push(Token::String(format_args!("{n}{FAMILY_SCOPE}{key}").into()));
                out.extend_from_slice(&item[end..]);
            }
            None => out.extend_from_slice(item),
        }
    }
    *value = out;
}

fn name(tokens: &[Token]) -> Option<String> {
    match trim(tokens) {
        [Token::String(s)] if !s.is_empty() => Some(quoted_family(s).to_string()),
        t if t.iter().all(|v| matches!(v, Token::Ident(_) | Token::Whitespace)) => parse_font_family(t)?.last().map(|f| f.to_string()),
        _ => None,
    }
}

/// The `tech()` keywords a `src` source may require (CSS Fonts 4 §11.1).
const FONT_TECH: [&str; 9] = ["features-opentype", "features-aat", "color-colrv0", "color-colrv1", "color-sbix",
    "color-cbdt", "variations", "variations-avarv2", "palettes"];

pub fn font_format_supported(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    matches!(lower.strip_suffix("-variations").unwrap_or(&lower), "woff" | "woff2" | "truetype" | "opentype" | "collection")
}

pub fn parse_font_family_name(input: &str) -> Option<String> {
    name(&tokenize(input))
}

fn function_args<'a>(tokens: &'a [Token], expected: &str) -> Option<&'a [Token]> {
    match tokens {
        [Token::Function(f), args @ .., Token::RightParen] if f.eq_ignore_ascii_case(expected) => Some(args),
        _ => None,
    }
}

/// One `src` entry with the request a `url()`/`src()` source carries (CSS Values 5 §4.5.4
/// modifiers: `crossorigin()`, `integrity()`, `referrerpolicy()`); `None` for `local()`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FontSrcRequest {
    pub src: FontSrc,
    pub request: Option<UrlRequestSpec>,
}

pub fn parse_font_src_list(tokens: &[Token]) -> Vec<FontSrc> {
    parse_font_src_requests(tokens).into_iter().map(|entry| entry.src).collect()
}

/// CSSOM quotes URL and local font names. Leave the other components,
/// including URL request modifiers, in their original order.
pub(crate) fn descriptor_text(tokens: &[Token]) -> String {
    use crate::tokenizer::{block_end, push_string, serialize, serialize_into};
    let mut css = String::new();
    let (mut start, mut i) = (0, 0);
    while i < tokens.len() {
        let end = block_end(tokens, i);
        match &tokens[i] {
            Token::Url(url) => {
                serialize_into(&mut css, &tokens[start..i]);
                css.push_str("url(");
                push_string(&mut css, url);
                css.push(')');
                start = i + 1;
            }
            Token::Function(f) if f.eq_ignore_ascii_case("local") && end < tokens.len() => {
                let args = trim(&tokens[i + 1..end]);
                if matches!(args.first(), Some(Token::Ident(_))) {
                    if let Some(local) = name(args) {
                        serialize_into(&mut css, &tokens[start..i]);
                        css.push_str("local(");
                        push_string(&mut css, &local);
                        css.push(')');
                        start = end + 1;
                    }
                }
            }
            _ => {}
        }
        i = end + 1;
    }
    if start == 0 { return serialize(tokens); }
    serialize_into(&mut css, &tokens[start..]);
    css
}

/// CSS Fonts 4 §4.3: each source in a `src` list recovers independently.
/// Canonicalize technology keywords without changing URL or local name case.
pub(crate) fn source_value(value: &[Token]) -> Option<Vec<Token>> {
    let mut out = Vec::with_capacity(value.len());
    for source in comma_items(value) {
        let source = trim(source);
        if source.is_empty() || !crate::values::valid_declaration_value(source, false) { continue; }
        if !out.is_empty() { out.extend([Token::Comma, Token::Whitespace]); }
        let mut tech = false;
        for token in source {
            let mut token = token.clone();
            match &mut token {
                Token::Function(name) => tech = name.eq_ignore_ascii_case("tech"),
                Token::Ident(name) if tech => *name = crate::values::lowercase(name).into(),
                Token::RightParen => tech = false,
                _ => {}
            }
            out.push(token);
        }
    }
    (!out.is_empty()).then_some(out)
}

pub fn parse_font_src_requests(tokens: &[Token]) -> Vec<FontSrcRequest> {
    comma_items(tokens)
        .filter_map(|src| {
            let parts = split_components(src);
            let (first, rest) = parts.split_first()?;
            if let [Token::Function(f), args @ .., Token::RightParen] = *first {
                if f.eq_ignore_ascii_case("local") && rest.is_empty() {
                    return name(args).map(|local| FontSrcRequest { src: FontSrc::Local(local), request: None });
                }
            }
            let request = crate::url_mod::parse_url_request(first)?;
            let (format, rest) = if let Some(args) = rest.first().and_then(|part| function_args(part, "format")) {
                let format = name(args)?;
                if !font_format_supported(&format) { return None; }
                (Some(format.to_ascii_lowercase()), &rest[1..])
            } else {
                (None, rest)
            };
            if !rest.is_empty() {
                let [tech] = rest else { return None };
                let args = function_args(tech, "tech")?;
                for entry in comma_items(args) {
                    let [Token::Ident(s)] = trim(entry) else { return None };
                    if !FONT_TECH.iter().any(|t| s.eq_ignore_ascii_case(t)) { return None; }
                }
            }
            let src = FontSrc::Url { url: request.url.clone(), format };
            Some(FontSrcRequest { src, request: Some(request) })
        })
        .collect()
}

fn weight(t: &Token) -> Option<u16> {
    match t {
        Token::Ident(s) if s.eq_ignore_ascii_case("normal") => Some(400),
        Token::Ident(s) if s.eq_ignore_ascii_case("bold") => Some(700),
        Token::Number { value, .. } if (1.0..=1000.0).contains(value) => Some(value.round() as u16),
        _ => None,
    }
}

fn is_auto(parts: &[&[Token]]) -> bool {
    matches!(parts, [[Token::Ident(s)]] if s.eq_ignore_ascii_case("auto"))
}

/// The `font-weight` descriptor, `auto | <font-weight-absolute>{1,2}` (CSS Fonts 4 §4.4):
/// the range it covers, a reversed one swapped, and its canonical text. A math function
/// outside `[1, 1000]` leaves the face matching as `normal`.
pub fn parse_face_weight(tokens: &[Token]) -> Option<((u16, u16), String)> {
    let parts = split_components(tokens);
    if is_auto(&parts) {
        return Some(((400, 400), "auto".into()));
    }
    if parts.is_empty() || parts.len() > 2 {
        return None;
    }
    let (mut values, mut text, mut usable) = (Vec::new(), Vec::new(), true);
    for part in parts {
        match part {
            [Token::Function(_), ..] => {
                let v = crate::calc::parse_number(part, &LengthCtx::default())?;
                usable &= (1.0..=1000.0).contains(&v);
                values.push(v.round() as u16);
                text.push(crate::calc_serialize::serialize_math_fn(part)?);
            }
            [t] => {
                values.push(weight(t)?);
                text.push(match t {
                    Token::Number { value, .. } => crate::cssom_serialize::num(*value),
                    Token::Ident(s) => s.to_ascii_lowercase(),
                    _ => return None,
                });
            }
            _ => return None,
        }
    }
    let (a, b) = (values[0], *values.last()?);
    let range = if usable { (a.min(b), a.max(b)) } else { (400, 400) };
    // Compare canonical bounds, not the rounded weights used for matching.
    text.dedup();
    Some((range, text.join(" ")))
}

/// The `font-style` descriptor, `auto | normal | italic | oblique <angle [-90deg, 90deg]>{0,2}`:
/// whether the face is slanted, and its canonical text. A range may be given in either order.
pub fn parse_face_style(tokens: &[Token]) -> Option<(bool, String)> {
    let parts = split_components(tokens);
    let (first, angles) = parts.split_first()?;
    let [Token::Ident(word)] = *first else { return None };
    let word = word.to_ascii_lowercase();
    if word != "oblique" {
        return (angles.is_empty() && matches!(word.as_str(), "auto" | "normal" | "italic"))
            .then(|| (word == "italic", word));
    }
    if angles.len() > 2 {
        return None;
    }
    let (mut slanted, mut text) = (angles.is_empty(), vec![word]);
    for &angle in angles {
        let degrees = parse_angle(angle)?;
        slanted |= degrees != 0.0;
        text.push(match angle {
            [Token::Dimension { value, unit, .. }] if (-90.0..=90.0).contains(&degrees) => {
                format!("{}{}", crate::cssom_serialize::num(*value), unit.to_ascii_lowercase())
            }
            [Token::Function(_), ..] => crate::calc_serialize::serialize_math_fn(angle)?,
            _ => return None,
        });
    }
    text.dedup();
    if !slanted && text.len() == 2 {
        return Some((false, "normal".into()));
    }
    Some((slanted, text.join(" ")))
}

/// The `font-width` (`font-stretch`) descriptor, `auto | <'font-width'>{1,2}`: its canonical text.
pub fn parse_face_width(tokens: &[Token]) -> Option<String> {
    let parts = split_components(tokens);
    if is_auto(&parts) {
        return Some("auto".into());
    }
    if parts.is_empty() || parts.len() > 2 {
        return None;
    }
    let text = parts.into_iter().map(|part| match part {
        [Token::Ident(s)] => {
            let s = s.to_ascii_lowercase();
            crate::fonts_props::width_percentage(&s).map(|_| s)
        }
        [Token::Percentage(p)] if *p >= 0.0 => Some(format!("{}%", crate::cssom_serialize::num(*p))),
        [Token::Function(_), ..] => match crate::calc::parse_calc(part, &LengthCtx::default())? {
            crate::calc::CalcVal::Lin { unit: crate::calc::CalcUnit::Percent, .. }
            | crate::calc::CalcVal::Node(_, crate::calc::CalcUnit::Percent, _) => {
                crate::calc_serialize::serialize_math_fn(part)
            }
            _ => None,
        },
        _ => None,
    });
    let mut text = text.collect::<Option<Vec<_>>>()?;
    text.dedup();
    Some(text.join(" "))
}

pub fn parse_unicode_range(tokens: &[Token]) -> Option<Vec<UnicodeRange>> {
    comma_items(tokens)
        .map(|t| match trim(t) {
            [Token::UnicodeRange(start, end)] if start <= end && *end <= 0x10ffff => {
                Some(UnicodeRange { start: *start, end: *end })
            }
            _ => None,
        })
        .collect()
}

pub fn parse_unicode_range_str(input: &str) -> Option<Vec<UnicodeRange>> {
    let tokens = tokenize(&format!("unicode-range:{input}"));
    parse_unicode_range(&tokens[tokens.iter().position(|t| t == &Token::Colon)? + 1..])
}

pub fn parse_font_face_rule(rule: &FontFaceRule) -> Option<ParsedFontFace> {
    let mut face = ParsedFontFace {
        family: String::new(),
        srcs: vec![],
        weight_min: 400,
        weight_max: 400,
        italic: false,
        display: FontDisplay::Auto,
        unicode_ranges: vec![UnicodeRange { start: 0, end: 0x10ffff }],
        weight_text: "normal".into(),
        style_text: "normal".into(),
        width_text: "normal".into(),
    };
    for d in &rule.declarations {
        let t = &d.value;
        match d.name.as_str() {
            "font-family" => {
                // A generic keyword names no family a rule can declare.
                let generic = matches!(trim(t), [Token::Ident(w)] if crate::fonts_props::is_generic(w));
                if let Some(s) = name(t).filter(|_| !generic) {
                    face.family = s;
                }
            }
            "src" => {
                let src = parse_font_src_list(t);
                if !src.is_empty() {
                    face.srcs = src;
                }
            }
            "font-weight" => {
                if let Some(((min, max), text)) = parse_face_weight(t) {
                    (face.weight_min, face.weight_max, face.weight_text) = (min, max, text);
                }
            }
            "font-style" => {
                if let Some((italic, text)) = parse_face_style(t) {
                    (face.italic, face.style_text) = (italic, text);
                }
            }
            "font-width" | "font-stretch" => {
                if let Some(text) = parse_face_width(t) {
                    face.width_text = text;
                }
            }
            "font-display" => {
                if let Some(v) = name(t).and_then(|s| FontDisplay::parse(&s)) {
                    face.display = v;
                }
            }
            "unicode-range" => {
                if let Some(r) = parse_unicode_range(t) {
                    face.unicode_ranges = r;
                }
            }
            _ => {}
        }
    }
    (!face.family.is_empty() && !face.srcs.is_empty()).then_some(face)
}

pub fn parse_css_font_shorthand(input: &str) -> Option<ParsedCssFont> {
    let tokens = tokenize(input);
    let mut t = trim(&tokens);
    let mut style = None;
    let mut w = None;
    let size = loop {
        let (first, rest) = t.split_first()?;
        t = trim(rest);
        match first {
            Token::Dimension { value, unit, .. } => break unit_to_px(*value, unit, &LengthCtx::default())?,
            Token::Percentage(p) => break 16.0 * p / 100.0,
            Token::Number { value: 0.0, .. } => break 0.0,
            Token::Ident(s) if s.eq_ignore_ascii_case("normal") => continue,
            Token::Ident(s) if style.is_none() && (s.eq_ignore_ascii_case("italic") || s.eq_ignore_ascii_case("oblique")) => {
                style = Some(true)
            }
            _ if w.is_none() => w = Some(weight(first)?),
            _ => return None,
        }
    };
    if !size.is_finite() || size < 0.0 {
        return None;
    }
    if let Some(rest) = t.strip_prefix(&[Token::Delim('/')]) {
        let (height, rest) = trim(rest).split_first()?;
        match height {
            Token::Ident(s) if s.eq_ignore_ascii_case("normal") => {}
            Token::Number { value, .. } | Token::Percentage(value) if *value >= 0.0 => {}
            Token::Dimension { value, unit, .. } if unit_to_px(*value, unit, &LengthCtx::default())? >= 0.0 => {}
            _ => return None,
        }
        t = trim(rest);
    }
    let families = parse_font_family(t)?.iter().map(|name| name.to_string()).collect();
    Some(ParsedCssFont { families, weight: w.unwrap_or(400), italic: style.unwrap_or(false), size_px: size })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unicode_range_tokenizer_preserves_u_plus_a_selector() {
        let css = "@font-face{unicode-range: U+00E0-00FF,U+1E00-1EFF,U+4??,U+26}u+a{}";
        let t = tokenize(css);
        assert!(t.windows(3).any(|s| s == tokenize("u+a")));
        assert_eq!(tokenize("u+a"), [Token::Ident("u".into()), Token::Delim('+'), Token::Ident("a".into())]);
        let ranges: Vec<_> =
            t.iter().filter_map(|v| if let Token::UnicodeRange(a, b) = v { Some((*a, *b)) } else { None }).collect();
        assert_eq!(ranges, [(224, 255), (0x1e00, 0x1eff), (0x400, 0x4ff), (38, 38)]);
        assert_eq!(crate::get_inline_property("unicode-range:u/**/+/**/a/**/?, u/**/+0/**/-1, U+1e3", "unicode-range"),
            "U+A0-AF, U+0-1, U+1E3");
        assert!(!crate::style::is_supported_property("unicode-range"));
        for s in ["U+", "u+/**/1", "u +a", "U+FFFF-FF", "U+110000", "U+4?1", "U+1234567"] {
            assert!(parse_unicode_range_str(s).is_none());
        }
    }
    #[test]
    fn font_face_descriptors_src_formats_weights_and_shorthand() {
        let sheet = crate::parse_stylesheet(
            r#"@font-face { font-family: My Font;
            src: local(My Font), url("a") format('woff2'), url(b) format(truetype), url(c) format(svg);
            font-weight: 100 900; font-style: oblique; font-display: swap; unicode-range: U+4??; }"#,
        );
        let crate::CssRule::FontFace(rule) = &sheet.rules[0] else { panic!() };
        let f = parse_font_face_rule(rule).unwrap();
        assert_eq!(
            (f.family.as_str(), f.weight_min, f.weight_max, f.italic, f.display),
            ("My Font", 100, 900, true, FontDisplay::Swap)
        );
        assert_eq!(f.srcs.len(), 3);
        assert_eq!(f.unicode_ranges, [UnicodeRange { start: 0x400, end: 0x4ff }]);
        let font = parse_css_font_shorthand("italic bold 18px 'My Font', sans-serif").unwrap();
        assert_eq!((font.italic, font.weight, font.size_px), (true, 700, 18.));
        assert_eq!(font.families, ["My Font", "sans-serif"]);
        assert_eq!(parse_css_font_shorthand(r#"1px """#).unwrap().families, [""]);
        let empty = parse_css_font_shorthand("12px '', serif").unwrap();
        assert_eq!(empty.families, ["", "serif"]);
        assert!(parse_css_font_shorthand("12px , serif").is_none());
        let sources = parse_font_src_list(&tokenize(r#"url(a) format("woff2-variations") tech(variations, features-opentype),
            url(b) tech(color-COLRv1), url(x) tech("variations"), url(c) tech(incremental), url(d) tech(variations) format(woff),
            url(e) tech(), url(f) tech(variations,)"#));
        assert_eq!(sources, [
            FontSrc::Url { url: "a".into(), format: Some("woff2-variations".into()) },
            FontSrc::Url { url: "b".into(), format: None },
        ]);
        for (value, expected) in [
            ("oblique -100grad .25turn", Some((true, "oblique -100grad 0.25turn"))),
            ("oblique 10deg 10deg", Some((true, "oblique 10deg"))), ("oblique 0deg 0deg", Some((false, "normal"))),
            ("oblique -0deg 0rad", Some((false, "oblique 0deg 0rad"))), ("oblique 14deg", Some((true, "oblique 14deg"))),
            ("oblique 0.1rad 0deg", Some((true, "oblique 0.1rad 0deg"))), ("oblique 0deg", Some((false, "normal"))),
            ("Italic", Some((true, "italic"))), ("oblique 91deg", None), ("oblique 1s", None), ("oblique 10", None),
            ("normal 10deg", None), ("italic 90deg", None),
        ] {
            let face = parse_face_style(&tokenize(value));
            assert_eq!(face.as_ref().map(|(i, t)| (*i, t.as_str())), expected, "{value}");
        }
        for (value, expected) in [
            ("BOLD", Some(((700, 700), "bold"))), ("500 400", Some(((400, 500), "500 400"))),
            ("500 500", Some(((500, 500), "500"))), ("100 100.1", Some(((100, 100), "100 100.1"))),
            ("100 101.5", Some(((100, 102), "100 101.5"))), ("auto", Some(((400, 400), "auto"))),
            ("calc(2000) calc(0)", Some(((400, 400), "calc(2000) calc(0)"))), ("0", None), ("100 1001", None),
            ("100 200 300", None), ("bolder", None),
        ] {
            let face = parse_face_weight(&tokenize(value));
            assert_eq!(face.as_ref().map(|(r, t)| (*r, t.as_str())), expected, "{value}");
        }
        for (value, expected) in [
            ("Ultra-Condensed 200%", Some("ultra-condensed 200%")), ("200% 50%", Some("200% 50%")),
            ("100% 100%", Some("100%")),
            ("calc(0% - 10%)", Some("calc(-10%)")), ("-1%", None), ("0.1", None), ("50% 0", None),
        ] {
            assert_eq!(parse_face_width(&tokenize(value)).as_deref(), expected, "{value}");
        }
        assert_eq!(parse_font_family_name("'Quoted Family'").as_deref(), Some("Quoted Family"));
        assert_eq!(parse_font_family_name("My   Font").as_deref(), Some("My Font"));
        assert!(parse_font_family_name("a,b").is_none());
    }
    #[test]
    fn source_list_recovers_after_bad_urls_and_serializes_technology_keywords() {
        let decls = crate::parse_inline_style("src: url(bad URL), local(MyFont), url(Face) tech(color-COLRv1, Variations)");
        assert_eq!(decls[0].declaration_value_text(), "local(MyFont), url(Face) tech(color-colrv1, variations)");
        assert_eq!(parse_font_src_list(&decls[0].value).len(), 2);
        assert!(crate::parse_inline_style("src: url(bad URL)").is_empty());
        assert!(crate::parse_inline_style("background-image: url(bad URL), url(Face)").is_empty());
    }

    #[test]
    fn font_src_requests_keep_url_modifiers() {
        let srcs = parse_font_src_requests(&tokenize(
            r#"local(A), url("f.ttf" cross-origin(use-credentials) integrity("sha384-x")) format(truetype), url(g), url("h" foo(x))"#,
        ));
        assert_eq!(srcs.len(), 3, "the source with an unknown modifier is dropped");
        assert_eq!(srcs[0], FontSrcRequest { src: FontSrc::Local("A".into()), request: None });
        assert_eq!(srcs[1].src, FontSrc::Url { url: "f.ttf".into(), format: Some("truetype".into()) });
        let request = srcs[1].request.as_ref().expect("url sources carry their request");
        assert_eq!(request.modifiers_css(), r#"cross-origin(use-credentials) integrity("sha384-x")"#);
        assert!(srcs[2].request.as_ref().is_some_and(|r| r.url == "g" && !r.has_modifiers()));
        let list: Vec<FontSrc> = srcs.into_iter().map(|e| e.src).collect();
        assert_eq!(parse_font_src_list(&tokenize(r#"local(A), url("f.ttf" cross-origin(use-credentials) integrity("sha384-x")) format(truetype), url(g)"#)), list);
    }
}
