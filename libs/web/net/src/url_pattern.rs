#![forbid(unsafe_code)]

//! URL patterns (WHATWG URL Pattern) without regular expressions, the kind RFC 9842 matches
//! requests with.
//!
//! Each component compiles to a small automaton that reads its input once, so a match costs at
//! most the pattern's length times the URL's, whatever the pattern repeats.

use crate::Url;

#[derive(Clone, Copy, PartialEq)]
enum Token<'a> {
    Char(char),
    Escaped(char),
    Name(&'a str),
    Wildcard,
    Open,
    Close,
    /// `?` or `+`.
    Modifier(char),
}

/// The tokens of `text` with where each starts. A regular expression group is refused.
fn tokens(text: &str) -> Option<Vec<(usize, Token<'_>)>> {
    let mut out = Vec::new();
    let mut chars = text.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        out.push((at, match c {
            '*' => Token::Wildcard,
            '+' | '?' => Token::Modifier(c),
            '{' => Token::Open,
            '}' => Token::Close,
            '(' => return None,
            '\\' => Token::Escaped(chars.next()?.1),
            ':' => {
                let name = &text[at + 1..];
                let end = name.find(|c: char| !(c.is_alphanumeric() || matches!(c, '_' | '$'))).unwrap_or(name.len());
                if end == 0 || name.starts_with(|c: char| c.is_numeric()) {
                    Token::Char(':')
                } else {
                    while chars.next_if(|(i, _)| *i <= at + end).is_some() {}
                    Token::Name(&name[..end])
                }
            }
            c => Token::Char(c),
        }));
    }
    Some(out)
}

/// The components of a pattern or URL, in order.
const PROTOCOL: usize = 0;
const USERNAME: usize = 1;
const PASSWORD: usize = 2;
const HOSTNAME: usize = 3;
const PORT: usize = 4;
const PATHNAME: usize = 5;
const SEARCH: usize = 6;
const HASH: usize = 7;

/// The component texts a pattern string names (its "constructor string" parse).
fn split(text: &str) -> Option<[Option<String>; 8]> {
    let tokens = tokens(text)?;
    // An escaped character separates components too: `/p\\?q` is a path and a query.
    let is = |at: usize, c: char| tokens.get(at).is_some_and(|(_, t)| *t == Token::Char(c) || *t == Token::Escaped(c));
    // A `?` after something it could modify is a modifier, not the start of the query.
    let search = |at: usize| is(at, '?') || tokens[at].1 == Token::Modifier('?')
        && !at.checked_sub(1).is_some_and(|i| matches!(tokens[i].1, Token::Name(_) | Token::Close | Token::Wildcard));
    let start_of = |at: usize| tokens.get(at).map_or(text.len(), |(start, _)| *start);
    let depth_at = {
        let mut depth = 0usize;
        tokens.iter().map(|(_, t)| {
            let before = depth;
            match t {
                Token::Open => depth += 1,
                Token::Close => depth = depth.saturating_sub(1),
                _ => {}
            }
            before
        }).collect::<Vec<_>>()
    };
    // The first top-level token from `from` on that `stop` accepts.
    let find = |from: usize, stop: &dyn Fn(usize) -> bool| {
        (from..tokens.len()).find(|&at| depth_at[at] == 0 && stop(at)).unwrap_or(tokens.len())
    };
    let mut out: [Option<String>; 8] = Default::default();
    let mut at = 0;
    let colon = find(0, &|at| is(at, ':'));
    let mut part = if colon < tokens.len() {
        out[PROTOCOL] = Some(text[..start_of(colon)].to_owned());
        at = colon + 1;
        if is(at, '/') && is(at + 1, '/') {
            at += 2;
            let end = find(at, &|at| is(at, '/') || search(at) || is(at, '#'));
            let user = find(at, &|at| is(at, '@'));
            if user < end {
                let password = find(at, &|at| is(at, ':'));
                out[USERNAME] = Some(text[start_of(at)..start_of(password.min(user))].to_owned());
                if password < user {
                    out[PASSWORD] = Some(text[start_of(password + 1)..start_of(user)].to_owned());
                }
                at = user + 1;
            }
            let brackets = std::cell::Cell::new(0);
            let port = find(at, &|at| {
                brackets.set(brackets.get() + i32::from(is(at, '[')) - i32::from(is(at, ']')));
                brackets.get() == 0 && is(at, ':')
            });
            out[HOSTNAME] = Some(text[start_of(at)..start_of(port.min(end))].to_owned());
            out[PORT] = Some(if port < end { text[start_of(port + 1)..start_of(end)].to_owned() } else { String::new() });
            if end == tokens.len() {
                return Some(out);
            }
            at = end;
        }
        PATHNAME
    } else if is(0, '#') {
        HASH
    } else if !tokens.is_empty() && search(0) {
        SEARCH
    } else {
        PATHNAME
    };
    if part == PATHNAME {
        let end = find(at, &|at| search(at) || is(at, '#'));
        let path = &text[start_of(at)..start_of(end)];
        out[PATHNAME] = Some(if path.is_empty() && out[HOSTNAME].is_some() { "/" } else { path }.to_owned());
        if end == tokens.len() {
            return Some(out);
        }
        part = if is(end, '#') { HASH } else { SEARCH };
        at = end;
        if part == HASH {
            out[SEARCH] = Some(String::new());
        }
    }
    if part == SEARCH {
        let end = find(at + 1, &|at| is(at, '#'));
        out[SEARCH] = Some(text[start_of(at + 1)..start_of(end)].to_owned());
        if end == tokens.len() {
            return Some(out);
        }
        at = end;
    }
    out[HASH] = Some(text[start_of(at + 1)..].to_owned());
    Some(out)
}

