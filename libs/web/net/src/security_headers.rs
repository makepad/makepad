#![forbid(unsafe_code)]
//! HTTP embedding and cross-origin isolation security headers:
//! - `X-Frame-Options` (RFC 7034 / HTML §7.5.3)
//! - `Content-Security-Policy` `frame-ancestors` (CSP3 §6.3.1, §7.7.1)
//! - `Cross-Origin-Opener-Policy` (HTML §7.5.5)
//! - `Cross-Origin-Embedder-Policy` (HTML §7.5.4)
//! - `Cross-Origin-Resource-Policy` (Fetch §4.9.1)
//! - `Permissions-Policy` (Permissions Policy §9)

use crate::client::is_potentially_trustworthy;
use crate::cors::RequestMode;
use crate::http::values;
use crate::origin::Origin;
use crate::url::default_port;
use crate::Url;
use makepad_compact_str::CompactStr;

/// A response's declared policy. A missing declaration and an empty allowlist
/// are distinct: only the former leaves the feature's default in effect.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PermissionsPolicy {
    declarations: std::collections::BTreeMap<String, Vec<AllowedOrigin>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum AllowedOrigin {
    Any,
    SelfOrigin,
    Scheme(String),
    Host { scheme: String, host: String, port: Option<PortMatch> },
}

impl AllowedOrigin {
    fn parse(source: &str) -> Option<Self> {
        if source.bytes().any(|b| b.is_ascii_whitespace()) { return None; }
        if let Some(scheme) = source.strip_suffix(':') {
            let scheme = scheme.to_ascii_lowercase();
            return default_port(&scheme).map(|_| Self::Scheme(scheme));
        }
        let (scheme, authority) = source.split_once("://")?;
        let scheme = scheme.to_ascii_lowercase();
        default_port(&scheme)?;
        let authority = authority.strip_suffix('/').unwrap_or(authority);
        if authority.contains(['@', '?', '#', '\\', '/']) { return None; }
        let (host, port) = match authority.rsplit_once(':') {
            Some((host, port)) if !authority.ends_with(']') => (host, Some(parse_port_match(port)?)),
            _ => (authority, None),
        };
        let host = if host == "*" { "*".into() } else {
            let base = host.strip_prefix("*.").unwrap_or(host);
            if base.contains('*') || base.is_empty() { return None; }
            let parsed = Url::parse(&format!("{scheme}://{base}")).ok()?.host()?.to_string();
            if parsed.contains('*') { return None; }
            if host.starts_with("*.") { format!("*.{parsed}") } else { parsed }
        };
        Some(Self::Host { scheme, host, port })
    }

    fn matches(&self, origin: &Origin, target: &Origin) -> bool {
        match (self, target) {
            (Self::Any, _) => true,
            (Self::SelfOrigin, _) => origin.same_origin(target),
            (Self::Scheme(scheme), Origin::Tuple { scheme: s, .. }) => s == scheme,
            (Self::Host { scheme, host, port }, Origin::Tuple { scheme: s, host: h, port: p }) => {
                if s != scheme { return false; }
                let host_ok = if let Some(suffix) = host.strip_prefix("*.") {
                    h.strip_suffix(suffix).is_some_and(|prefix| prefix.len() > 1 && prefix.ends_with('.'))
                } else { host == "*" || h == host };
                host_ok && match port {
                    None => default_port(scheme) == Some(*p),
                    Some(PortMatch::Any) => true,
                    Some(PortMatch::Exact(value)) => value == p,
                }
            }
            _ => false,
        }
    }
}

impl PermissionsPolicy {
    pub fn is_empty(&self) -> bool { self.declarations.is_empty() }

    /// Parse the combined structured dictionary, ignoring unknown allowlist items.
    /// Resolve `self` against the document at use time, including in an opaque sandbox.
    pub fn from_headers(headers: &[(CompactStr, CompactStr)]) -> Self {
        use crate::structured::{dictionary, Item, Member};
        let Some(members) = dictionary(headers, "permissions-policy") else { return Self::default() };
        let mut policy = Self::default();
        for (feature, member) in members {
            let items = match member {
                Member::Item(item @ Item::Token(_)) => vec![item],
                Member::Item(_) => Vec::new(),
                Member::List(items) => items,
            };
            let mut list = Vec::new();
            for item in items {
                match item {
                    Item::Token(t) if t == "*" => {
                        list.clear();
                        list.push(AllowedOrigin::Any);
                        break;
                    }
                    Item::Token(t) if t == "self" => list.push(AllowedOrigin::SelfOrigin),
                    Item::String(s) => list.extend(AllowedOrigin::parse(&s)),
                    _ => {}
                }
            }
            policy.declarations.insert(feature, list);
        }
        policy
    }

    pub fn allows(&self, feature: &str, origin: &Origin, target: &Origin) -> Option<bool> {
        self.declarations.get(feature).map(|list| list.iter().any(|entry| entry.matches(origin, target)))
    }

    pub fn allowlist(&self, feature: &str, origin: &Origin) -> Option<Vec<String>> {
        let mut values: Vec<_> = self.declarations.get(feature)?.iter().map(|entry| match entry {
            AllowedOrigin::Any => "*".to_owned(),
            AllowedOrigin::SelfOrigin => origin.to_string(),
            AllowedOrigin::Scheme(scheme) => format!("{scheme}:"),
            AllowedOrigin::Host { scheme, host, port } => match port {
                None => format!("{scheme}://{host}"),
                Some(PortMatch::Exact(p)) => format!("{scheme}://{host}:{p}"),
                Some(PortMatch::Any) => format!("{scheme}://{host}:*"),
            },
        }).collect();
        values.sort();
        values.dedup();
        Some(values)
    }
}

