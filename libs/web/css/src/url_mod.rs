//! CSS Values 5 §4.5.4 request URL modifiers: `url("a.png" cross-origin(anonymous)
//! integrity("sha384-...") referrer-policy(no-referrer))`, and the same after `src(`.
//! Only a quoted URL takes modifiers; an unquoted `url(...)` token takes none.
#![forbid(unsafe_code)]

use crate::props_ext::{one_of, same, Comps, Val};
use crate::shorthand::trim;
use crate::tokenizer::{quoted_function, quoted_string, serialize, serialize_into, Token};
use crate::values::{comp_function, comp_ident, components, split_components};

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
    /// Linked parameters in source order, including repeated names.
    pub parameters: Vec<String>,
}

impl UrlRequestSpec {
    pub fn has_modifiers(&self) -> bool {
        self.cross_origin.is_some() || self.referrer_policy.is_some() || self.integrity.is_some() || !self.parameters.is_empty()
    }

    /// The modifiers in canonical order (cross-origin, integrity, referrer-policy),
    /// space-separated; empty when there are none.
    pub fn modifiers_css(&self) -> String {
        let mut out = Vec::new();
        if let Some(c) = self.cross_origin {
            out.push(format!("cross-origin({})", c.css()));
        }
        if let Some(i) = &self.integrity {
            out.push(quoted_function("integrity", i));
        }
        if let Some(r) = &self.referrer_policy {
            out.push(format!("referrer-policy({r})"));
        }
        out.extend(self.parameters.iter().cloned());
        out.join(" ")
    }

    /// `url("<url>" <modifiers>)`, or the same with `func` (`url` or `src`) as the name.
    pub fn css_as(&self, func: &str) -> String {
        if !self.has_modifiers() { return quoted_function(func, &self.url); }
        let url = quoted_string(&self.url);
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
    let (url, mut request) = url_component(trim(tokens))?;
    request.url = url.to_owned();
    Some(request)
}

/// Image and shape parsers need only the URL, but still validate modifiers.
pub(crate) fn url_value(tokens: &[Token]) -> Option<&str> {
    url_component(tokens).map(|(url, _)| url)
}

pub(crate) fn plain_url_css(tokens: &[Token]) -> Option<String> {
    Some(quoted_function("url", url_value(tokens)?))
}

fn url_component(tokens: &[Token]) -> Option<(&str, UrlRequestSpec)> {
    if let [Token::Url(url)] = tokens {
        return Some((url, UrlRequestSpec::default()));
    }
    let (name, args) = comp_function(tokens)?;
    if !(name.eq_ignore_ascii_case("url") || name.eq_ignore_ascii_case("src")) {
        return None;
    }
    let [Token::String(url), rest @ ..] = trim(args) else { return None };
    Some((url, parse_url_modifiers(rest)?))
}

/// CSS Linked Parameters: a parameter binds a custom property or a color
/// keyword to a declaration value. Keep the token stream until substitution.
fn parameter(args: &[Token]) -> Option<String> {
    let (name, rest) = trim(args).split_first()?;
    let Token::Ident(name) = name else { return None };
    let colon = rest.iter().position(|t| *t == Token::Colon)?;
    let ty = trim(&rest[..colon]);
    let mut head = if name.starts_with("--") {
        crate::cssom::css_escape(name)
    } else if ty.is_empty() && (name.eq_ignore_ascii_case("color") || name.eq_ignore_ascii_case("accent-color")) {
        name.to_ascii_lowercase()
    } else {
        return None;
    };
    if !ty.is_empty() {
        let syntax = crate::function::parse_css_type(ty)?;
        let inner = comp_function(ty).map_or(ty, |(_, t)| trim(t));
        head.push(' ');
        if matches!(syntax, crate::registered::Syntax::Typed(ref items) if items.len() == 1) {
            serialize_into(&mut head, inner);
        } else {
            head.push_str("type(");
            serialize_into(&mut head, inner);
            head.push(')');
        }
    }
    let value = trim(&rest[colon + 1..]);
    crate::values::valid_declaration_value(value, false).then(|| format!("param({head}: {})", serialize(value)))
}

pub(crate) fn link_parameters(c: &Comps<'_>, _: &crate::LengthCtx) -> Option<Val> {
    if let Some(none) = one_of(c, &["none"]) {
        return same(none);
    }
    let mut params = Vec::new();
    for item in c.split(|part| matches!(*part, [Token::Comma])) {
        let [one] = item else { return None };
        let (name, args) = comp_function(one)?;
        if !name.eq_ignore_ascii_case("param") { return None; }
        params.push(parameter(args)?);
    }
    same(params.join(", "))
}

/// Request modifiers occur at most once. Linked parameters can repeat.
pub fn parse_url_modifiers(tokens: &[Token]) -> Option<UrlRequestSpec> {
    let mut spec = UrlRequestSpec::default();
    for c in components(tokens) {
        let (name, args) = comp_function(c)?;
        if name.eq_ignore_ascii_case("param") {
            spec.parameters.push(parameter(args)?);
            continue;
        }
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
                spec.integrity = Some(hash.to_string());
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
    fn linked_parameters_keep_types_order_and_substitution() {
        let value = |v: &str| get_inline_property(&format!("link-parameters:{v}"), "link-parameters");
        assert_eq!(value("PARAM(--C type(<color>): red), param(--C: )"), "param(--C <color>: red), param(--C: )");
        assert_eq!(value("param(COLOR: blue), param(--x type(<length> | <color>): 1em)"),
            "param(color: blue), param(--x type(<length> | <color>): 1em)");
        for v in ["param(--a)", "param(--a, red)", "param(--a: 2),", "param(b: 3)", "param(--a <bad>: 3)", "param(--a: !important)"] {
            assert_eq!(value(v), "", "{v}");
        }
        let engine = StyleEngine::new();
        let style = |decl: &str, parent| engine.compute_style(El("div"), parent, &parse_inline_style(decl), Default::default());
        let a = style("--a: lime; link-parameters: param(--color: var(--a))", None);
        assert_eq!(read(&a, "link-parameters"), "param(--color: lime)");
        assert_eq!(read(&style("", Some(&a)), "link-parameters"), "none");
        assert_eq!(read(&style("link-parameters: param(--b: var(--missing))", None), "link-parameters"), "none");
        let url = parse_url_request(&tokenize(r#"url("a" param(--c type(<color>): red) param(--d: 2))"#)).unwrap();
        assert_eq!(url.css(), r#"url("a" param(--c <color>: red) param(--d: 2))"#);
    }

    #[test]
    fn url_request_modifiers_cross_origin_referrer_integrity_roundtrip() {
        let quoted = tokenize(r#"src("a\"b\\c" integrity("one"))"#);
        assert_eq!(super::plain_url_css(&quoted).as_deref(), Some(r#"url("a\"b\\c")"#));
        assert_eq!(parse_url_request(&quoted).unwrap().css(), r#"url("a\"b\\c" integrity("one"))"#);
        assert!(super::url_value(&tokenize(r#"url("a" unknown())"#)).is_none());
        let spec = parse_url_request(&tokenize(
            r#"url("a.png" Referrer-Policy(No-Referrer) integrity("sha384-x") cross-origin(use-credentials))"#,
        ))
        .unwrap();
        assert_eq!(spec, UrlRequestSpec {
            url: "a.png".into(),
            cross_origin: Some(UrlCrossOrigin::UseCredentials),
            referrer_policy: Some("no-referrer".into()),
            integrity: Some("sha384-x".into()),
            parameters: Vec::new(),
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
