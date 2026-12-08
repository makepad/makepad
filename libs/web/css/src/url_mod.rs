//! CSS Values 5 §4.5.4 request URL modifiers: `url("a.png" cross-origin(anonymous)
//! integrity("sha384-...") referrer-policy(no-referrer))`, and the same after `src(`.
//! Only a quoted URL takes modifiers; an unquoted `url(...)` token takes none.
#![forbid(unsafe_code)]

use crate::shorthand::trim;
use crate::tokenizer::{serialize, Token};
use crate::values::{comp_function, comp_ident, split_components};

/// The `cross-origin()` modifier: the request's credentials mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UrlCrossOrigin {
    Anonymous,
    UseCredentials,
}

impl UrlCrossOrigin {
    pub fn css(self) -> &'static str {
        match self {
            UrlCrossOrigin::Anonymous => "anonymous",
            UrlCrossOrigin::UseCredentials => "use-credentials",
        }
    }
}

/// The referrer policies `referrer-policy()` accepts (Referrer Policy §3).
const REFERRER_POLICIES: &[&str] = &[
    "no-referrer", "no-referrer-when-downgrade", "same-origin", "origin", "strict-origin",
    "origin-when-cross-origin", "strict-origin-when-cross-origin", "unsafe-url",
];

/// A `<url>` with its request modifiers. `url` is empty when only the modifiers were parsed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UrlRequestSpec {
    pub url: String,
    pub cross_origin: Option<UrlCrossOrigin>,
    pub referrer_policy: Option<String>,
    pub integrity: Option<String>,
}

impl UrlRequestSpec {
    pub fn has_modifiers(&self) -> bool {
        self.cross_origin.is_some() || self.referrer_policy.is_some() || self.integrity.is_some()
    }

    /// The modifiers in canonical order (cross-origin, integrity, referrer-policy),
    /// space-separated; empty when there are none.
    pub fn modifiers_css(&self) -> String {
        let mut out = Vec::new();
        if let Some(c) = self.cross_origin {
            out.push(format!("cross-origin({})", c.css()));
        }
        if let Some(i) = &self.integrity {
            out.push(format!("integrity({})", serialize(&[Token::String(i.clone())])));
        }
        if let Some(r) = &self.referrer_policy {
            out.push(format!("referrer-policy({r})"));
        }
        out.join(" ")
    }

    /// `url("<url>" <modifiers>)`, or the same with `func` (`url` or `src`) as the name.
    pub fn css_as(&self, func: &str) -> String {
        let url = serialize(&[Token::String(self.url.clone())]);
        let modifiers = self.modifiers_css();
        if modifiers.is_empty() { format!("{func}({url})") } else { format!("{func}({url} {modifiers})") }
    }

    pub fn css(&self) -> String {
        self.css_as("url")
    }
}

/// One `<url>` component: an unquoted `url(...)` token, or `url(<string> <url-modifier>*)` /
/// `src(<string> <url-modifier>*)`. A repeated or unknown modifier makes it invalid.
pub fn parse_url_request(tokens: &[Token]) -> Option<UrlRequestSpec> {
    let tokens = trim(tokens);
    if let [Token::Url(url)] = tokens {
        return Some(UrlRequestSpec { url: url.clone(), ..Default::default() });
    }
    let (name, args) = comp_function(tokens)?;
    if !(name.eq_ignore_ascii_case("url") || name.eq_ignore_ascii_case("src")) {
        return None;
    }
    let [Token::String(url), rest @ ..] = trim(args) else { return None };
    let mut spec = parse_url_modifiers(rest)?;
    spec.url = url.clone();
    Some(spec)
}