/// Parsed `X-Frame-Options` policy (HTML §7.5.3).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum XFrameOptions {
    #[default]
    None,
    Deny,
    SameOrigin,
}

impl XFrameOptions {
    /// Parses all `X-Frame-Options` header fields on a response.
    /// Per HTML §7.5.3, comma-separated values across all headers are checked;
    /// `DENY` wins outright. Unrecognised values by themselves are ignored,
    /// but mixed with `SAMEORIGIN` they deny embedding.
    pub fn from_headers(headers: &[(CompactStr, CompactStr)]) -> Self {
        let mut same_origin = false;
        let mut invalid = false;
        for part in values(headers, "x-frame-options").flat_map(|v| v.split(',')) {
            let token = part.trim_matches([' ', '\t']);
            if token.eq_ignore_ascii_case("deny") {
                return Self::Deny;
            } else if token.eq_ignore_ascii_case("sameorigin") {
                same_origin = true;
            } else if !token.is_empty() {
                invalid = true;
            }
        }
        match (same_origin, invalid) {
            (true, true) => Self::Deny,
            (true, false) => Self::SameOrigin,
            (false, _) => Self::None,
        }
    }

    /// True when `doc_origin` may be embedded inside the given chain of ancestor origins.
    pub fn allows(self, doc_origin: &Origin, ancestor_origins: &[Origin]) -> bool {
        self.allows_origins(doc_origin, ancestor_origins.iter())
    }

    fn allows_origins<'a>(self, doc_origin: &Origin, mut ancestors: impl Iterator<Item = &'a Origin>) -> bool {
        match self {
            Self::None => true,
            Self::Deny => false,
            Self::SameOrigin => ancestors.all(|a| a.same_origin(doc_origin)),
        }
    }
}

/// One source expression inside a CSP `frame-ancestors` directive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FrameAncestorSource {
    None,
    SelfOrigin,
    Wildcard,
    Scheme(String),
    Host {
        scheme: Option<String>,
        host: String,
        subdomain_wildcard: bool,
        port: Option<PortMatch>,
        path: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PortMatch {
    Any,
    Exact(u16),
}

/// All `frame-ancestors` directives across every `Content-Security-Policy` header
/// on a response (CSP3 §6.3.1: every policy with `frame-ancestors` must allow all ancestors).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CspFrameAncestors {
    /// Each inner `Vec` is one `frame-ancestors` source list. Empty outer `Vec` means
    /// no `frame-ancestors` directive was present (so `X-Frame-Options` remains active).
    pub directives: Vec<Vec<FrameAncestorSource>>,
}

impl CspFrameAncestors {
    pub fn is_present(&self) -> bool {
        !self.directives.is_empty()
    }

    /// Parses every `Content-Security-Policy` header on a response for `frame-ancestors`.
    pub fn from_headers(headers: &[(CompactStr, CompactStr)]) -> Self {
        let mut directives = Vec::new();
        for policy in values(headers, "content-security-policy").flat_map(|v| v.split(',')) {
            // CSP3 §2.2.1: only the first such directive in each policy applies.
            for dir in policy.split(';') {
                let mut tokens = dir.split_ascii_whitespace();
                if tokens.next().is_some_and(|name| name.eq_ignore_ascii_case("frame-ancestors")) {
                    directives.push(tokens.filter_map(parse_source_expr).collect());
                    break;
                }
            }
        }
        Self { directives }
    }

    /// True when every ancestor `(url, origin)` satisfies every `frame-ancestors` directive.
    pub fn allows(&self, doc_url: &Url, doc_origin: &Origin, ancestors: &[(Url, Origin)]) -> bool {
        self.directives.iter().all(|sources| {
            // Both the empty list and a list of only 'none' block every embedding.
            sources.iter().any(|src| !matches!(src, FrameAncestorSource::None))
                && ancestors.iter().all(|(url, origin)| {
                    sources.iter().any(|src| source_matches(src, doc_url, doc_origin, url, origin))
                })
        })
    }
}