#[derive(Clone, Copy)]
enum State {
    Byte(u8),
    /// Any byte but the component's delimiter.
    Segment,
    Any,
    /// Goes on at both states without reading.
    Fork(usize, usize),
    Done,
}

struct Automaton {
    states: Vec<State>,
    delimiter: Option<u8>,
}

impl Automaton {
    /// Compiles one component; `encode` canonicalizes the text between its wildcards.
    fn new(text: &str, component: usize) -> Option<Self> {
        let tokens = tokens(text)?;
        let encode = |text: String| encode(text, component);
        let mut out = Self {
            states: Vec::new(),
            delimiter: match component { HOSTNAME => Some(b'.'), PATHNAME => Some(b'/'), _ => None },
        };
        let mut names = Vec::new();
        let mut fixed = String::new();
        let mut at = 0;
        let token = |at: usize| tokens.get(at).map(|(_, t)| *t);
        while let Some(next) = token(at) {
            let char_first = matches!(next, Token::Char(_));
            let wildcard = token(at + usize::from(char_first)).filter(|t| matches!(t, Token::Name(_) | Token::Wildcard));
            if let Some(wildcard) = wildcard {
                at += 1 + usize::from(char_first);
                let mut prefix = String::new();
                if let Token::Char(c) = next {
                    // A path's `/` belongs to the group after it, so `/:name?` drops both.
                    if c == '/' && component == PATHNAME { prefix.push(c) } else { fixed.push(c) }
                }
                let modifier = modifier(token(at));
                at += usize::from(modifier.is_some());
                out.literal(&encode(std::mem::take(&mut fixed))?);
                out.group(&encode(prefix)?, Some(wildcard), "", modifier, &mut names)?;
                continue;
            }
            match next {
                Token::Char(':') => return None,
                Token::Char(c) | Token::Escaped(c) => {
                    fixed.push(c);
                    at += 1;
                }
                Token::Open => {
                    at += 1;
                    let mut texts = [String::new(), String::new()];
                    let mut wildcard = None;
                    loop {
                        match token(at)? {
                            Token::Char(':') => return None,
                            Token::Char(c) | Token::Escaped(c) => texts[usize::from(wildcard.is_some())].push(c),
                            t @ (Token::Name(_) | Token::Wildcard) if wildcard.is_none() => wildcard = Some(t),
                            Token::Close => break,
                            _ => return None,
                        }
                        at += 1;
                    }
                    at += 1;
                    let modifier = modifier(token(at));
                    at += usize::from(modifier.is_some());
                    let [prefix, suffix] = texts;
                    if wildcard.is_none() && modifier.is_none() {
                        fixed.push_str(&prefix);
                        continue;
                    }
                    out.literal(&encode(std::mem::take(&mut fixed))?);
                    out.group(&encode(prefix)?, wildcard, &encode(suffix)?, modifier, &mut names)?;
                }
                _ => return None,
            }
        }
        out.literal(&encode(fixed)?);
        out.states.push(State::Done);
        Some(out)
    }