/// The `<request-url-modifier>*` list after a URL string. Each modifier takes exactly one
/// argument and appears at most once.
pub fn parse_url_modifiers(tokens: &[Token]) -> Option<UrlRequestSpec> {
    let mut spec = UrlRequestSpec::default();
    for c in split_components(tokens) {
        let (name, args) = comp_function(c)?;
        let args = split_components(args);
        let [arg] = args.as_slice() else { return None };
        match name.to_ascii_lowercase().as_str() {
            "cross-origin" if spec.cross_origin.is_none() => {
                spec.cross_origin = Some(match comp_ident(arg)?.to_ascii_lowercase().as_str() {
                    "anonymous" => UrlCrossOrigin::Anonymous,
                    "use-credentials" => UrlCrossOrigin::UseCredentials,
                    _ => return None,
                });
            }
            "integrity" if spec.integrity.is_none() => {
                let [Token::String(hash)] = arg else { return None };
                spec.integrity = Some(hash.clone());
            }
            "referrer-policy" if spec.referrer_policy.is_none() => {
                let policy = comp_ident(arg)?.to_ascii_lowercase();
                REFERRER_POLICIES.contains(&policy.as_str()).then_some(())?;
                spec.referrer_policy = Some(policy);
            }
            _ => return None,
        }
    }
    Some(spec)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ua::tests::{read, El};
    use crate::{get_inline_property, parse_inline_style, parse_stylesheet, tokenize, CssRule, StyleEngine};

    #[test]
    fn url_request_modifiers_cross_origin_referrer_integrity_roundtrip() {
        let spec = parse_url_request(&tokenize(
            r#"url("a.png" Referrer-Policy(No-Referrer) integrity("sha384-x") cross-origin(use-credentials))"#,
        ))
        .unwrap();
        assert_eq!(spec, UrlRequestSpec {
            url: "a.png".into(),
            cross_origin: Some(UrlCrossOrigin::UseCredentials),
            referrer_policy: Some("no-referrer".into()),
            integrity: Some("sha384-x".into()),
        });
        let canonical = r#"url("a.png" cross-origin(use-credentials) integrity("sha384-x") referrer-policy(no-referrer))"#;
        assert_eq!(spec.css(), canonical, "canonical modifier order");
        assert_eq!(parse_url_request(&tokenize("url(a.png)")).map(|s| s.css()).as_deref(), Some(r#"url("a.png")"#));
        assert_eq!(parse_url_request(&tokenize(r#"src("b" integrity(""))"#)).map(|s| s.css_as("src")).as_deref(), Some(r#"src("b" integrity(""))"#));
        for bad in [
            r#"url("a" cross-origin())"#, r#"url("a" cross-origin(anonymous,))"#, r#"url("a" cross-origin(anonymous foo))"#,
            r#"url("a" cross-origin(anonymous) cross-origin(use-credentials))"#, r#"url("a" integrity(x))"#,
            r#"url("a" referrer-policy(no-referrer same-origin))"#, r#"url("a" referrer-policy(sometimes))"#,
            r#"url("a" crossorigin(anonymous))"#, r#"url(cross-origin(anonymous) "a")"#, "url(a cross-origin(anonymous))",
        ] {
            assert_eq!(parse_url_request(&tokenize(bad)), None, "{bad} is invalid");
        }
        // Specified and computed `background-image` keep the modifiers in canonical order.
        let written = r#"url("a.png" referrer-policy(no-referrer) cross-origin(anonymous))"#;
        let canonical = r#"url("a.png" cross-origin(anonymous) referrer-policy(no-referrer))"#;
        let decl = format!("background-image: {written}");
        assert_eq!(get_inline_property(&decl, "background-image"), canonical, "specified value");
        let s = StyleEngine::new().compute_style(El("div"), None, &parse_inline_style(&decl), Default::default());
        assert_eq!(read(&s, "background-image"), canonical, "computed value");
        assert_eq!(get_inline_property(r#"background-image: url("a" integrity("x") integrity("x"))"#, "background-image"), "");
        // `@import` keeps them on its rule; a repeated one drops the rule.
        let sheet = parse_stylesheet(r#"@import url("s.css" referrer-policy(origin) cross-origin(anonymous)) screen;"#);
        let Some(CssRule::Import(import)) = sheet.rules.first() else { panic!("an @import rule") };
        assert_eq!((import.url.as_str(), import.request.as_ref().map(|r| r.modifiers_css())),
            ("s.css", Some("cross-origin(anonymous) referrer-policy(origin)".to_owned())));
        assert!(parse_stylesheet(r#"@import url("s.css" cross-origin(anonymous) cross-origin(anonymous));"#).rules.is_empty());
        // `@font-face` sources load with modifiers and skip a source with a bad one.
        let srcs = crate::parse_font_src_list(&tokenize(r#"url("f.ttf" cross-origin(anonymous)) format("truetype"), url("g" foo(bar))"#));
        assert_eq!(srcs, [crate::FontSrc::Url { url: "f.ttf".into(), format: Some("truetype".into()) }]);
    }
}