fn parse_source_expr(raw: &str) -> Option<FrameAncestorSource> {
    let token = raw.trim();
    if token.is_empty() {
        return None;
    }
    if token.eq_ignore_ascii_case("'none'") {
        return Some(FrameAncestorSource::None);
    }
    if token.eq_ignore_ascii_case("'self'") {
        return Some(FrameAncestorSource::SelfOrigin);
    }
    if token == "*" {
        return Some(FrameAncestorSource::Wildcard);
    }
    // Scheme source: e.g. `https:`, `http:`, `data:`
    if let Some(scheme) = token.strip_suffix(':') {
        if !scheme.is_empty()
            && scheme.bytes().enumerate().all(|(i, b)| {
                if i == 0 {
                    b.is_ascii_alphabetic()
                } else {
                    b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.')
                }
            })
        {
            return Some(FrameAncestorSource::Scheme(scheme.to_ascii_lowercase()));
        }
        return None;
    }
    // Ignore quoted non-frame-ancestor keywords.
    if token.starts_with('\'') && token.ends_with('\'') {
        return None;
    }
    // Host source: `[scheme://][*.]host[:port][/path]`
    let (scheme, rest) = if let Some((s, r)) = token.split_once("://") {
        if s.is_empty() {
            return None;
        }
        (Some(s.to_ascii_lowercase()), r)
    } else {
        (None, token)
    };
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], Some(rest[idx..].to_owned())),
        None => (rest, None),
    };
    if authority.is_empty() {
        return None;
    }
    let (host_part, port) = if authority.starts_with('[') {
        let close = authority.find(']')?;
        let (host, tail) = authority.split_at(close + 1);
        let port = if tail.is_empty() { None } else { Some(parse_port_match(tail.strip_prefix(':')?)?) };
        (host, port)
    } else if let Some((host, port)) = authority.rsplit_once(':') {
        (host, Some(parse_port_match(port)?))
    } else {
        (authority, None)
    };
    let wildcard = host_part.strip_prefix("*.");
    let host = wildcard.unwrap_or(host_part);
    if host.is_empty() || host.contains('*') {
        return None;
    }
    Some(FrameAncestorSource::Host {
        scheme,
        host: host.to_ascii_lowercase(),
        subdomain_wildcard: wildcard.is_some(),
        port,
        path,
    })
}

fn parse_port_match(raw: &str) -> Option<PortMatch> {
    if raw == "*" { Some(PortMatch::Any) } else { raw.parse().ok().map(PortMatch::Exact) }
}

fn scheme_matches(expr_scheme: &str, url_scheme: &str) -> bool {
    // CSP3 §6.7.2.2: `http:` matches `https:`, `ws:` matches `wss:`.
    expr_scheme.eq_ignore_ascii_case(url_scheme)
        || expr_scheme.eq_ignore_ascii_case("http") && url_scheme.eq_ignore_ascii_case("https")
        || expr_scheme.eq_ignore_ascii_case("ws") && url_scheme.eq_ignore_ascii_case("wss")
}

fn source_matches(
    src: &FrameAncestorSource,
    doc_url: &Url,
    doc_origin: &Origin,
    anc_url: &Url,
    anc_origin: &Origin,
) -> bool {
    match src {
        FrameAncestorSource::None => false,
        FrameAncestorSource::SelfOrigin => anc_origin.same_origin(doc_origin),
        FrameAncestorSource::Wildcard => {
            matches!(anc_url.scheme(), "http" | "https" | "ws" | "wss")
                || anc_url.scheme().eq_ignore_ascii_case(doc_url.scheme())
        }
        FrameAncestorSource::Scheme(s) => scheme_matches(s, anc_url.scheme()),
        FrameAncestorSource::Host {
            scheme,
            host,
            subdomain_wildcard,
            port,
            path,
        } => {
            let expected_scheme = scheme.as_deref().unwrap_or(doc_url.scheme());
            if !scheme_matches(expected_scheme, anc_url.scheme()) {
                return false;
            }
            let Some(anc_host) = anc_url.host() else { return false };
            let mut anc_host = anc_host.to_string();
            anc_host.make_ascii_lowercase();
            let host_ok = if *subdomain_wildcard {
                anc_host.len() > host.len() + 1
                    && anc_host.ends_with(host.as_str())
                    && anc_host.as_bytes()[anc_host.len() - host.len() - 1] == b'.'
            } else {
                anc_host == *host
            };
            if !host_ok {
                return false;
            }
            let anc_port = anc_url.effective_port();
            let port_ok = match port {
                Some(PortMatch::Any) => true,
                Some(PortMatch::Exact(p)) => anc_port == Some(*p),
                None => anc_port == default_port(anc_url.scheme()) || anc_port == default_port(expected_scheme),
            };
            port_ok && match path.as_deref() {
                None => true,
                Some(p) if p.ends_with('/') => anc_url.path().starts_with(p),
                Some(p) => anc_url.path() == p,
            }
        }
    }
}

/// Evaluates whether an embedded document with `csp` and `xfo` may be committed inside
/// `ancestors`. Per CSP3 §7.7.1, an explicit `frame-ancestors` directive overrides `X-Frame-Options`.
pub fn check_frame_embedding(
    csp: &CspFrameAncestors,
    xfo: XFrameOptions,
    doc_url: &Url,
    doc_origin: &Origin,
    ancestors: &[(Url, Origin)],
) -> bool {
    if csp.is_present() {
        return csp.allows(doc_url, doc_origin, ancestors);
    }
    xfo.allows_origins(doc_origin, ancestors.iter().map(|(_, origin)| origin))
}

// COOP and COEP take the last field, including an unrecognised value.
// Parameters after the policy token do not change it.
fn isolation_policy<'a>(headers: &'a [(CompactStr, CompactStr)], url: &Url, name: &'static str) -> Option<&'a str> {
    if !is_potentially_trustworthy(url) && url.scheme() != "file" { return None; }
    let field = values(headers, name).next_back()?;
    Some(field.split(';').next()?.trim_end_matches([' ', '\t']))
}

/// Parsed `Cross-Origin-Opener-Policy` (HTML §7.5.5).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CrossOriginOpenerPolicy {
    #[default]
    UnsafeNone,
    SameOriginAllowPopups,
    SameOrigin,
    NoopenerAllowPopups,
}

