#![forbid(unsafe_code)]
//! Content Security Policy Level 3: the policies of a document and what they allow.
//!
//! A [`Policy`] is one serialized policy with the URL `'self'` stands for; a document has any
//! number of them ([`Csp`]), each of which must allow what the document does. Nothing here knows
//! about pages: a check goes through the policies and hands every refusal to its caller, who
//! reports it (`csp_enforce`) and, when the policy is enforced, blocks.
//!
//! Cost: a document without a policy answers every check from an empty list.

use crate::sri::{Hash, ALGORITHMS};
use makepad_compact_str::CompactStr;
use makepad_web_net::{CrossOriginOpenerPolicy, Origin, Url};
use std::sync::Arc;

#[path = "csp_enforce.rs"]
mod enforce;
pub(crate) use enforce::{install, refused_url, set_event_attribute, Reporting};

/// One directive: its name in lower case and the tokens of its value.
struct Directive { name: String, value: Vec<String> }

/// One policy, from a header or a `<meta>` element.
pub(crate) struct Policy {
    directives: Vec<Directive>,
    /// The URL of the response the policy came with.
    source: Url,
    pub report_only: bool,
    /// Whether a `<meta>` element brought it.
    meta: bool,
    /// The policy as `originalPolicy` gives it back.
    pub text: String,
}

/// The policies of one document, in the order they came.
#[derive(Clone, Default)]
pub(crate) struct Csp {
    policies: Vec<Arc<Policy>>,
    source: Option<Url>,
    /// The URLs `Reporting-Endpoints` names.
    endpoints: Arc<Vec<(String, Url)>>,
    /// The tokens of each policy's `sandbox` directive, joined.
    pub sandbox: Option<String>,
    /// What the same response says of the window that opened it (`Cross-Origin-Opener-Policy`).
    pub opener: CrossOriginOpenerPolicy,
}

/// What a request is for, as far as the fetch directives tell requests apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Destination { Connect, Font, Frame, Image, Media, Object, Prefetch, Script, Style, Worker }

impl Destination {
    /// The effective directive of a request (§6.8.1).
    pub(crate) fn directive(self) -> &'static str {
        match self {
            Self::Connect => "connect-src", Self::Font => "font-src", Self::Frame => "frame-src", Self::Image => "img-src",
            Self::Media => "media-src", Self::Object => "object-src", Self::Prefetch => "default-src", Self::Script => "script-src-elem",
            Self::Style => "style-src-elem", Self::Worker => "worker-src",
        }
    }
}

/// A request as the policies see it.
pub(crate) struct Request<'a> {
    pub url: &'a Url,
    /// The address as the document wrote it, up to a fragment, where that is known.
    pub written: &'a str,
    pub destination: Destination,
    pub nonce: &'a str,
    pub integrity: &'a str,
    pub parser_inserted: bool,
    /// Where redirects led, once they have: what is checked then, while `url` is reported.
    pub redirected_to: Option<&'a Url>,
}

impl<'a> Request<'a> {
    pub(crate) fn new(url: &'a Url, destination: Destination) -> Self {
        Self { url, written: "", destination, nonce: "", integrity: "", parser_inserted: false, redirected_to: None }
    }
}

/// The initiating policy travels with a request that can outlive its document. Check every
/// redirect on the fetch thread before sending anything to the next address.
#[derive(Clone)]
pub(crate) struct RedirectCheck {
    policy: Arc<Csp>,
    destination: Destination,
    nonce: String,
    integrity: String,
    written: String,
    parser_inserted: bool,
}

impl RedirectCheck {
    pub(crate) fn new(policy: &Arc<Csp>, request: &Request) -> Box<Self> {
        Box::new(Self { policy: policy.clone(), destination: request.destination,
            nonce: request.nonce.to_owned(), integrity: request.integrity.to_owned(), written: request.written.to_owned(),
            parser_inserted: request.parser_inserted })
    }

    pub(crate) fn allows(&self, asked: &Url, next: &Url) -> bool {
        self.policy.check_request(&Request {
            url: asked, destination: self.destination, redirected_to: Some(next), parser_inserted: self.parser_inserted,
            nonce: &self.nonce, integrity: &self.integrity, written: &self.written,
        }, |_| {})
    }
}

