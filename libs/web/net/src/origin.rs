use crate::url::default_port;
use std::collections::HashSet;
use std::fmt;
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Origin {
    Tuple { scheme: String, host: String, port: u16 },
    Opaque(u64),
}
impl Origin {
    pub fn opaque() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self::Opaque(NEXT.fetch_add(1, Ordering::Relaxed))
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
