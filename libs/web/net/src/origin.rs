#![forbid(unsafe_code)]

use crate::url::default_port;
use makepad_compact_str::CompactStr;
use std::collections::HashSet;
use std::fmt;
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Origin {
    Tuple { scheme: CompactStr, host: CompactStr, port: u16 },
    Opaque(u64),
}
impl Origin {
    pub fn opaque() -> Self {
        // Every URL reserves an opaque origin. Draw entropy once per process,
        // keep the wire sentinel zero out of the sequence and never reuse a slot.
        static NEXT: AtomicU64 = AtomicU64::new(1);
        loop {
            let id = NEXT.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
                .expect("opaque origin space exhausted") ^ process_nonce();
            if id != 0 { return Self::Opaque(id); }
        }
    }
    pub fn same_origin(&self, other: &Self) -> bool {
        self == other
    }
    pub fn same_site(&self, other: &Self) -> bool {
        self.same_site_with(other, default_suffixes())
    }
    pub fn same_site_with(&self, other: &Self, suffixes: &PublicSuffixList) -> bool {
        match (self, other) {
            (
                Self::Tuple {
                    scheme: a, host: h, ..
                },
                Self::Tuple {
                    scheme: b, host: k, ..
                },
            ) => {
                a == b
                    && (h == k
                        || suffixes
                            .registrable(h)
                            .is_some_and(|d| Some(d) == suffixes.registrable(k)))
            }
            _ => self == other,
        }
    }
}

fn process_nonce() -> u64 {
    static NONCE: OnceLock<u64> = OnceLock::new();
    *NONCE.get_or_init(|| {
        let mut bytes = [0; 8];
        makepad_network::os_random(&mut bytes).expect("origin identity needs OS randomness");
        u64::from_ne_bytes(bytes)
    })
}

/// A browser-owned profile UUID. A profile without a stored UUID can use
/// the digest of its canonical root (moving that root changes the tag).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ProfileTag(pub u128);

impl ProfileTag {
    pub fn from_root(root: &std::path::Path) -> Self {
        let hash = makepad_network::digest::sha256_hash(root.as_os_str().as_encoded_bytes());
        Self(u128::from_be_bytes(hash[..16].try_into().unwrap()))
    }
}

/// The profile boundary shared by all stores. Transient profiles have a
/// separate identity space and must never be serialized into a profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StorageNamespace {
    Persistent(ProfileTag),
    Transient(u128),
}

/// Scheme and registrable domain, with the exact host for IPs and suffixes.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SchemefulSite(CompactStr);

impl SchemefulSite {
    pub fn from_origin(origin: &Origin) -> Option<Self> {
        let Origin::Tuple { scheme, host, .. } = origin else { return None };
        let domain = default_suffixes().registrable(host).unwrap_or(host);
        Some(Self(format_args!("{scheme}://{domain}").into()))
    }

    pub fn as_str(&self) -> &str { &self.0 }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct CookiePartition {
    namespace: StorageNamespace,
    domain: CompactStr,
    chips: Option<SchemefulSite>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct HttpCachePartition {
    namespace: StorageNamespace,
    top: SchemefulSite,
    frame: SchemefulSite,
    request: Origin,
    credentialed: bool,
}

/// Within one profile, storage and messaging match on the top-level site
/// and exact origin. Opaque origins can name in-memory messaging channels
/// by identity, but never a storage partition.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct StorageKey {
    top: Option<SchemefulSite>,
    origin: Origin,
}

impl StorageKey {
    pub fn from_origins(top: &Origin, origin: &Origin) -> Option<Self> {
        if matches!(origin, Origin::Opaque(_)) { return None; }
        Some(Self { top: Some(SchemefulSite::from_origin(top)?), origin: origin.clone() })
    }

    /// Compatibility for callers with a serialized site. An invalid site
    /// gets an opaque key which cannot access any database.
    pub fn new(top_level_site: &str, origin: &Origin) -> Self {
        crate::Url::parse(top_level_site).ok()
            .and_then(|top| Self::from_origins(&top.origin(), origin))
            .filter(|key| key.top.as_ref().is_some_and(|site| site.as_str() == top_level_site))
            .unwrap_or_else(|| Self::from(&Origin::opaque()))
    }

    pub fn origin(&self) -> &Origin { &self.origin }