/// CSP §6.7.3.1 applies before speculative dispatch as well as at the element.
pub(crate) fn eligible_nonce<'a, 'b>(tag: &str, nonce: &'a str, mut attrs: impl Iterator<Item = (&'b str, &'b str)>) -> &'a str {
    if nonce.is_empty() || !matches!(tag, "script" | "style") { return nonce; }
    let swallows = |text: &str| { let text = text.to_ascii_lowercase(); text.contains("<script") || text.contains("<style") };
    if attrs.any(|(k, v)| swallows(k) || swallows(v)) { "" } else { nonce }
}

/// Code or style that stands in the document itself (§4.2.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Inline { Script, ScriptAttribute, Navigation, Style }

impl Inline {
    pub(crate) fn directive(self) -> &'static str {
        match self {
            Self::Script | Self::Navigation => "script-src-elem",
            Self::ScriptAttribute => "script-src-attr",
            Self::Style => "style-src-elem",
        }
    }
}

/// What compiling a string needs a policy to allow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Compile {
    /// `eval` and its like, where Trusted Types are enforced or not.
    JavaScript { typed: bool },
    Wasm,
}

/// The directives that stand in for `name` when it is missing, itself first (§6.8.3).
fn fallbacks(name: &str) -> &'static [&'static str] {
    match name {
        "connect-src" => &["connect-src", "default-src"],
        "font-src" => &["font-src", "default-src"],
        "frame-src" => &["frame-src", "child-src", "default-src"],
        "img-src" => &["img-src", "default-src"],
        "manifest-src" => &["manifest-src", "default-src"],
        "media-src" => &["media-src", "default-src"],
        "object-src" => &["object-src", "default-src"],
        "script-src" => &["script-src", "default-src"],
        "script-src-attr" => &["script-src-attr", "script-src", "default-src"],
        "script-src-elem" => &["script-src-elem", "script-src", "default-src"],
        "style-src-attr" => &["style-src-attr", "style-src", "default-src"],
        "style-src-elem" => &["style-src-elem", "style-src", "default-src"],
        "worker-src" => &["worker-src", "child-src", "script-src", "default-src"],
        _ => &[],
    }
}

pub(crate) fn has_token(list: &[String], token: &str) -> bool { list.iter().any(|t| t.eq_ignore_ascii_case(token)) }

impl Policy {
    /// Reads one serialized policy (§2.2.1); `None` when it has no directive.
    fn parse(text: &str, source: &Url, report_only: bool, meta: bool) -> Option<Self> {
        let mut directives: Vec<Directive> = Vec::new();
        for directive in text.split(';') {
            let mut tokens = directive.split_ascii_whitespace();
            let Some(name) = tokens.next().map(str::to_ascii_lowercase) else { continue };
            // Of a repeated directive the first counts, and a `<meta>` sets no reports, framing or sandboxing.
            let printable = directive.bytes().all(|b| b.is_ascii_graphic() || b.is_ascii_whitespace());
            if !printable || directives.iter().any(|d| d.name == name)
                || meta && matches!(name.as_str(), "report-uri" | "frame-ancestors" | "sandbox") { continue; }
            directives.push(Directive { name, value: tokens.map(str::to_owned).collect() });
        }
        (!directives.is_empty()).then(|| Self { directives, source: source.clone(), report_only, meta, text: text.trim_ascii().to_owned() })
    }

    pub(crate) fn directive(&self, name: &str) -> Option<&[String]> {
        self.directives.iter().find(|d| d.name == name).map(|d| &*d.value)
    }

    /// The directive that decides for `name`, and its value.
    fn effective(&self, name: &str) -> Option<(&'static str, &[String])> {
        fallbacks(name).iter().find_map(|&n| Some((n, self.directive(n)?)))
    }

    /// Whether the policy reports samples of what `name` refuses.
    pub(crate) fn samples(&self, name: &str) -> bool {
        self.effective(name).map(|(_, v)| v).or_else(|| self.directive(name)).is_some_and(|v| has_token(v, "'report-sample'"))
    }

    pub(crate) fn requires_trusted_types(&self) -> bool {
        self.directive("require-trusted-types-for").is_some_and(|v| has_token(v, "'script'"))
    }