impl CrossOriginOpenerPolicy {
    /// Parses `Cross-Origin-Opener-Policy` on a document response.
    /// Non-trustworthy URLs ignore COOP per HTML §7.5.5.
    pub fn from_headers(headers: &[(CompactStr, CompactStr)], url: &Url) -> Self {
        match isolation_policy(headers, url, "cross-origin-opener-policy") {
            Some("same-origin") => Self::SameOrigin,
            Some("same-origin-allow-popups") => Self::SameOriginAllowPopups,
            Some("noopener-allow-popups") => Self::NoopenerAllowPopups,
            _ => Self::UnsafeNone,
        }
    }
}

/// Parsed `Cross-Origin-Embedder-Policy` (HTML §7.5.4).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CrossOriginEmbedderPolicy {
    #[default]
    UnsafeNone,
    RequireCorp,
    Credentialless,
}

impl CrossOriginEmbedderPolicy {
    /// Parses `Cross-Origin-Embedder-Policy` on a document response.
    pub fn from_headers(headers: &[(CompactStr, CompactStr)], url: &Url) -> Self {
        match isolation_policy(headers, url, "cross-origin-embedder-policy") {
            Some("require-corp") => Self::RequireCorp,
            Some("credentialless") => Self::Credentialless,
            _ => Self::UnsafeNone,
        }
    }

    pub fn is_isolated(self) -> bool {
        matches!(self, Self::RequireCorp | Self::Credentialless)
    }
}

/// Parsed `Cross-Origin-Resource-Policy` (Fetch §4.9.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CrossOriginResourcePolicy {
    SameOrigin,
    SameSite,
    CrossOrigin,
}

impl CrossOriginResourcePolicy {
    /// Parses `Cross-Origin-Resource-Policy` from response headers (Fetch §4.9.1).
    pub fn from_headers(headers: &[(CompactStr, CompactStr)]) -> Option<Self> {
        match values(headers, "cross-origin-resource-policy").next_back()? {
            "same-origin" => Some(Self::SameOrigin),
            "same-site" => Some(Self::SameSite),
            "cross-origin" => Some(Self::CrossOrigin),
            _ => None,
        }
    }
}

/// Enforces `Cross-Origin-Resource-Policy` + `Cross-Origin-Embedder-Policy` (Fetch §4.9.1).
/// Returns `true` if the response is allowed, `false` if it must be blocked as a network error.
pub fn check_corp(
    response_corp: Option<CrossOriginResourcePolicy>,
    embedder_policy: CrossOriginEmbedderPolicy,
    request_mode: RequestMode,
    for_navigation: bool,
    request_origin: &Origin,
    response_origin: &Origin,
    same_site: bool,
) -> bool {
    // CORS mode responses have already validated explicit `Access-Control-Allow-Origin`.
    if request_mode == RequestMode::Cors {
        return true;
    }
    // Same-origin responses always satisfy CORP.
    if request_origin.same_origin(response_origin) {
        return true;
    }
    match response_corp {
        None => match embedder_policy {
            CrossOriginEmbedderPolicy::RequireCorp => false,
            // Under COEP `credentialless` a no-cors subresource without explicit
            // CORP was fetched without credentials. A navigation still needs CORP.
            CrossOriginEmbedderPolicy::Credentialless => !for_navigation,
            CrossOriginEmbedderPolicy::UnsafeNone => true,
        },
        Some(CrossOriginResourcePolicy::CrossOrigin) => true,
        Some(CrossOriginResourcePolicy::SameOrigin) => false,
        Some(CrossOriginResourcePolicy::SameSite) => {
            // Fetch §4.9.1 step 13: an HTTPS response is not same-site with an HTTP requester.
            let resp_https = matches!(response_origin, Origin::Tuple { scheme, .. } if scheme == "https");
            let req_https = matches!(request_origin, Origin::Tuple { scheme, .. } if scheme == "https");
            same_site && !(resp_https && !req_https)
        }
    }
}

