#![forbid(unsafe_code)]
//! Dynamic HSTS on the network worker. Only authenticated HTTPS responses may
//! change policy. Publish a new rule to readers after its Strict commit. Keep
//! the last observation time even on removal to reject older observations and
//! prevent a backwards clock from reviving a policy already observed expired.

use crate::storage::{database, maintain, paged};
use crate::{Headers, Host, Url};
use std::collections::{HashMap, HashSet};
use std::ops::Bound::Unbounded;
use std::sync::{Arc, Mutex, RwLock};

#[derive(Clone, Copy, PartialEq, Eq)]
struct Rule {
    observed: i64,
    expires: i64,
    subdomains: bool,
}

impl Rule {
    fn encode(self) -> [u8; 17] {
        let mut bytes = [0; 17];
        bytes[..8].copy_from_slice(&self.observed.to_le_bytes());
        bytes[8..16].copy_from_slice(&self.expires.to_le_bytes());
        bytes[16] = self.subdomains as u8;
        bytes
    }

    fn decode(bytes: &[u8]) -> paged::Result<Self> {
        if bytes.len() != 17 || bytes[16] > 1 { return Err(paged::StoreError::Corrupt("HSTS record")); }
        let observed = i64::from_le_bytes(bytes[..8].try_into().unwrap());
        let expires = i64::from_le_bytes(bytes[8..16].try_into().unwrap());
        if expires < observed { return Err(paged::StoreError::Corrupt("HSTS expiration")); }
        Ok(Self { observed, expires, subdomains: bytes[16] != 0 })
    }

    fn revoked(self) -> bool { self.expires == self.observed }
}

fn domain(url: &Url) -> Option<&str> {
    let Host::Domain(host) = url.host()? else { return None };
    let host = host.strip_suffix('.').unwrap_or(host);
    (!host.is_empty()).then_some(host)
}

fn directives(value: &str) -> Option<(i64, bool)> {
    let mut age = None;
    let mut subdomains = false;
    let mut seen = HashSet::new();
    for token in value.split(';') {
        let token = token.trim_matches([' ', '\t']);
        if token.is_empty() { continue; }
        let (name, value) = match token.split_once('=') {
            Some((name, value)) => (name.trim_end_matches([' ', '\t']), Some(value.trim_start_matches([' ', '\t']))),
            None => (token, None),
        };
        let name = name.to_ascii_lowercase();
        if !crate::http::token(&name) || !seen.insert(name.clone()) { return None; }
        match name.as_str() {
            "max-age" => {
                let value = value?;
                let digits = value.strip_prefix('"').and_then(|v| v.strip_suffix('"')).unwrap_or(value);
                if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) { return None; }
                age = Some(digits.parse().unwrap_or(i64::MAX));
            }
            "includesubdomains" => {
                if value.is_some() { return None; }
                subdomains = true;
            }
            _ => {
                if let Some(value) = value {
                    let quoted = value.strip_prefix('"').and_then(|s| s.strip_suffix('"'));
                    if !crate::http::token(value) && !quoted.is_some_and(|s| !s.contains(['"', '\r', '\n', '\0'])) {
                        return None;
                    }
                }
            }
        }
    }
    Some((age?, subdomains))
}

#[derive(Default)]
pub struct HstsStore {
    db: Option<paged::PagedDb>,
    // Serialize the commit and publication together. No read guard spans I/O.
    writer: Mutex<()>,
    rules: RwLock<HashMap<String, Rule>>,
}

impl HstsStore {
    pub fn open(owner: &Arc<paged::Profile>) -> paged::Result<Self> {
        let db = database(owner, b"security\0hsts", b"dynamic-v1")?;
        let snapshot = db.snapshot()?;
        let mut cursor = snapshot.scan(Unbounded, Unbounded, paged::Direction::Next)?;
        let mut rules = HashMap::new();
        while let Some((key, value)) = cursor.next_row(&snapshot)? {
            let host = String::from_utf8(key).map_err(|_| paged::StoreError::Corrupt("HSTS host"))?;
            if host.is_empty() || crate::url::canonical_domain(&host).as_ref() != Ok(&host) {
                return Err(paged::StoreError::Corrupt("HSTS host"));
            }
            rules.insert(host, Rule::decode(&value)?);
        }
        Ok(Self { db: Some(db), writer: Mutex::new(()), rules: RwLock::new(rules) })
    }

    /// Call on the network worker after TLS verification. Insecure origins,
    /// IP literals, malformed directives and subsequent STS fields have no effect.
    pub fn observe(&self, url: &Url, headers: &Headers, now: i64) -> paged::Result<()> {
        if url.scheme() != "https" { return Ok(()); }
        let Some(host) = domain(url) else { return Ok(()) };
        let Some((_, value)) = headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("strict-transport-security")) else { return Ok(()) };
        let Some((age, subdomains)) = directives(value) else { return Ok(()) };
        let rule = Rule { observed: now, expires: now.saturating_add(age), subdomains: age > 0 && subdomains };
        self.update(host, rule, false).map(|_| ())
    }

    fn rule(&self, host: &str) -> Option<Rule> {
        self.rules.read().unwrap_or_else(|e| e.into_inner()).get(host).copied()
    }

    fn update(&self, host: &str, next: Rule, expiry: bool) -> paged::Result<Rule> {
        let _writer = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(old) = self.rule(host) {
            if old == next || old.observed > next.observed || (expiry && (old.revoked() || old.expires > next.observed)) {
                return Ok(old);
            }
        }
        if let Some(db) = &self.db {
            let mut tx = db.write()?;
            tx.put(host.as_bytes(), &next.encode())?;
            tx.commit(paged::Durability::Strict)?;
        }
        self.rules.write().unwrap_or_else(|e| e.into_inner()).insert(host.to_owned(), next);
        if let Some(db) = &self.db { maintain(db); }
        Ok(next)
    }

    /// Nonblocking UI hint. A busy table is a miss. The network worker must
    /// still enforce upgrade() before sending, including after redirects.
    pub fn upgrade_cached(&self, url: &Url, now: i64) -> Option<Url> {
        let rules = self.rules.try_read().ok()?;
        upgrade_if(url, |host| rules.get(host).copied().filter(|r| r.expires > now))
    }

    /// At first expiry keep enforcing the policy until a durable tombstone
    /// succeeds, retrying on the next request.
    pub fn upgrade(&self, url: &Url, now: i64) -> Option<Url> {
        upgrade_if(url, |host| {
            let rule = self.rule(host)?;
            if !rule.revoked() && rule.expires <= now {
                let revoke = Rule { observed: now, expires: now, subdomains: false };
                match self.update(host, revoke, true) {
                    Ok(current) => return Some(current),
                    Err(e) => eprintln!("HSTS expiration deferred: {e}"),
                }
            }
            Some(rule)
        })
    }
}

