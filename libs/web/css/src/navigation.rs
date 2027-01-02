#![forbid(unsafe_code)]
//! CSS Navigation 1 locations shared by :link-to() and @navigation.

use crate::parser::trim_ws;
use crate::tokenizer::Token;
use crate::{SelectorElement, UrlRequestSpec};

#[derive(Clone, Debug, PartialEq)]
pub enum Location {
    Named(String),
    Url(UrlRequestSpec),
    Pattern(PathPattern),
}

impl Location {
    pub(crate) fn parse(tokens: &[Token]) -> Option<Self> {
        let tokens = trim_ws(tokens);
        match tokens {
            [Token::Ident(name)] if name.starts_with("--") && name.len() > 2 => Some(Self::Named(name.to_string())),
            [Token::Function(f), args @ .., Token::RightParen] if f.eq_ignore_ascii_case("url-pattern") => {
                let [Token::String(text)] = trim_ws(args) else { return None };
                Some(Self::Pattern(PathPattern::new(text)))
            }
            _ => crate::parse_url_request(tokens).map(Self::Url),
        }
    }

    pub(crate) fn css(&self) -> String {
        match self {
            Self::Named(name) => crate::css_escape(name),
            Self::Url(url) => url.css(),
            Self::Pattern(p) => crate::tokenizer::quoted_function("url-pattern", &p.text),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Part {
    Literal(u8),
    Wildcard,
    Segment,
}

/// Pathname patterns with wildcards and named segments. Unsupported patterns
/// stay in CSSOM but cannot match.
#[derive(Clone, Debug, PartialEq)]
pub struct PathPattern {
    text: String,
    parts: Option<Vec<Part>>,
}

impl PathPattern {
    fn new(text: &str) -> Self {
        Self { text: text.to_owned(), parts: Self::compile(text) }
    }

    fn compile(mut s: &str) -> Option<Vec<Part>> {
        let mut parts = Vec::new();
        let mut names = std::collections::HashSet::new();
        while let Some(c) = s.chars().next() {
            s = &s[c.len_utf8()..];
            match c {
                '*' => parts.push(Part::Wildcard),
                ':' => {
                    let end = s.find(|c: char| !c.is_alphanumeric() && !matches!(c, '_' | '$')).unwrap_or(s.len());
                    let name = &s[..end];
                    if name.is_empty() || name.starts_with(char::is_numeric) || !names.insert(name) { return None; }
                    s = &s[end..];
                    parts.push(Part::Segment);
                }
                '(' | ')' | '{' | '}' | '?' | '+' | '#' | '\\' => return None,
                _ => parts.extend(c.encode_utf8(&mut [0; 4]).bytes().map(Part::Literal)),
            }
        }
        Some(parts)
    }

    /// The caller resolves the URL and checks its origin. Each row tracks the
    /// path prefixes reached so far, so repeating wildcards never backtrack.
    pub fn matches_path(&self, base: &str, path: &str) -> bool {
        let Some(parts) = &self.parts else { return false };
        let path = if self.text.starts_with('/') { path } else {
            let Some(slash) = base.rfind('/') else { return false };
            let Some(tail) = path.strip_prefix(&base[..=slash]) else { return false };
            tail
        };
        // Most locations are literal paths, or have a single trailing
        // wildcard or segment. Match their fixed edges without a work row.
        let (mut parts, mut path) = (parts.as_slice(), path.as_bytes());
        while let [Part::Literal(b), tail @ ..] = parts {
            if path.first() != Some(b) { return false; }
            parts = tail;
            path = &path[1..];
        }
        while let [head @ .., Part::Literal(b)] = parts {
            if path.last() != Some(b) { return false; }
            parts = head;
            path = &path[..path.len() - 1];
        }
        match parts {
            [] => return path.is_empty(),
            [Part::Wildcard] => return true,
            [Part::Segment] => return !path.is_empty() && !path.contains(&b'/'),
            _ => {}
        }
        let mut reached = vec![false; path.len() + 1];
        reached[0] = true;
        for part in parts {
            let mut prev = reached[0];
            reached[0] &= *part == Part::Wildcard;
            for (i, &c) in path.iter().enumerate() {
                let matches = match part {
                    Part::Literal(b) => prev && c == *b,
                    Part::Wildcard => reached[i] || reached[i + 1],
                    Part::Segment => c != b'/' && (prev || reached[i]),
                };
                prev = std::mem::replace(&mut reached[i + 1], matches);
            }
        }
        reached[path.len()]
    }
}

#[derive(Default)]
pub(crate) struct Locations {
    named: crate::fast_hash::FastMap<String, Location>,
    resolver: Option<Box<dyn Fn(&str, &Location) -> bool + Send + Sync>>,
}

impl Locations {
    pub(crate) fn define(&mut self, name: &str, block: &[Token]) {
        let mut pattern = None;
        let mut pathname = None;
        for decl in crate::parser::parse_declaration_list(block) {
            if decl.important { continue; }
            let value = trim_ws(&decl.value);
            if decl.name == "pattern" {
                if let Some(loc @ Location::Pattern(_)) = Location::parse(value) { pattern = Some(loc); }
            } else if let [Token::String(text)] = value {
                match decl.name.as_str() {
                    "pathname" => pathname = Some(Location::Pattern(PathPattern::new(text))),
                    // Don't match just the path when another component constrains the URL.
                    "protocol" | "username" | "password" | "hostname" | "port" | "search" | "hash" | "base-url" => {
                        self.named.remove(name);
                        return;
                    }
                    _ => {}
                }
            }
        }
        if let Some(loc) = pathname.or(pattern) {
            self.named.insert(name.to_owned(), loc);
        } else {
            self.named.remove(name);
        }
    }

    pub(crate) fn matches(&self, el: impl SelectorElement, location: &Location) -> bool {
        let state = el.pseudo_state();
        if !state.link && !state.visited { return false; }
        let Some(href) = el.attr("href") else { return false };
        let location = match location {
            Location::Named(name) => {
                let Some(loc) = self.named.get(name) else { return false };
                loc
            }
            other => other,
        };
        self.resolver.as_ref().is_some_and(|resolve| resolve(href, location))
    }
}

impl crate::StyleEngine {
    /// Resolve hyperlinks and URL locations against this document's base URL.
    pub fn set_link_matcher(&mut self, resolve: impl Fn(&str, &Location) -> bool + Send + Sync + 'static) {
        self.locations.resolver = Some(Box::new(resolve));
        self.touch();
    }
}

#[cfg(test)]
mod tests {
    use super::PathPattern;

    #[test]
    fn location_patterns_respect_relative_directories_and_segment_boundaries() {
        let matches = |pattern, path| PathPattern::new(pattern).matches_path("/menu/index", path);
        assert!(matches("docs/:id.html", "/menu/docs/a.html"));
        assert!(!matches("docs/:id.html", "/docs/a.html"));
        assert!(!matches("docs/:id.html", "/menu/docs/.html"));
        assert!(!matches("docs/:id.html", "/menu/docs/a/b.html"));
        assert!(matches("/docs/*.html", "/docs/a/b.html"));
        assert!(matches("/docs", "/docs"));
        assert!(!matches("/docs/:id/:id", "/docs/a/b"));
    }
}