    /// Whether `trusted-types` lets the document make a policy of `name`, of which it already
    /// has one when `exists`.
    pub(crate) fn allows_trusted_policy(&self, name: &str, exists: bool) -> bool {
        let Some(list) = self.directive("trusted-types") else { return true };
        let valid = !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"-=_/@.%#".contains(&b));
        !(exists && !has_token(list, "'allow-duplicates'"))
            && list.iter().any(|t| t == "*" || (valid && t == name))
    }

    /// Whether `block-all-mixed-content` keeps a secure document from asking for `url` in the clear.
    fn blocks_mixed(&self, url: &Url) -> bool {
        self.directive("block-all-mixed-content").is_some() && self.source.scheme() == "https"
            && matches!(url.scheme(), "http" | "ws") && !makepad_web_net::is_potentially_trustworthy(url)
    }

    /// The pre-request and post-request checks of the fetch directives (§6.1, §6.7.1).
    fn allows_request(&self, request: &Request) -> bool {
        if self.blocks_mixed(request.redirected_to.unwrap_or(request.url)) { return false; }
        if request.destination == Destination::Prefetch {
            // Nobody knows yet what it is for: one directive that lets it is enough.
            let fetches = |name: &str| matches!(name, "child-src" | "default-src") || !fallbacks(name).is_empty();
            return self.directive("default-src").is_none() || self.directives.iter().any(|d| fetches(&d.name) && self.matches_url(&d.value, request.url, false));
        }
        let Some((name, list)) = self.effective(request.destination.directive()) else { return true };
        let scripts = name.starts_with("script-src") || name == "default-src" && request.destination == Destination::Script;
        if scripts && matches!(request.destination, Destination::Script | Destination::Worker) {
            if matches_nonce(list, request.nonce) || matches_integrity(list, request.integrity) { return true; }
            // The address may be listed as the document wrote it or in full.
            let address_full = request.url.as_str();
            let address = address_full.split('#').next().unwrap_or_default();
            let listed = if request.written.is_empty() {
                matches_hashed(list, "url-", &[address])
            } else {
                matches_hashed(list, "url-", &[request.written, address])
            };
            if listed == Some(true) { return true; }
            if has_token(list, "'strict-dynamic'") || has_token(list, "'strict-dynamic-url'") { return !request.parser_inserted; }
            // A list that names addresses by their hashes takes none by their hosts.
            if listed.is_some() { return false; }
        }
        if request.destination == Destination::Style && matches_nonce(list, request.nonce) { return true; }
        self.matches_url(list, request.redirected_to.unwrap_or(request.url), request.redirected_to.is_some())
    }

    /// Whether `url` is one that `name` lists; true without such a directive. For the directives
    /// that take no nonce and have no fallback: `base-uri` and `form-action`.
    pub(crate) fn allows_url(&self, name: &str, url: &Url) -> bool {
        self.directive(name).is_none_or(|list| self.matches_url(list, url, false))
    }

    fn matches_url(&self, list: &[String], url: &Url, redirected: bool) -> bool {
        list.iter().any(|source| matches_source(source, url, &self.source, redirected))
    }

    /// Whether the policy allows `source` inline (§6.7.3.3). `nonce` is the element's, empty when
    /// it has none or may not use it; script put the element there when `inserted`.
    fn allows_inline(&self, kind: Inline, nonce: &str, inserted: bool, source: &str) -> bool {
        let Some((_, list)) = self.effective(kind.directive()) else { return true };
        if kind == Inline::Script && inserted && has_token(list, "'strict-dynamic'") { return true; }
        let strict = |t: &String| nonce_of(t).is_some() || hash_of(t).is_some()
            || kind != Inline::Style && t.eq_ignore_ascii_case("'strict-dynamic'");
        if has_token(list, "'unsafe-inline'") && !list.iter().any(strict) { return true; }
        let element = matches!(kind, Inline::Script | Inline::Style);
        element && matches_nonce(list, nonce)
            || (element || has_token(list, "'unsafe-hashes'")) && list.iter().filter_map(|t| hash_of(t)).any(|hash| hash.is_of(source.as_bytes()))
    }

    fn allows_compile(&self, compile: Compile, source: &str) -> bool {
        let Some((_, list)) = self.effective("script-src") else { return true };
        if let (Compile::JavaScript { .. }, Some(listed)) = (compile, matches_hashed(list, "eval-", &[source])) { return listed; }
        has_token(list, "'unsafe-eval'") || match compile {
            Compile::JavaScript { typed } => typed && has_token(list, "'trusted-types-eval'"),
            Compile::Wasm => has_token(list, "'wasm-unsafe-eval'"),
        }
    }
}