    pub fn is_third_party(&self) -> bool {
        self.top != SchemefulSite::from_origin(&self.origin)
    }

    /// Accept only the canonical profile spelling. URL parsing alone would
    /// silently strip newlines or ignore credentials, paths and fragments.
    pub fn parse(serialized: &str) -> Option<Self> {
        let (top, raw) = match serialized.strip_prefix("partition ") {
            Some(pair) => {
                let (top, raw) = pair.split_once('\n')?;
                (Some(crate::Url::parse(top).ok()?.origin()), raw)
            }
            None => (None, serialized),
        };
        let origin = crate::Url::parse(raw).ok()?.origin();
        let key = Self::from_origins(top.as_ref().unwrap_or(&origin), &origin)?;
        (key.to_string() == serialized).then_some(key)
    }
}

impl From<&Origin> for StorageKey {
    fn from(origin: &Origin) -> Self {
        Self { top: SchemefulSite::from_origin(origin), origin: origin.clone() }
    }
}

impl From<&StorageKey> for StorageKey {
    fn from(key: &StorageKey) -> Self { key.clone() }
}

impl From<&StoragePartition> for StorageKey {
    fn from(partition: &StoragePartition) -> Self { partition.key.clone() }
}

/// Keep first-party profile entries readable as bare origins. Neither a
/// schemeful site nor a tuple origin contains the separator.
impl fmt::Display for StorageKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(top) = &self.top {
            if self.is_third_party() { writeln!(f, "partition {}", top.as_str())?; }
        }
        self.origin.fmt(f)
    }
}

/// A storage authority includes the profile. Only the key within that
/// profile is serialized or disclosed to a renderer.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct StoragePartition {
    namespace: StorageNamespace,
    key: StorageKey,
}

impl StoragePartition {
    pub fn namespace(&self) -> StorageNamespace { self.namespace }
    pub fn key(&self) -> &StorageKey { &self.key }
    pub fn top_site(&self) -> &SchemefulSite { self.key.top.as_ref().expect("tuple top-level site") }
    pub fn origin(&self) -> &Origin { self.key.origin() }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ServiceWorkerPartition(StoragePartition);

/// A ticket cache belongs to one browser context under one top-level site.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TlsSessionNamespace {
    namespace: StorageNamespace,
    top: SchemefulSite,
    context_id: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TlsSessionPartition {
    scope: TlsSessionNamespace,
    host: CompactStr,
    port: u16,
}

pub fn tls_session_partition(namespace: &TlsSessionNamespace, host: &str, port: u16) -> TlsSessionPartition {
    TlsSessionPartition { scope: namespace.clone(), host: host.chars().map(|c| c.to_ascii_lowercase()).collect(), port }
}

impl StorageNamespace {
    pub fn transient() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .expect("transient profile space exhausted");
        Self::Transient((u128::from(process_nonce()) << 64) | u128::from(id))
    }

    /// Partition the jar by registrable domain. Domain, host-only, Secure
    /// and path matching still happen within the jar, independently of port.
    pub fn cookie_partition(self, top_site: &Origin, request_origin: &Origin, partitioned_chips: bool) -> Option<CookiePartition> {
        fn cookie_site(origin: &Origin) -> Option<(&'static str, &str)> {
            let Origin::Tuple { scheme, host, .. } = origin else { return None };
            let scheme = match scheme.as_str() {
                "http" | "ws" => "http",
                "https" | "wss" => "https",
                _ => return None,
            };
            Some((scheme, default_suffixes().registrable(host).unwrap_or(host)))
        }
        let (scheme, site) = cookie_site(top_site)?;
        let (_, domain) = cookie_site(request_origin)?;
        let chips = partitioned_chips.then(|| SchemefulSite(format_args!("{scheme}://{site}").into()));
        Some(CookiePartition { namespace: self, domain: domain.into(), chips })
    }

    pub fn http_cache_partition(self, top_site: &Origin, frame_site: &Origin, request_origin: &Origin,
        credentialed: bool) -> Option<HttpCachePartition> {
        if matches!(request_origin, Origin::Opaque(_)) { return None; }
        Some(HttpCachePartition {
            namespace: self, top: SchemefulSite::from_origin(top_site)?, frame: SchemefulSite::from_origin(frame_site)?,
            request: request_origin.clone(), credentialed,
        })
    }

