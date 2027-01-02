//! The `Link` header field (RFC 8288 §3): the links a response names before its markup does,
//! whether a document's own response, an iframe's, or an interim 103 Early Hints one (RFC 8297).
#![forbid(unsafe_code)]

use makepad_compact_str::CompactStr;
use std::borrow::Cow;

/// One link-value: its target as written, and its parameters with lowercase names.
pub(crate) struct Link<'a> {
    pub(crate) target: &'a str,
    params: Vec<(String, Cow<'a, str>)>,
}

impl Link<'_> {
    /// The value of parameter `name`: its first occurrence, as RFC 8288 §3.3 asks for `rel`.
    /// A parameter written without a value has the empty one.
    pub(crate) fn param(&self, name: &str) -> Option<&str> {
        self.params.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_ref())
    }

    /// Whether relation type `rel` is among those of the `rel` parameter.
    pub(crate) fn has_rel(&self, rel: &str) -> bool {
        self.param("rel").is_some_and(|rels| rels.split_ascii_whitespace().any(|r| r.eq_ignore_ascii_case(rel)))
    }
}

fn ows(s: &str) -> &str { s.trim_start_matches([' ', '\t']) }

fn is_token(c: char) -> bool {
    c.is_ascii_alphanumeric() || "!#$%&'*+-.^_`|~".contains(c)
}

/// A quoted-string at the start of `s` (it begins with `"`), unescaped, and what follows it.
fn quoted(s: &str) -> Option<(Cow<'_, str>, &str)> {
    let body = &s[1..];
    let mut owned: Option<String> = None;
    let mut chars = body.char_indices();
    while let Some((i, c)) = chars.next() {
        match c {
            '"' => {
                let value = owned.map_or(Cow::Borrowed(&body[..i]), Cow::Owned);
                return Some((value, &body[i + 1..]));
            }
            '\\' => {
                let (_, escaped) = chars.next()?;
                owned.get_or_insert_with(|| body[..i].to_owned()).push(escaped);
            }
            c => if let Some(owned) = &mut owned { owned.push(c) },
        }
    }
    None
}

/// What follows the next comma outside quoted strings and `<…>`: the next link-value.
fn after_comma(s: &str) -> &str {
    let (mut quote, mut bracket, mut escaped) = (false, false, false);
    for (i, c) in s.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' if quote => escaped = true,
            '"' if !bracket => quote = !quote,
            '<' if !quote => bracket = true,
            '>' if !quote => bracket = false,
            ',' if !quote && !bracket => return &s[i + 1..],
            _ => {}
        }
    }
    ""
}

/// One link-value at the start of `s` (after its leading whitespace), and what follows it.
fn link(s: &str) -> Option<(Link<'_>, &str)> {
    let (target, mut rest) = s.strip_prefix('<')?.split_once('>')?;
    let mut params = Vec::new();
    loop {
        rest = ows(rest);
        let Some(param) = rest.strip_prefix(';') else { break };
        let param = ows(param);
        let name_end = param.find(|c| !is_token(c)).unwrap_or(param.len());
        if name_end == 0 { return None; }
        let name = param[..name_end].to_ascii_lowercase();
        rest = ows(&param[name_end..]);
        let value = match rest.strip_prefix('=') {
            Some(value) => {
                let value = ows(value);
                if value.starts_with('"') {
                    let (value, after) = quoted(value)?;
                    rest = after;
                    value
                } else {
                    let end = value.find(|c| !is_token(c)).unwrap_or(value.len());
                    rest = &value[end..];
                    Cow::Borrowed(&value[..end])
                }
            }
            None => Cow::Borrowed(""),
        };
        params.push((name, value));
    }
    let rest = ows(rest);
    match rest.strip_prefix(',') {
        Some(next) => Some((Link { target: target.trim(), params }, next)),
        None if rest.is_empty() => Some((Link { target: target.trim(), params }, rest)),
        None => None,
    }
}

/// Every link-value of every `Link` field of `headers`, in order. A malformed one is skipped up
/// to the next comma outside quoted strings and brackets.
pub(crate) fn links(headers: &[(CompactStr, CompactStr)]) -> Vec<Link<'_>> {
    let mut out = Vec::new();
    for (_, value) in headers.iter().filter(|(name, _)| name.eq_ignore_ascii_case("link")) {
        let mut rest = value.as_str();
        loop {
            rest = rest.trim_start_matches([' ', '\t', ',']);
            if rest.is_empty() { break; }
            match link(rest) {
                Some((link, next)) => {
                    out.push(link);
                    rest = next;
                }
                None => rest = after_comma(rest),
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field(value: &str) -> makepad_web_net::Headers { vec![("Link".into(), value.into())] }

    #[test]
    fn links_keep_quoted_commas_escapes_and_the_first_rel() {
        let headers = [field(r#"</a.css>; rel="preload stylesheet"; as=style, <https://cdn.test/f,1.woff2>;rel=preload;as="font";crossorigin"#),
            field(r#"<b.js>; title="x, \"y\""; rel=preload; as=script; rel=prefetch"#),
            vec![("link".into(), r#"broken; rel=preload, </c.png>; rel=preload; as=image, <d>; rel=preconnect junk, </e>; rel=preconnect"#.into())]].concat();
        let links = links(&headers);
        let seen: Vec<_> = links.iter().map(|l| (l.target, l.param("as"), l.has_rel("preload"))).collect();
        assert_eq!(seen, [("/a.css", Some("style"), true), ("https://cdn.test/f,1.woff2", Some("font"), true),
            ("b.js", Some("script"), true), ("/c.png", Some("image"), true), ("/e", None, false)]);
        assert!(links[0].has_rel("STYLESHEET") && links[1].param("crossorigin") == Some(""));
        assert_eq!(links[2].param("title"), Some(r#"x, "y""#));
        assert!(!links[2].has_rel("prefetch"), "a second rel is ignored");
        assert!(links[4].has_rel("preconnect"));
    }
}