/// Checks whether an iframe navigation response adheres to its parent document's COEP
/// (HTML §7.5.4 "check a navigation response's adherence to its embedder policy").
pub fn check_iframe_coep_adherence(
    parent_coep: CrossOriginEmbedderPolicy,
    child_coep: CrossOriginEmbedderPolicy,
    child_corp: Option<CrossOriginResourcePolicy>,
    parent_origin: &Origin,
    child_origin: &Origin,
    same_site: bool,
) -> bool {
    // HTML checks a navigation's CORP only for an isolating embedder.
    // A no-cors subresource still goes through Fetch's ordinary CORP check.
    let compatible = match parent_coep {
        CrossOriginEmbedderPolicy::UnsafeNone => return true,
        CrossOriginEmbedderPolicy::RequireCorp => child_coep.is_isolated(),
        CrossOriginEmbedderPolicy::Credentialless => child_coep.is_isolated() || parent_origin.same_origin(child_origin),
    };
    compatible && check_corp(child_corp, parent_coep, RequestMode::Navigate, true, parent_origin, child_origin, same_site)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hdrs(pairs: &[(&str, &str)]) -> crate::Headers {
        pairs.iter().map(|(k, v)| ((*k).into(), (*v).into())).collect()
    }

    fn u(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    #[test]
    fn permissions_policy_keeps_empty_rules_and_limits_wildcards_to_subdomains() {
        let policy = PermissionsPolicy::from_headers(&hdrs(&[
            ("Permissions-Policy", "camera=*, geolocation=()"),
            ("permissions-policy", r#"camera=(self "https://*.example.test:8443" "https://*.*.invalid.test"), ch-dpr=*"#),
        ]));
        let origin = Origin::opaque();
        let allows = |s: &str| policy.allows("camera", &origin, &u(s).origin());
        assert_eq!(policy.allows("camera", &origin, &origin), Some(true));
        assert_eq!(policy.allows("camera", &origin, &Origin::opaque()), Some(false));
        assert_eq!(allows("https://a.example.test:8443"), Some(true));
        for denied in ["https://example.test:8443", "https://otherexample.test:8443", "http://a.example.test:8443", "https://a.example.test"] {
            assert_eq!(allows(denied), Some(false));
        }
        assert_eq!(policy.allowlist("camera", &origin).unwrap(), ["https://*.example.test:8443", "null"]);
        assert_eq!(policy.allows("microphone", &origin, &origin), None);
        assert_eq!(policy.allows("geolocation", &origin, &origin), Some(false));
        assert_eq!(policy.allows("ch-dpr", &origin, &Origin::opaque()), Some(true));
        let invalid = PermissionsPolicy::from_headers(&hdrs(&[("Permissions-Policy", "camera=(), fullscreen=self *")]));
        assert_eq!(invalid, PermissionsPolicy::default());
    }

    #[test]
    fn permissions_sources_distinguish_host_port_and_scheme_scope() {
        let policy = PermissionsPolicy::from_headers(&hdrs(&[
            ("Permissions-Policy", r#"camera=("https://*:8443"), microphone=("https://media.test:*"), autoplay=("https:")"#),
        ]));
        let origin = u("https://media.test").origin();
        let other = u("https://other.test:8443").origin();
        for (name, source, own, remote) in [
            ("camera", "https://*:8443", false, true),
            ("microphone", "https://media.test:*", true, false),
            ("autoplay", "https:", true, true),
        ] {
            assert_eq!(policy.allowlist(name, &origin).unwrap(), [source]);
            assert_eq!(policy.allows(name, &origin, &origin), Some(own));
            assert_eq!(policy.allows(name, &origin, &other), Some(remote));
            assert_eq!(policy.allows(name, &origin, &u("http://media.test:8443").origin()), Some(false));
            assert_eq!(policy.allows(name, &origin, &Origin::opaque()), Some(false));
        }
    }

    #[test]
    fn xfo_deny_and_sameorigin_check_full_ancestor_chain() {
        let doc = u("https://a.test/frame").origin();
        let a = u("https://a.test/").origin();
        let b = u("https://b.test/").origin();

        assert_eq!(XFrameOptions::from_headers(&hdrs(&[("X-Frame-Options", "DENY")])), XFrameOptions::Deny);
        assert!(!XFrameOptions::Deny.allows(&doc, &[a.clone()]));
        assert_eq!(XFrameOptions::from_headers(&hdrs(&[("X-Frame-Options", "sameorigin")])), XFrameOptions::SameOrigin);
        assert!(XFrameOptions::SameOrigin.allows(&doc, &[a.clone()]));
        assert!(!XFrameOptions::SameOrigin.allows(&doc, &[a.clone(), b.clone()]), "nested cross-origin top ancestor blocks SAMEORIGIN");
    }

    #[test]
    fn csp_frame_ancestors_parsing_and_xfo_override() {
        let doc_url = u("https://child.test/embed");
        let doc_origin = doc_url.origin();
        let parent_ok = (u("https://app.example.test/page"), u("https://app.example.test/page").origin());
        let parent_bad = (u("https://evil.test/"), u("https://evil.test/").origin());

        let h_none = hdrs(&[("Content-Security-Policy", "default-src 'self'; frame-ancestors 'none'")]);
        let csp_none = CspFrameAncestors::from_headers(&h_none);
        assert!(csp_none.is_present());
        assert!(!check_frame_embedding(&csp_none, XFrameOptions::None, &doc_url, &doc_origin, &[parent_ok.clone()]));

        // `frame-ancestors` overrides X-Frame-Options: DENY per CSP3 §7.7.1.
        let h_override = hdrs(&[
            ("X-Frame-Options", "DENY"),
            ("Content-Security-Policy", "frame-ancestors https://*.example.test 'self'"),
        ]);
        let csp_ov = CspFrameAncestors::from_headers(&h_override);
        let xfo_ov = XFrameOptions::from_headers(&h_override);
        assert!(check_frame_embedding(&csp_ov, xfo_ov, &doc_url, &doc_origin, &[parent_ok.clone()]));
        assert!(!check_frame_embedding(&csp_ov, xfo_ov, &doc_url, &doc_origin, &[parent_bad.clone()]));
        // Multiple CSP headers intersect.
        let h_multi = hdrs(&[
            ("Content-Security-Policy", "frame-ancestors https://*.example.test"),
            ("Content-Security-Policy", "frame-ancestors 'self'"),
        ]);
        let csp_multi = CspFrameAncestors::from_headers(&h_multi);
        assert!(!check_frame_embedding(&csp_multi, XFrameOptions::None, &doc_url, &doc_origin, &[parent_ok]));
    }

    #[test]
    fn repeated_policy_fields_keep_their_own_precedence() {
        let url = u("https://a.example.test/");
        let headers = hdrs(&[
            ("Cross-Origin-Opener-Policy", "same-origin"),
            ("cross-origin-opener-policy", "other"),
            ("Cross-Origin-Embedder-Policy", "require-corp"),
            ("cross-origin-embedder-policy", "\tcredentialless \t; report-to=\"ep\""),
            ("Cross-Origin-Resource-Policy", "same-site"),
            ("cross-origin-resource-policy", "cross-origin; other"),
            ("X-Frame-Options", "sameorigin"),
            ("x-frame-options", ", legacy"),
            ("Content-Security-Policy", "frame-ancestors *; frame-ancestors 'none', frame-ancestors"),
        ]);
        assert_eq!(CrossOriginOpenerPolicy::from_headers(&headers, &url), CrossOriginOpenerPolicy::UnsafeNone);
        assert_eq!(CrossOriginEmbedderPolicy::from_headers(&headers, &url), CrossOriginEmbedderPolicy::Credentialless);
        assert_eq!(CrossOriginResourcePolicy::from_headers(&headers), None);
        assert_eq!(XFrameOptions::from_headers(&headers), XFrameOptions::Deny);
        let csp = CspFrameAncestors::from_headers(&headers);
        assert_eq!(csp.directives, [vec![FrameAncestorSource::Wildcard], vec![]]);
        assert!(!csp.allows(&url, &url.origin(), &[]));
    }

    #[test]
    fn coop_coep_corp_enforcement() {
        let https_a = u("https://a.example.test/");
        let https_sub = u("https://cdn.example.test/img.png");
        let https_other = u("https://other.test/img.png");
        let http_a = u("http://a.example.test/");

        assert_eq!(
            CrossOriginOpenerPolicy::from_headers(&hdrs(&[("Cross-Origin-Opener-Policy", "same-origin; report-to=\"ep\"")]), &https_a),
            CrossOriginOpenerPolicy::SameOrigin
        );
        // Plain HTTP ignores COOP/COEP.
        assert_eq!(
            CrossOriginOpenerPolicy::from_headers(&hdrs(&[("Cross-Origin-Opener-Policy", "same-origin")]), &http_a),
            CrossOriginOpenerPolicy::UnsafeNone
        );
        assert_eq!(
            CrossOriginEmbedderPolicy::from_headers(&hdrs(&[("Cross-Origin-Embedder-Policy", "require-corp")]), &https_a),
            CrossOriginEmbedderPolicy::RequireCorp
        );
        assert_eq!(
            CrossOriginEmbedderPolicy::from_headers(&hdrs(&[("Cross-Origin-Embedder-Policy", "credentialless")]), &https_a),
            CrossOriginEmbedderPolicy::Credentialless
        );

        let oa = https_a.origin();
        let osub = https_sub.origin();
        let oother = https_other.origin();

        // Explicit CORP: same-origin blocks cross-origin even under COEP: unsafe-none.
        assert!(!check_corp(Some(CrossOriginResourcePolicy::SameOrigin), CrossOriginEmbedderPolicy::UnsafeNone, RequestMode::NoCors, false, &oa, &oother, false));
        assert!(check_iframe_coep_adherence(CrossOriginEmbedderPolicy::UnsafeNone, CrossOriginEmbedderPolicy::UnsafeNone,
            Some(CrossOriginResourcePolicy::SameOrigin), &oa, &oother, false));
        assert!(!check_iframe_coep_adherence(CrossOriginEmbedderPolicy::RequireCorp, CrossOriginEmbedderPolicy::RequireCorp,
            Some(CrossOriginResourcePolicy::SameOrigin), &oa, &oother, false));
        // Under COEP: require-corp, missing CORP blocks cross-origin no-cors, CORP: cross-origin allows it.
        assert!(!check_corp(None, CrossOriginEmbedderPolicy::RequireCorp, RequestMode::NoCors, false, &oa, &oother, false));
        assert!(check_corp(Some(CrossOriginResourcePolicy::CrossOrigin), CrossOriginEmbedderPolicy::RequireCorp, RequestMode::NoCors, false, &oa, &oother, false));
        // CORP: same-site allows same-site subdomain but blocks cross-site.
        assert!(check_corp(Some(CrossOriginResourcePolicy::SameSite), CrossOriginEmbedderPolicy::RequireCorp, RequestMode::NoCors, false, &oa, &osub, true));
        assert!(!check_corp(Some(CrossOriginResourcePolicy::SameSite), CrossOriginEmbedderPolicy::RequireCorp, RequestMode::NoCors, false, &oa, &oother, false));
        // Under COEP: credentialless, missing CORP on no-cors subresource is allowed (fetched without credentials).
        assert!(check_corp(None, CrossOriginEmbedderPolicy::Credentialless, RequestMode::NoCors, false, &oa, &oother, false));
        // CORS mode bypasses CORP (already checked ACAO).
        assert!(check_corp(None, CrossOriginEmbedderPolicy::RequireCorp, RequestMode::Cors, false, &oa, &oother, false));
    }
}

/// Preloaded HTTPS-only registries. A dynamic max-age=0 cannot remove
/// registry policy. Match labels, never an arbitrary string suffix.
pub(crate) fn preloaded(host: &str) -> bool {
    let host = host.strip_suffix('.').unwrap_or(host);
    let last = host.rsplit('.').next().unwrap_or("");
    ["app", "dev", "page"].iter().any(|tld| last.eq_ignore_ascii_case(tld))
}

impl crate::HstsStore {
    /// Resolve a navigation before choosing its site thread. The persisted
    /// rules still run on the network worker for every redirect.
    pub fn preload_upgrade(url: &Url) -> Option<Url> {
        let crate::Host::Domain(host) = url.host()? else { return None };
        if !preloaded(host) { return None; }
        let scheme = match url.scheme() { "http" => "https", "ws" => "wss", _ => return None };
        let mut next = url.clone();
        next.set_protocol(scheme).then_some(next)
    }
}

/// Storage Access decisions are scoped to a profile, top-level site and
/// requesting origin. A partitioned cookie never grants unpartitioned access.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum StorageAccess { Prompt, Granted, Denied }

#[derive(Default)]
pub struct StorageAccessPolicy {
    decisions: std::collections::HashMap<crate::origin::StoragePartition, StorageAccess>,
}

impl StorageAccessPolicy {
    pub fn permission(&self, key: &crate::origin::StoragePartition) -> StorageAccess {
        if crate::origin::SchemefulSite::from_origin(key.origin()).as_ref() == Some(key.top_site()) {
            return StorageAccess::Granted;
        }
        if !key.top_site().as_str().starts_with("https://")
            || !matches!(key.origin(), Origin::Tuple { scheme, .. } if scheme == "https") {
            return StorageAccess::Denied;
        }
        self.decisions.get(key).copied().unwrap_or(StorageAccess::Prompt)
    }

    /// The caller is the browser prompt owner, never the document.
    pub fn decide(&mut self, key: crate::origin::StoragePartition, decision: StorageAccess) {
        if decision == StorageAccess::Prompt { self.decisions.remove(&key); }
        else { self.decisions.insert(key, decision); }
    }

    pub fn allows_cookie(&self, key: &crate::origin::StoragePartition, cookie: &crate::CookieInfo) -> bool {
        match cookie.partition_key.as_deref() {
            Some(partition) => key.top_site().as_str() == partition,
            None => self.permission(key) == StorageAccess::Granted,
        }
    }
}

/// Chain evidence must be verified by the configured source. A raw OCSP
/// response or an SCT list alone is never evidence of validity.
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub enum CertificateStatus {
    #[default]
    Unknown,
    Valid,
    Revoked,
    Invalid,
}

#[derive(Default, Debug, Clone, Copy)]
pub struct VerifiedEvidence {
    pub ocsp: CertificateStatus,
    pub revocation_filter: CertificateStatus,
    pub distinct_ct_logs: usize,
}

#[derive(Default, Debug, Clone, Copy)]
pub struct CertificatePolicy {
    pub require_ocsp: bool,
    pub min_ct_logs: usize,
    pub allow_tls12: bool,
}

impl CertificatePolicy {
    pub fn accepts(&self, version: u16, must_staple: bool, evidence: VerifiedEvidence) -> bool {
        use CertificateStatus::*;
        (version == 0x0304 || (version == 0x0303 && self.allow_tls12))
            && !matches!(evidence.ocsp, Revoked | Invalid)
            && !matches!(evidence.revocation_filter, Revoked | Invalid)
            && (!(must_staple || self.require_ocsp) || evidence.ocsp == Valid)
            && evidence.distinct_ct_logs >= self.min_ct_logs
    }
}

/// Installed once by the embedder before the first TLS connection. The
/// verifier sees the authenticated leaf first, followed by peer issuers.
pub trait CertificateVerifier: Send + Sync {
    fn verify(&self, chain: &[Vec<u8>], embedded_scts: Option<&[u8]>, stapled_ocsp: Option<&[u8]>) -> VerifiedEvidence;
}

pub struct BrowserPki {
    pub policy: CertificatePolicy,
    pub verifier: Option<Box<dyn CertificateVerifier>>,
}

static PKI: std::sync::OnceLock<BrowserPki> = std::sync::OnceLock::new();

impl BrowserPki {
    pub fn install(self) -> Result<(), Self> { PKI.set(self) }

    pub fn accepts_chain(&self, chain: &[Vec<u8>], scts: Option<&[u8]>, staple: Option<&[u8]>, must_staple: bool) -> bool {
        if chain.is_empty() || ((must_staple || self.policy.require_ocsp) && staple.is_none_or(<[u8]>::is_empty)) {
            return false;
        }
        let evidence = self.verifier.as_ref().map(|v| v.verify(chain, scts, staple)).unwrap_or_default();
        self.policy.accepts(0x0304, must_staple, evidence)
    }

    pub(crate) fn current() -> &'static Self {
        PKI.get_or_init(|| Self { policy: CertificatePolicy::default(), verifier: None })
    }
}

/// Connection pools, including TLS tickets, live under the typed top-site
/// and context namespace. Dropping this owner releases every partition.
#[derive(Default)]
pub struct PartitionedConnections {
    pools: std::sync::Mutex<std::collections::HashMap<crate::origin::TlsSessionNamespace, std::sync::Arc<crate::NetworkContext>>>,
}

impl PartitionedConnections {
    pub fn enter<R>(&self, scope: crate::origin::TlsSessionNamespace, f: impl FnOnce() -> R) -> R {
        let context = self.pools.lock().unwrap_or_else(|e| e.into_inner()).entry(scope).or_default().clone();
        context.enter(|| crate::tls_stream::with_ticket_scope(context.tickets.clone(), f))
    }
}

#[cfg(test)]
mod browser_policy_tests {
    use super::*;
    use crate::origin::StorageNamespace;

    #[test]
    fn preloads_are_label_bound_and_preserve_explicit_ports() {
        let upgrade = |s: &str| crate::HstsStore::preload_upgrade(&Url::parse(s).unwrap()).map(|u| u.as_str());
        assert_eq!(upgrade("http://x.dev:8080/a?q#x").as_deref(), Some("https://x.dev:8080/a?q#x"));
        assert_eq!(upgrade("ws://x.app:80/").as_deref(), Some("wss://x.app/"));
        assert_eq!(upgrade("http://otherdev/"), None);
        assert_eq!(upgrade("http://dev.test/"), None);
    }

    #[test]
    fn third_party_storage_needs_a_site_specific_grant() {
        let profile = StorageNamespace::transient();
        let top = Url::parse("https://top.test/").unwrap().origin();
        let frame = Url::parse("https://embedded.test/").unwrap();
        let key = profile.storage_partition(&top, &frame.origin()).unwrap();
        let mut jar = crate::CookieJar::default();
        for field in ["a=1; SameSite=None; Secure", "b=2; SameSite=None; Secure; Partitioned"] {
            assert!(jar.set_cookie_from_response(&frame, &top, field));
        }
        let cookies = jar.document_cookies(&frame, &top);
        assert_eq!(cookies.len(), 2);
        let mut policy = StorageAccessPolicy::default();
        assert_eq!(policy.permission(&key), StorageAccess::Prompt);
        let visible = |p: &StorageAccessPolicy| cookies.iter().filter(|c| p.allows_cookie(&key, c))
            .map(|c| c.name.as_str()).collect::<Vec<_>>();
        assert_eq!(visible(&policy), ["b"]);
        policy.decide(key.clone(), StorageAccess::Granted);
        assert_eq!(visible(&policy), ["a", "b"]);
        let other = StorageNamespace::transient().storage_partition(&top, &frame.origin()).unwrap();
        assert_eq!(policy.permission(&other), StorageAccess::Prompt);
        policy.decide(key.clone(), StorageAccess::Denied);
        assert_eq!(visible(&policy), ["b"]);
    }

    #[test]
    fn revocation_stapling_and_transparency_each_gate_acceptance() {
        use CertificateStatus::*;
        let mut policy = CertificatePolicy { min_ct_logs: 2, ..Default::default() };
        let good = VerifiedEvidence { ocsp: Valid, revocation_filter: Unknown, distinct_ct_logs: 2 };
        assert!(policy.accepts(0x0304, true, good));
        assert!(!policy.accepts(0x0304, true, VerifiedEvidence { ocsp: Unknown, ..good }));
        assert!(!policy.accepts(0x0304, false, VerifiedEvidence { ocsp: Invalid, ..good }));
        assert!(!policy.accepts(0x0304, false, VerifiedEvidence { revocation_filter: Revoked, ..good }));
        assert!(!policy.accepts(0x0304, true, VerifiedEvidence { distinct_ct_logs: 1, ..good }));
        assert!(!policy.accepts(0x0303, false, good));
        let pki = BrowserPki { policy, verifier: None };
        assert!(!pki.accepts_chain(&[vec![1]], Some(&[1, 2]), None, true));
        assert!(!pki.accepts_chain(&[vec![1]], Some(&[1, 2]), Some(&[1]), false));
        policy.allow_tls12 = true;
        assert!(policy.accepts(0x0303, false, good));
        assert!(!policy.accepts(0x0302, false, good));
    }

    #[test]
    fn resumption_ticket_is_consumed_only_inside_its_partition() {
        use makepad_os_net::tls13::{TlsClientConfig, TlsSessionKey, TlsSessionTicket, TlsCipherSuite};
        let profile = StorageNamespace::transient();
        let scopes = PartitionedConnections::default();
        let context = |ns: StorageNamespace, url: &str, id| {
            let scope = ns.tls_namespace(&Url::parse(url).unwrap().origin(), id).unwrap();
            scopes.enter(scope, crate::NetworkContext::current)
        };
        let key = TlsSessionKey::for_config("host.test", 443, &TlsClientConfig::webpki("host.test")).unwrap();
        context(profile, "https://a.test/", 1).tickets.put(key.clone(), TlsSessionTicket {
            ticket: vec![1, 2, 3], psk: makepad_os_net::tls13_verify::HashBuf::from_slice(&[42; 32]),
            suite: TlsCipherSuite::Aes128GcmSha256, age_add: 0, lifetime_secs: 300,
            received_at: std::time::Instant::now(), received_unix_ms: None, alpn: None,
        });
        for other in [context(profile, "https://b.test/", 1), context(profile, "https://a.test/", 2),
                      context(StorageNamespace::transient(), "https://a.test/", 1)] {
            assert!(other.tickets.take(&key).is_none());
        }
        let owner = context(profile, "https://a.test/", 1);
        assert_eq!(owner.tickets.take(&key).unwrap().ticket, [1, 2, 3]);
        assert!(owner.tickets.take(&key).is_none());
    }
}