impl Csp {
    /// The policies of a response from `url`.
    pub(crate) fn from_headers(headers: &[(CompactStr, CompactStr)], url: &Url) -> Self {
        let mut openers = headers.iter().filter(|(key, _)| key.eq_ignore_ascii_case("cross-origin-opener-policy"));
        // A header that is repeated or malformed says nothing.
        let opener = match (openers.next(), openers.next()) {
            (Some((_, value)), None) if is_structured_item(value) => CrossOriginOpenerPolicy::from_headers(headers, url),
            _ => CrossOriginOpenerPolicy::default(),
        };
        let mut csp = Self { source: Some(url.clone()), opener, ..Self::default() };
        for (key, value) in headers {
            let report_only = key.eq_ignore_ascii_case("content-security-policy-report-only");
            if !report_only && !key.eq_ignore_ascii_case("content-security-policy") { continue; }
            csp.policies.extend(value.split(',').filter_map(|text| Policy::parse(text, url, report_only, false)).map(Arc::new));
        }
        csp.sandbox = csp.policies.iter().filter(|p| !p.report_only).filter_map(|p| p.directive("sandbox")).fold(None, |held, tokens| {
            // Two policies grant what both do.
            Some(held.map_or_else(|| tokens.join(" "), |held: String| held.split(' ').filter(|t| has_token(tokens, t)).collect::<Vec<_>>().join(" ")))
        });
        csp.endpoints = Arc::new(headers.iter().filter(|(k, _)| k.eq_ignore_ascii_case("reporting-endpoints"))
            .flat_map(|(_, v)| v.split(',')).filter_map(|entry| {
                let (name, url_text) = entry.split_once('=')?;
                let endpoint = Url::parse_with_base(url_text.split(';').next()?.trim().trim_matches('"'), url).ok()?;
                makepad_web_net::is_potentially_trustworthy(&endpoint).then(|| (name.trim().to_owned(), endpoint))
            }).collect());
        csp
    }

    /// Puts the policy of a `<meta>` element in force (§3.3).
    pub(crate) fn add_meta(&mut self, text: &str) {
        let source = self.source.get_or_insert_with(crate::session::about_blank);
        self.policies.extend(text.split(',').filter_map(|t| Policy::parse(t, source, false, true)).map(Arc::new));
    }

    /// Retain the policies seen ahead of the parser and include policies
    /// that script has inserted into this document in the meantime.
    pub(crate) fn include_meta(self: &mut Arc<Self>, live: &Self) {
        for policy in live.policies.iter().filter(|p| p.meta) {
            if !self.policies.iter().any(|p| p.meta && p.text == policy.text) {
                Arc::make_mut(self).policies.push(policy.clone());
            }
        }
    }

    pub(crate) fn policies(&self) -> &[Arc<Policy>] { &self.policies }

    /// Whether any policy came with the response, not from markup.
    pub(crate) fn from_header(&self) -> bool { self.policies.iter().any(|p| !p.meta) }

    pub(crate) fn endpoint(&self, name: &str) -> Option<&Url> {
        self.endpoints.iter().find(|(n, _)| n == name).map(|(_, url)| url)
    }

    /// Puts every policy to `allows`, those that only report first, and hands each refusal to
    /// `refused`. True when no enforced policy refused.
    pub(crate) fn check(&self, allows: impl Fn(&Policy) -> bool, refused: impl FnMut(&Arc<Policy>)) -> bool {
        self.check_in_order([true, false], allows, refused)
    }

    fn check_in_order(&self, dispositions: [bool; 2], allows: impl Fn(&Policy) -> bool, mut refused: impl FnMut(&Arc<Policy>)) -> bool {
        let mut allowed = true;
        for report_only in dispositions {
            for policy in self.policies.iter().filter(|p| p.report_only == report_only && !allows(p)) {
                refused(policy);
                allowed &= report_only;
            }
        }
        allowed
    }

    pub(crate) fn check_request(&self, request: &Request, refused: impl FnMut(&Arc<Policy>)) -> bool {
        self.check(|p| p.allows_request(request), refused)
    }
    pub(crate) fn check_inline(&self, kind: Inline, nonce: &str, inserted: bool, source: &str, refused: impl FnMut(&Arc<Policy>)) -> bool {
        self.check(|p| p.allows_inline(kind, nonce, inserted, source), refused)
    }
    pub(crate) fn check_compile(&self, compile: Compile, source: &str, refused: impl FnMut(&Arc<Policy>)) -> bool {
        self.check(|p| p.allows_compile(compile, source), refused)
    }

    /// Whether an enforced policy has the directive `name`.
    pub(crate) fn enforces(&self, name: &str) -> bool {
        self.policies.iter().any(|p| !p.report_only && p.directive(name).is_some())
    }
}