    pub fn storage_partition(self, top_site: &Origin, origin: &Origin) -> Option<StoragePartition> {
        Some(StoragePartition { namespace: self, key: StorageKey::from_origins(top_site, origin)? })
    }

    pub fn service_worker_partition(self, top_site: &Origin, origin: &Origin) -> Option<ServiceWorkerPartition> {
        self.storage_partition(top_site, origin).map(ServiceWorkerPartition)
    }

    pub fn tls_namespace(self, top_site: &Origin, context_id: u64) -> Option<TlsSessionNamespace> {
        Some(TlsSessionNamespace { namespace: self, top: SchemefulSite::from_origin(top_site)?, context_id })
    }
}
impl fmt::Display for Origin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Opaque(_) => f.write_str("null"),
            Self::Tuple { scheme, host, port } => {
                write!(f, "{scheme}://{host}")?;
                if default_port(scheme) != Some(*port) {
                    write!(f, ":{port}")?;
                }
                Ok(())
            }
        }
    }
}

#[derive(Clone, Debug)]
enum SuffixRules {
    /// The built-in ICANN and private rules (`crate::psl`), parsed once.
    Builtin,
    Custom(HashSet<String>),
}

/// Public suffix rules in PSL form. `default()` uses the built-in list and
/// allocates nothing; a profile may supply a full list with `from_rules`.
#[derive(Clone, Debug)]
pub struct PublicSuffixList {
    rules: SuffixRules,
}
impl Default for PublicSuffixList {
    fn default() -> Self {
        Self {
            rules: SuffixRules::Builtin,
        }
    }
}
pub(crate) fn default_suffixes() -> &'static PublicSuffixList {
    static DEFAULT: PublicSuffixList = PublicSuffixList {
        rules: SuffixRules::Builtin,
    };
    &DEFAULT
}
fn parse_rules(text: &str) -> HashSet<String> {
    text.lines()
        .filter_map(|line| line.split_whitespace().next())
        .filter(|rule| !rule.starts_with("//"))
        .filter_map(|rule| {
            let (prefix, domain) = if let Some(s) = rule.strip_prefix("*.") {
                ("*.", s)
            } else if let Some(s) = rule.strip_prefix('!') {
                ("!", s)
            } else {
                ("", rule)
            };
            crate::url::canonical_domain(domain)
                .ok()
                .map(|d| format!("{prefix}{d}"))
        })
        .collect()
}
fn builtin_rules() -> &'static HashSet<String> {
    static RULES: OnceLock<HashSet<String>> = OnceLock::new();
    RULES.get_or_init(|| parse_rules(crate::psl::BUILTIN_PSL_RULES))
}
impl PublicSuffixList {
    pub fn from_rules(text: &str) -> Self {
        Self {
            rules: SuffixRules::Custom(parse_rules(text)),
        }
    }
    fn rules_set(&self) -> &HashSet<String> {
        match &self.rules {
            SuffixRules::Builtin => builtin_rules(),
            SuffixRules::Custom(rules) => rules,
        }
    }
    /// The registrable domain (public suffix plus one label) of `host`, or
    /// `None` for IP addresses, public suffixes and malformed names.
    /// Per WHATWG URL §3.3, a trailing `.` on `host` is preserved in the result.
    pub(crate) fn registrable<'a>(&self, host: &'a str) -> Option<&'a str> {
        if host.starts_with('[') || host.parse::<Ipv4Addr>().is_ok() {
            return None;
        }
        let trailing_dot = host.ends_with('.');
        let trimmed = host.strip_suffix('.').unwrap_or(host);
        if trimmed.is_empty() || trimmed.split('.').any(str::is_empty) {
            return None;
        }
        let with_dot = |s: &'a str| -> &'a str {
            if trailing_dot {
                let start = trimmed.len() - s.len();
                &host[start..]
            } else {
                s
            }
        };
        let rules = self.rules_set();
        let mut current = trimmed;
        let mut child = None;
        let mut grandchild = None;
        loop {
            if rules.contains(&format!("!{current}")) {
                return Some(with_dot(current));
            }
            if rules.contains(&format!("*.{current}")) && child.is_some() {
                return grandchild.map(with_dot);
            }
            if rules.contains(current) {
                return child.map(with_dot);
            }
            if let Some((_, parent)) = current.split_once('.') {
                grandchild = child;
                child = Some(current);
                current = parent;
            } else {
                return child.map(with_dot);
            }
        }
    }
}
