//! Downloadable font descriptors and the font selection syntax shared with FontFaceSet.
#![forbid(unsafe_code)]
use crate::shorthand::{parse_font_family, trim};
use crate::values::{parse_angle, split_commas, split_components, unit_to_px, LengthCtx};
use crate::url_mod::UrlRequestSpec;
use crate::{tokenize, FontFaceRule, Token};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FontSrc {
    Url { url: String, format: Option<String> },
    Local(String),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UnicodeRange {
    pub start: u32,
    pub end: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedFontFace {
    pub family: String,
    pub srcs: Vec<FontSrc>,
    pub weight_min: u16,
    pub weight_max: u16,
    pub italic: bool,
    pub display: FontDisplay,
    pub unicode_ranges: Vec<UnicodeRange>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ParsedCssFont {
    pub families: Vec<String>,
    pub weight: u16,
    pub italic: bool,
    pub size_px: f32,
}

/// The descriptors needed to select Ahem metrics, including later sources at equal weight.
#[derive(Clone)]
pub(crate) struct AhemFaceSpec {
    family: String,
    min: u16,
    max: u16,
    order: usize,
}

impl crate::RuleSet {
    pub(crate) fn add_font_face(&mut self, rule: &FontFaceRule, order: usize) {
        let Some(face) = parse_font_face_rule(rule) else { return };
        let ahem = face.srcs.iter().any(|src| match src {
            FontSrc::Url { url, .. } => url.as_bytes().windows(4).any(|s| s.eq_ignore_ascii_case(b"ahem")),
            FontSrc::Local(local) => local.eq_ignore_ascii_case("ahem"),
        });
        let faces = if ahem { &mut self.ahem_font_faces } else { &mut self.other_font_faces };
        faces.push(AhemFaceSpec { family: face.family, min: face.weight_min, max: face.weight_max, order });
    }

    pub(crate) fn is_ahem_family(&self, families: &[String], weight: u16) -> bool {
        if self.ahem_font_faces.is_empty() && !families.iter().any(|f| f.eq_ignore_ascii_case("ahem")) {
            return false;
        }
        const KNOWN: &[&str] = &[
            "serif", "sans-serif", "monospace", "cursive", "fantasy", "system-ui",
            "ui-serif", "ui-sans-serif", "ui-monospace", "ui-rounded",
            "arial", "helvetica", "helvetica neue", "times", "times new roman",
            "courier", "courier new", "georgia", "verdana", "tahoma", "trebuchet ms",
            "dejavu sans", "dejavu serif", "dejavu sans mono", "liberation sans",
            "liberation serif", "liberation mono", "noto sans", "roboto",
        ];
        for family in families {
            if family.eq_ignore_ascii_case("ahem") { return true; }
            let candidates = self.ahem_font_faces.iter().map(|f| (f, true))
                .chain(self.other_font_faces.iter().map(|f| (f, false)));
            if let Some((_, ahem)) = candidates.filter(|(f, _)| family.eq_ignore_ascii_case(&f.family))
                .min_by_key(|(f, _)| (weight.abs_diff(weight.clamp(f.min, f.max)), std::cmp::Reverse(f.order)))
            {
                return ahem;
            }
            if KNOWN.iter().any(|name| family.eq_ignore_ascii_case(name)) { return false; }
        }
        false
    }
}

fn name(tokens: &[Token]) -> Option<String> {
    match trim(tokens) {
        [Token::String(s)] if !s.is_empty() => Some(s.clone()),
        t if t.iter().all(|v| matches!(v, Token::Ident(_) | Token::Whitespace)) => parse_font_family(t)?.pop(),
        _ => None,
    }
}

pub fn font_format_supported(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    matches!(lower.strip_suffix("-variations").unwrap_or(&lower), "woff" | "woff2" | "truetype" | "opentype")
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

pub fn parse_font_src_requests(tokens: &[Token]) -> Vec<FontSrcRequest> {
    split_commas(tokens)
        .into_iter()
        .filter_map(|src| {
            let parts = split_components(src);
            let (first, rest) = parts.split_first()?;
            let request = match *first {
                [Token::Url(s)] => UrlRequestSpec { url: s.clone(), ..Default::default() },
                [Token::Function(f), args @ .., Token::RightParen]
                    if f.eq_ignore_ascii_case("local") && rest.is_empty() =>
                {
                    return name(args).map(|local| FontSrcRequest { src: FontSrc::Local(local), request: None })
                }
                // A quoted URL may carry request modifiers (CSS Values 5 §4.5.4).
                [Token::Function(f), ..] if f.eq_ignore_ascii_case("url") || f.eq_ignore_ascii_case("src") => {
                    crate::url_mod::parse_url_request(first)?
                }
                _ => return None,
            };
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
                for entry in split_commas(args) {
                    let [Token::Ident(s) | Token::String(s)] = trim(entry) else { return None };
                    if !matches!(s.to_ascii_lowercase().as_str(), "variations" | "features-opentype") { return None; }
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

pub fn parse_font_weight_range(tokens: &[Token]) -> Option<(u16, u16)> {
    match split_components(tokens).as_slice() {
        [[a]] => Some((weight(a)?, weight(a)?)),
        [[a], [b]] => {
            let (a, b) = (weight(a)?, weight(b)?);
            (a <= b).then_some((a, b))
        }
        _ => None,
    }
}

pub fn parse_font_style_italic(tokens: &[Token]) -> Option<bool> {
    fn oblique_angle(tokens: &[Token]) -> Option<f32> {
        if !matches!(tokens, [Token::Dimension { .. }]) { return None; }
        parse_angle(tokens).filter(|angle| (-90.0..=90.0).contains(angle))
    }
    match split_components(tokens).as_slice() {
        [[Token::Ident(s)]] if s.eq_ignore_ascii_case("normal") => Some(false),
        [[Token::Ident(s)]] if s.eq_ignore_ascii_case("italic") || s.eq_ignore_ascii_case("oblique") => Some(true),
        [[Token::Ident(s)], a] if s.eq_ignore_ascii_case("oblique") => Some(oblique_angle(a)? != 0.0),
        [[Token::Ident(s)], a, b] if s.eq_ignore_ascii_case("oblique") => {
            let (a, b) = (oblique_angle(a)?, oblique_angle(b)?);
            (a <= b).then_some(a != 0.0 || b != 0.0)
        }
        _ => None,
    }
}

pub fn parse_unicode_range(tokens: &[Token]) -> Option<Vec<UnicodeRange>> {
    split_commas(tokens)
        .into_iter()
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
    };
    for d in &rule.declarations {
        let t = &d.value;
        match d.name.as_str() {
            "font-family" => {
                if let Some(s) = name(t) {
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
                if let Some(pair) = parse_font_weight_range(t) {
                    (face.weight_min, face.weight_max) = pair;
                }
            }
            "font-style" => {
                if let Some(b) = parse_font_style_italic(t) {
                    face.italic = b;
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
            _ if style.is_none() && parse_font_style_italic(std::slice::from_ref(first)) == Some(true) => {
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
    let families = split_commas(t).into_iter().map(name).collect::<Option<_>>()?;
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
        for s in ["U+", "U+FFFF-FF", "U+110000", "U+4?1", "U+1234567"] {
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
        let sources = parse_font_src_list(&tokenize(r#"url(a) format("woff2-variations") tech(variations, features-opentype),
            url(b) tech("variations"), url(c) tech(incremental), url(d) tech(variations) format(woff),
            url(e) tech(), url(f) tech(variations,)"#));
        assert_eq!(sources, [
            FontSrc::Url { url: "a".into(), format: Some("woff2-variations".into()) },
            FontSrc::Url { url: "b".into(), format: None },
        ]);
        for (angles, expected) in [
            ("-100grad .25turn", Some(true)), ("-0deg 0rad", Some(false)), ("14deg", Some(true)),
            ("0.1rad 0deg", None), ("91deg", None), ("1s", None),
        ] {
            assert_eq!(parse_font_style_italic(&tokenize(&format!("oblique {angles}"))), expected, "{angles}");
        }
        assert_eq!(parse_font_family_name("'Quoted Family'").as_deref(), Some("Quoted Family"));
        assert_eq!(parse_font_family_name("My   Font").as_deref(), Some("My Font"));
        assert!(parse_font_family_name("a,b").is_none());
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