/// Whether the parameters after the item of a structured header field are well formed (RFC 8941 §4.2.3).
fn is_structured_item(value: &str) -> bool {
    let Some((item, mut parameters)) = value.trim_matches(' ').split_once(';') else { return true };
    if item.ends_with(' ') { return false; }
    loop {
        let key = parameters.trim_start_matches(' ');
        let rest = key.trim_start_matches(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || "_-.*".contains(c));
        if rest.len() == key.len() { return false; }
        let rest = match rest.strip_prefix('=') {
            None => rest,
            Some(value) => match value.strip_prefix('"').map(|text| text.split_once('"')) {
                Some(Some((_, rest))) => rest,
                Some(None) => return false,
                None => value.find(';').map_or("", |at| &value[at..]),
            },
        };
        if rest.is_empty() { return true; }
        let Some(next) = rest.strip_prefix(';') else { return false };
        parameters = next;
    }
}

fn quoted(token: &str) -> Option<&str> { token.strip_prefix('\'')?.strip_suffix('\'') }

/// A run of base64 or base64url characters with at most two `=` after it.
fn is_base64(value: &str) -> bool {
    let digits = value.trim_end_matches('=');
    !digits.is_empty() && value.len() - digits.len() <= 2
        && digits.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'-' | b'_'))
}

fn strip_prefix_ignore_case<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    text.get(..prefix.len()).filter(|p| p.eq_ignore_ascii_case(prefix)).map(|_| &text[prefix.len()..])
}

/// The value of a nonce source.
fn nonce_of(token: &str) -> Option<&str> {
    strip_prefix_ignore_case(quoted(token)?, "nonce-").filter(|value| is_base64(value))
}

fn matches_nonce(list: &[String], nonce: &str) -> bool {
    !nonce.is_empty() && list.iter().any(|t| nonce_of(t) == Some(nonce))
}

fn parse_hash(value: &str) -> Option<Hash<'_>> {
    let (name, digest) = value.split_once('-')?;
    let (_, algorithm) = ALGORITHMS.into_iter().find(|(key, _)| name.eq_ignore_ascii_case(key))?;
    is_base64(digest).then_some(Hash { algorithm, digest })
}

fn hash_of(token: &str) -> Option<Hash<'_>> { parse_hash(quoted(token)?) }

/// Whether the sources that are hashes of a certain kind, as `'url-sha256-…'` and `'eval-sha256-…'`
/// are, have the one of a text in `texts`; `None` when the list has none of that kind.
fn matches_hashed(list: &[String], kind: &str, texts: &[&str]) -> Option<bool> {
    let mut hashes = list.iter().filter_map(|t| parse_hash(strip_prefix_ignore_case(quoted(t)?, kind)?)).peekable();
    hashes.peek()?;
    Some(hashes.any(|hash| texts.iter().any(|text| hash.is_of(text.as_bytes()))))
}

/// Whether the list has every digest of the integrity metadata, so that what arrives is sure to
/// be one of them (§6.7.1.1 step "integrity metadata").
fn matches_integrity(list: &[String], integrity: &str) -> bool {
    let sources: Vec<_> = list.iter().filter_map(|t| hash_of(t)).collect();
    if sources.is_empty() { return false; }
    let mut items = integrity.split_ascii_whitespace().filter_map(|item| parse_hash(item.split('?').next()?)).peekable();
    items.peek().is_some() && items.all(|item| sources.contains(&item))
}

/// Whether scheme `a` of a policy takes in scheme `b` of a URL: itself and its secure forms (§6.7.2.9).
fn matches_scheme(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b) || match a.to_ascii_lowercase().as_str() {
        "http" => b == "https",
        "ws" => b == "wss",
        _ => false,
    }
}

fn default_port(scheme: &str) -> Option<u16> {
    match scheme.to_ascii_lowercase().as_str() { "http" | "ws" => Some(80), "https" | "wss" => Some(443), _ => None }
}