    fn literal(&mut self, text: &str) {
        self.states.extend(text.bytes().map(State::Byte));
    }

    fn group<'t>(&mut self, prefix: &str, wildcard: Option<Token<'t>>, suffix: &str, modifier: Option<char>, names: &mut Vec<&'t str>) -> Option<()> {
        let start = self.states.len();
        if matches!(modifier, Some('?' | '*')) {
            // Patched below to skip the group.
            self.states.push(State::Fork(start + 1, start + 1));
        }
        let body = self.states.len();
        self.literal(prefix);
        let at = self.states.len();
        match wildcard {
            Some(Token::Name(name)) => {
                if names.contains(&name) {
                    return None;
                }
                names.push(name);
                self.states.extend([State::Segment, State::Fork(at, at + 2)]);
            }
            Some(_) => self.states.extend([State::Fork(at + 1, at + 3), State::Any, State::Fork(at, at)]),
            None => {}
        }
        self.literal(suffix);
        let mut end = self.states.len();
        if matches!(modifier, Some('+' | '*')) {
            end += 1;
            self.states.push(State::Fork(body, end));
        }
        if body > start {
            self.states[start] = State::Fork(body, end);
        }
        Some(())
    }

    fn matches(&self, input: &str) -> bool {
        // `seen` holds the input position (plus one) at which each state was last reached.
        let mut seen = vec![0; self.states.len()];
        let (mut now, mut next) = (vec![0], Vec::new());
        let mut bytes = input.bytes();
        for position in 1.. {
            let byte = bytes.next();
            while let Some(at) = now.pop() {
                if std::mem::replace(&mut seen[at], position) == position {
                    continue;
                }
                let goes_on = match self.states[at] {
                    State::Fork(a, b) => {
                        now.extend([a, b]);
                        false
                    }
                    State::Byte(b) => byte == Some(b),
                    State::Segment => byte.is_some() && byte != self.delimiter,
                    State::Any => byte.is_some(),
                    State::Done if byte.is_none() => return true,
                    State::Done => false,
                };
                if goes_on {
                    next.push(at + 1);
                }
            }
            if byte.is_none() || next.is_empty() {
                return false;
            }
            std::mem::swap(&mut now, &mut next);
        }
        false
    }
}

fn modifier(token: Option<Token>) -> Option<char> {
    match token? {
        Token::Modifier(c) => Some(c),
        Token::Wildcard => Some('*'),
        _ => None,
    }
}

/// `text` as the URL parser would leave it in `component`.
fn encode(text: String, component: usize) -> Option<String> {
    if text.is_empty() {
        return Some(text);
    }
    let mut url = Url::parse("https://pattern.invalid/").ok()?;
    Some(match component {
        PATHNAME => {
            // Text inside a segment must not gain a slash or collapse the dummy prefix.
            url.set_pathname(&format!("{}{text}", if text.starts_with('/') { "" } else { "/-" }));
            if text.starts_with('/') {
                url.path().to_owned()
            } else {
                url.path().strip_prefix("/-")?.to_owned()
            }
        }
        SEARCH => {
            url.set_search(&format!("?{text}"));
            url.query().unwrap_or_default().to_owned()
        }
        HASH => {
            url.set_hash(&format!("#{text}"));
            url.fragment().unwrap_or_default().to_owned()
        }
        PROTOCOL | HOSTNAME => text.to_ascii_lowercase(),
        _ => text,
    })
}