fn upgrade_if(url: &Url, mut rule: impl FnMut(&str) -> Option<Rule>) -> Option<Url> {
    let scheme = match url.scheme() { "http" => "https", "ws" => "wss", _ => return None };
    let hostname = domain(url)?;
    let mut suffix = hostname;
    loop {
        if rule(suffix).is_some_and(|r| !r.revoked() && (suffix == hostname || r.subdomains)) {
            let mut upgraded = url.clone();
            return upgraded.set_protocol(scheme).then_some(upgraded);
        }
        suffix = suffix.split_once('.')?.1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use paged::{Fault, FaultInjectingFs, Op, Profile};

    fn headers(value: &str) -> Headers { vec![("Strict-Transport-Security".into(), value.into())] }

    fn restart(fs: &FaultInjectingFs) -> HstsStore {
        HstsStore::open(&Profile::open(Arc::new(fs.power_cut())).unwrap()).unwrap()
    }

    #[test]
    fn hsts_authenticated_domain_rules_and_port_handling() {
        let store = HstsStore::default();
        let http = Url::parse("http://site.example:80/a?b#c").unwrap();
        let https = Url::parse("https://site.example/").unwrap();
        let child = Url::parse("http://a.site.example:8080/").unwrap();
        let enabled = headers("max-age=\"60\"; includeSubDomains; preload");
        store.observe(&http, &enabled, 1).unwrap();
        assert!(store.upgrade(&http, 1).is_none());
        for malformed in ["max-age=-1", "max-age=2; MAX-AGE=5", "max-age=2; includeSubDomains=1"] {
            store.observe(&https, &headers(malformed), 1).unwrap();
            assert!(store.upgrade(&http, 1).is_none());
        }
        store.observe(&https, &enabled, 2).unwrap();
        assert_eq!(store.upgrade(&http, 2).unwrap().to_string(), "https://site.example/a?b#c");
        assert_eq!(store.upgrade(&child, 2).unwrap().to_string(), "https://a.site.example:8080/");
        assert!(store.upgrade(&Url::parse("http://othersite.example/").unwrap(), 2).is_none());
        store.observe(&https, &headers("max-age=60"), 3).unwrap();
        assert!(store.upgrade(&child, 3).is_none());
        store.observe(&Url::parse("https://192.0.2.1/").unwrap(), &enabled, 3).unwrap();
        assert!(store.upgrade(&Url::parse("http://192.0.2.1/").unwrap(), 3).is_none());
    }

    #[test]
    fn hsts_strict_recovery_expiry_and_stale_observation_rejection() {
        let fs = FaultInjectingFs::new();
        let store = HstsStore::open(&Profile::open(Arc::new(fs.clone())).unwrap()).unwrap();
        let http = Url::parse("http://site.example/").unwrap();
        let https = Url::parse("https://site.example/").unwrap();
        let enabled = headers("max-age=10");
        store.observe(&https, &enabled, 100).unwrap();
        assert!(restart(&fs).upgrade(&http, 109).is_some());
        fs.clear_events();
        assert!(store.upgrade_cached(&http, 109).is_some());
        assert!(store.upgrade_cached(&http, 110).is_none());
        assert!(fs.events().is_empty());
        {
            let _publishing = store.rules.write().unwrap();
            assert!(store.upgrade_cached(&http, 109).is_none());
        }
        fs.inject(Op::Sync, "/w.", 0, Fault::LoseDirty);
        assert!(store.observe(&https, &headers("max-age=0"), 104).is_err());
        assert!(store.upgrade(&http, 105).is_some());
        assert!(restart(&fs).upgrade(&http, 105).is_some());
        assert!(store.upgrade(&http, 110).is_none());
        assert!(restart(&fs).upgrade(&http, 105).is_none());
        store.observe(&https, &enabled, 120).unwrap();
        store.observe(&https, &headers("max-age=0"), 121).unwrap();
        store.observe(&https, &enabled, 120).unwrap();
        assert!(restart(&fs).upgrade(&http, 122).is_none());

        let fs = FaultInjectingFs::with_caps(paged::FsCaps::makepad_store(), 111);
        let store = HstsStore::open(&Profile::open(Arc::new(fs)).unwrap()).unwrap();
        assert!(matches!(store.observe(&https, &enabled, 100), Err(paged::StoreError::StrictUnavailable)));
        assert!(store.upgrade(&http, 101).is_none());
    }
}