/// Whether the source expression `source` takes in `url` (§6.7.2.8). `own` is the URL of the
/// policy. After a redirect paths do not count: they would tell where it led.
pub(crate) fn matches_source(source: &str, url: &Url, own: &Url, redirected: bool) -> bool {
    let own_origin = own.origin();
    if source == "*" { return matches!(url.scheme(), "http" | "https" | "ws" | "wss") || url.scheme() == own.scheme(); }
    if source.eq_ignore_ascii_case("'self'") {
        let (Origin::Tuple { scheme, host, port }, Origin::Tuple { scheme: to, host: to_host, port: to_port }) = (&own_origin, &url.origin()) else { return false };
        let self_scheme = matches_scheme(scheme, to)
            || (scheme == "http" && matches!(to.as_str(), "ws" | "wss"))
            || (scheme == "https" && to == "wss");
        return host == to_host && (scheme == to && port == to_port || self_scheme
            && (port == to_port || default_port(scheme) == Some(*port) && default_port(to) == Some(*to_port)));
    }
    if let Some(scheme) = source.strip_suffix(':').filter(|s| is_scheme(s)) { return matches_scheme(scheme, url.scheme()); }
    if source.starts_with('\'') { return false; }
    let (scheme, rest) = match source.split_once("://") { Some((s, rest)) => (Some(s), rest), None => (None, source) };
    if !scheme.map_or_else(|| matches_scheme(own.scheme(), url.scheme()), |s| is_scheme(s) && matches_scheme(s, url.scheme())) { return false; }
    let (authority, path) = rest.find('/').map_or((rest, ""), |at| rest.split_at(at));
    let (host, port) = match authority.rsplit_once(':').filter(|(h, _)| !h.starts_with('[') || h.ends_with(']')) {
        Some((host, port)) => (host, Some(port)),
        None => (authority, None),
    };
    let Some(to_host) = url.host().map(ToString::to_string) else { return false };
    let host_matches = match host.strip_prefix('*') {
        Some("") => true,
        Some(suffix) => suffix.starts_with('.') && to_host.len() > suffix.len() && to_host.to_ascii_lowercase().ends_with(&suffix.to_ascii_lowercase()),
        None => host.eq_ignore_ascii_case(&to_host),
    };
    let to_port = url.effective_port();
    let port_matches = match port {
        Some("*") => true,
        None => to_port == default_port(url.scheme()),
        Some(port) => port.parse::<u16>().is_ok_and(|p| Some(p) == to_port || p == 80 && to_port == Some(443) && default_port(url.scheme()) == Some(443)),
    };
    host_matches && port_matches && (redirected || matches_path(path, url.path()))
}

fn is_scheme(text: &str) -> bool {
    text.starts_with(|c: char| c.is_ascii_alphabetic()) && text.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
}

/// Whether the path of a source takes in that of a URL: all below it when it ends in `/`, else
/// itself alone (§6.7.2.12).
fn matches_path(source: &str, path: &str) -> bool {
    if source.is_empty() || source == "/" && path.is_empty() { return true; }
    let exact = !source.ends_with('/');
    let mut pieces: Vec<&str> = source.split('/').collect();
    let mut to = path.split('/');
    if !exact { pieces.pop(); }
    let decode = |s: &str| makepad_web_net::url::percent_decode_bytes(s);
    pieces.into_iter().all(|piece| to.next().is_some_and(|t| decode(piece) == decode(t))) && (to.next().is_none() == exact)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csp_source_matching_invariants() {
        let https_own = Url::parse("https://home.test/app/").unwrap();
        let http_own = Url::parse("http://home.test/app/").unwrap();
        // 'self' allows ws/wss upgrades per CSP3 §6.7.2.8, while explicit wss: does not match https:.
        assert!(matches_source("'self'", &Url::parse("wss://home.test/sock").unwrap(), &https_own, false));
        assert!(matches_source("'self'", &Url::parse("ws://home.test/sock").unwrap(), &http_own, false));
        assert!(matches_source("'self'", &Url::parse("wss://home.test/sock").unwrap(), &http_own, false));
        assert!(!matches_source("wss://home.test", &Url::parse("https://home.test/a").unwrap(), &https_own, false));
        assert!(!matches_source("ws://home.test", &Url::parse("http://home.test/a").unwrap(), &http_own, false));
        // Port 80 -> 443 upgrade requires a 443-default scheme (https/wss), never http://host:443.
        assert!(!matches_source("http://home.test:80", &Url::parse("http://home.test:443/a").unwrap(), &http_own, false));
        assert!(matches_source("http://home.test:80", &Url::parse("https://home.test:443/a").unwrap(), &http_own, false));
        // Directory prefix "/lib/" must match "/lib/a.js" and "/lib/" but never "/lib".
        assert!(!matches_path("/lib/", "/lib"));
        assert!(matches_path("/lib/", "/lib/"));
        assert!(matches_path("/lib/", "/lib/a.js"));
        assert!(matches_path("/lib", "/lib"));
        assert!(!matches_path("/lib", "/lib/a.js"));
    }
}