fn escape(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        if "+*?:{}()\\".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn components(url: &Url) -> [String; 8] {
    [
        url.scheme().to_owned(), url.username().to_owned(), url.password().to_owned(),
        url.host().map(ToString::to_string).unwrap_or_default(), url.port().map(|p| p.to_string()).unwrap_or_default(),
        url.path().to_owned(), url.query().unwrap_or_default().to_owned(), url.fragment().unwrap_or_default().to_owned(),
    ]
}

pub(crate) struct UrlPattern([Option<Automaton>; 8]);

impl UrlPattern {
    /// The pattern `text` names relative to `base`. `None` when it is invalid or has a regular
    /// expression.
    pub(crate) fn new(text: &str, base: &Url) -> Option<Self> {
        let mut parts = split(text)?;
        let inherited = components(base);
        // A component before the first one given comes from the base URL, one after the last
        // matches anything.
        let first = parts.iter().position(Option::is_some)?;
        for at in [PROTOCOL, HOSTNAME, PORT, PATHNAME, SEARCH] {
            if at < first {
                parts[at] = Some(escape(&inherited[at]));
            }
        }
        if let Some(path) = parts[PATHNAME].as_mut().filter(|_| first == PATHNAME) {
            if !path.starts_with('/') && !path.starts_with("\\/") && !path.starts_with("{/") {
                let base = &inherited[PATHNAME];
                path.insert_str(0, &escape(&base[..base.rfind('/')? + 1]));
            }
        }
        let mut out = [const { None }; 8];
        for (at, text) in parts.iter().enumerate() {
            if let Some(text) = text {
                let default = at == PORT && match (parts[PROTOCOL].as_deref(), text.as_str()) {
                    (Some(proto), "443") => proto.eq_ignore_ascii_case("https"),
                    (Some(proto), "80") => proto.eq_ignore_ascii_case("http"),
                    _ => false,
                };
                out[at] = Some(Automaton::new(if default { "" } else { text }, at)?);
            }
        }
        Some(Self(out))
    }

    pub(crate) fn matches(&self, url: &Url) -> bool {
        self.0.iter().zip(components(url)).all(|(pattern, text)| pattern.as_ref().is_none_or(|p| p.matches(&text)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns_match_relative_to_their_base() {
        let base = Url::parse("https://a.test/app/v1/main.js?old").unwrap();
        for (pattern, hits, misses) in [
            ("/app/*/main.js", &["/app/v2/main.js", "/app/a/b/main.js?q#f", "/app//main.js"][..], &["/app/main.js", "/app/v2/main.jsx"][..]),
            ("*.js", &["/app/v1/x.js", "/app/v1/y/x.js"], &["/app/v2/x.js"]),
            ("/:lib/:version?/x", &["/a/1/x", "/a/x"], &["/a/1/2/x", "/x"]),
            ("/a{/b}*/c", &["/a/c", "/a/b/b/c"], &["/a/b", "/a/bb/c"]),
            ("/a{/x*y}+", &["/a/xy", "/a/x1y/x2y"], &["/a", "/a/x"]),
            ("/p\\?x=*", &["/p?x=1", "/p?x="], &["/p", "/p?y=1"]),
            ("/p?x=1#*", &["/p?x=1", "/p?x=1#f"], &["/p?x=12"]),
            ("?v=*", &["/app/v1/main.js?v=2"], &["/app/v1/other.js?v=2"]),
            ("/a b/\u{e9}*", &["/a%20b/%C3%A9t%C3%A9"], &["/a b/e"]),
            ("https://a.test/x", &["/x", "/x?q"], &["/y"]),
            ("https://a.test", &["/", "/x?q"], &[]),
            ("https://a.test?q", &["/?q"], &["/x?q", "/"]),
            ("https://*.test:443/x", &["/x"], &["/y"]),
            ("HTTPS://a.test:443/x", &["/x"], &["/y"]),
            ("http{s}?://:host.test/*", &["/", "/x"], &[]),
        ] {
            let compiled = UrlPattern::new(pattern, &base).expect(pattern);
            let matches = |path: &&str| compiled.matches(&Url::parse_with_base(path, &base).unwrap());
            assert!(hits.iter().all(matches), "{pattern} hits");
            assert!(!misses.iter().any(matches), "{pattern} misses");
        }
        for pattern in ["https://b.test/*", "http://a.test/*", "https://a.test:8443/*", "https://user@a.test/*"] {
            assert!(!UrlPattern::new(pattern, &base).unwrap().matches(&base), "{pattern}");
        }
        for invalid in ["{", "/a}", "/(\\d+)", "/{a{b}}", "/:a/:a", "/+", "/a\\", "/{:a:b}", "/*x/..", "/*x/../b", "/*x/%2e%2e"] {
            assert!(UrlPattern::new(invalid, &base).is_none(), "{invalid}");
        }
        // Repetition costs no more than the pattern's length times the input's.
        let hostile = UrlPattern::new(&format!("/{}b", "*a".repeat(40)), &base).unwrap();
        assert!(!hostile.matches(&Url::parse_with_base(&format!("/{}", "a".repeat(4000)), &base).unwrap()));
    }
}
