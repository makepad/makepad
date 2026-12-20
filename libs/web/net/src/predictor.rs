//! What a profile learns of where its sites' pages connect, for the next visit: the origins a
//! site's first load takes its styles, scripts, fonts and images from. A navigation can then
//! connect to them while its document is still on the way.
//!
//! Lookups are a lock and a map. Changes only wake the profile's writer, which keeps the table
//! (and, in a profile encrypted at rest, the TLS 1.3 resumption tickets) in its own database;
//! a profile without one, incognito above all, keeps everything in memory.
#![forbid(unsafe_code)]

use crate::storage::{self, paged::{self, Direction, Durability, PagedDb}};
use crate::{NetworkContext, Origin, Url};
use makepad_os_net::tls13::{unix_now_ms, TlsSessionKey, TlsSessionTicket};
use std::collections::{HashMap, HashSet};
use std::ops::Bound::{Excluded, Included};
use std::sync::mpsc::SyncSender;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

/// Top-level origins remembered, the least recently visited going first.
pub const MAX_SITES: usize = 256;
/// Subresource origins a navigation connects to ahead of its document.
pub const MAX_PREDICTED: usize = 4;
/// Candidates kept per top-level origin, so a newcomer can earn its place.
const MAX_CANDIDATES: usize = 8;
/// What a candidate keeps of its score on each visit, before that visit's loads count.
const DECAY: f32 = 0.8;
/// The least score a prediction has.
const MIN_SCORE: f32 = 0.6;

/// How much a first load's subresource says about the next one.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SubresourceWeight {
    /// A stylesheet, script, module or font: the page waits for it.
    Critical,
    Image,
}

impl SubresourceWeight {
    fn score(self) -> f32 {
        match self {
            Self::Critical => 1.0,
            Self::Image => 0.4,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
struct Candidate {
    origin: Origin,
    score: f32,
    /// Visits that loaded from it.
    hits: u16,
}

#[derive(Default)]
struct Site {
    candidates: Vec<Candidate>,
    used: u64,
}

#[derive(Default)]
struct Learned {
    sites: HashMap<Origin, Site>,
    tick: u64,
    /// Sites changed since the writer last looked, and whether the whole table went.
    dirty: HashSet<Origin>,
    cleared: bool,
}

type Exclude = Box<dyn Fn(&Url) -> bool + Send + Sync>;

/// The subresource origins of the profile's sites. One per [`NetworkContext`].
#[derive(Default)]
pub struct NetworkPredictor {
    learned: Mutex<Learned>,
    wake: Mutex<Option<SyncSender<()>>>,
    exclude: OnceLock<Exclude>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> { m.lock().unwrap_or_else(|e| e.into_inner()) }

/// Origins on the web proper: the predictor learns and predicts nothing else.
fn web(origin: &Origin) -> bool {
    matches!(origin, Origin::Tuple { scheme, .. } if scheme == "http" || scheme == "https")
}

fn host_of(origin: &Origin) -> Option<&str> {
    match origin {
        Origin::Tuple { host, .. } => Some(host),
        Origin::Opaque(_) => None,
    }
}

/// Whether `name` is `host` or a name under it.
pub(crate) fn within(name: &str, host: &str) -> bool {
    let (name, host) = (name.as_bytes(), host.as_bytes());
    match name.len().checked_sub(host.len()) {
        Some(0) => name.eq_ignore_ascii_case(host),
        Some(dot) => name[dot - 1] == b'.' && name[dot..].eq_ignore_ascii_case(host),
        None => false,
    }
}

impl NetworkPredictor {
    /// The profile's writer: every change wakes it, and never waits for it.
    pub(crate) fn watch(&self, wake: SyncSender<()>) {
        let dirty = { let learned = lock(&self.learned); learned.cleared || !learned.dirty.is_empty() };
        if dirty { let _ = wake.try_send(()); }
        *lock(&self.wake) = Some(wake);
    }

    pub(crate) fn wake(&self) {
        if let Some(wake) = &*lock(&self.wake) { let _ = wake.try_send(()); }
    }

    /// Pages the predictor learns nothing from, nor that they were visited: those the browser
    /// keeps out of its history. The first call decides.
    pub fn exclude(&self, private: impl Fn(&Url) -> bool + Send + Sync + 'static) {
        let _ = self.exclude.set(Box::new(private));
    }

    /// One visit to `page`: the origins its first load took subresources from. Candidates of its
    /// origin it did not load from fade; those it did gain by what it loaded from them.
    /// Same-origin loads ride the navigation's own connection and teach nothing.
    pub fn learn(&self, page: &Url, loaded: &[(Origin, SubresourceWeight)]) {
        let top = &page.origin();
        if !web(top) || self.exclude.get().is_some_and(|private| private(page)) { return; }
        let mut seen: Vec<(&Origin, f32)> = Vec::new();
        for (origin, weight) in loaded.iter().filter(|(origin, _)| web(origin) && origin != top) {
            match seen.iter_mut().find(|(o, _)| *o == origin) {
                Some((_, score)) => *score = score.max(weight.score()),
                None => seen.push((origin, weight.score())),
            }
        }
        {
            let mut learned = lock(&self.learned);
            learned.tick += 1;
            let tick = learned.tick;
            if !learned.sites.contains_key(top) && learned.sites.len() >= MAX_SITES {
                let oldest = learned.sites.iter().min_by_key(|(_, site)| site.used).map(|(origin, _)| origin.clone());
                if let Some(oldest) = oldest {
                    learned.sites.remove(&oldest);
                    learned.dirty.insert(oldest);
                }
            }
            let site = learned.sites.entry(top.clone()).or_default();
            site.used = tick;
            for candidate in &mut site.candidates { candidate.score *= DECAY; }
            for (origin, score) in seen {
                match site.candidates.iter_mut().find(|c| &c.origin == origin) {
                    Some(candidate) => {
                        candidate.score += score;
                        candidate.hits = candidate.hits.saturating_add(1);
                    }
                    None => site.candidates.push(Candidate { origin: origin.clone(), score, hits: 1 }),
                }
            }
            site.candidates.sort_by(|a, b| b.score.total_cmp(&a.score));
            site.candidates.truncate(MAX_CANDIDATES);
            learned.dirty.insert(top.clone());
        }
        self.wake();
    }

    /// The origins to connect to as a navigation to `top` starts, best first: those its loads
    /// came back to (a third party on two visits, a host of its own site on one).
    pub fn predicted(&self, top: &Origin) -> Vec<Origin> {
        let learned = lock(&self.learned);
        let Some(site) = learned.sites.get(top) else { return Vec::new() };
        let top_site = crate::origin::SchemefulSite::from_origin(top);
        site.candidates.iter()
            .filter(|c| c.score >= MIN_SCORE && (c.hits >= 2 || crate::origin::SchemefulSite::from_origin(&c.origin) == top_site))
            .take(MAX_PREDICTED).map(|c| c.origin.clone()).collect()
    }

    /// Forgets what any origin of `host` or a name under it took part in.
    pub fn forget_host(&self, host: &str) {
        {
            let mut learned = lock(&self.learned);
            let Learned { sites, dirty, .. } = &mut *learned;
            sites.retain(|top, site| {
                if host_of(top).is_some_and(|name| within(name, host)) {
                    dirty.insert(top.clone());
                    return false;
                }
                let before = site.candidates.len();
                site.candidates.retain(|c| !host_of(&c.origin).is_some_and(|name| within(name, host)));
                if site.candidates.len() != before { dirty.insert(top.clone()); }
                true
            });
        }
        self.wake();
    }

    pub fn clear(&self) {
        {
            let mut learned = lock(&self.learned);
            learned.sites.clear();
            learned.dirty.clear();
            learned.cleared = true;
        }
        self.wake();
    }
}

fn origin_from(bytes: &[u8]) -> Option<Origin> {
    let origin = Url::parse(std::str::from_utf8(bytes).ok()?).ok()?.origin();
    web(&origin).then_some(origin)
}

fn encode_site(site: &Site) -> Vec<u8> {
    let mut out = vec![site.candidates.len() as u8];
    for c in &site.candidates {
        let origin = c.origin.to_string();
        out.extend_from_slice(&(origin.len() as u16).to_be_bytes());
        out.extend_from_slice(origin.as_bytes());
        out.extend_from_slice(&c.score.to_bits().to_be_bytes());
        out.extend_from_slice(&c.hits.to_be_bytes());
    }
    out
}

fn decode_site(mut input: &[u8]) -> Option<Vec<Candidate>> {
    fn take<'a>(input: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
        let (head, rest) = input.split_at_checked(n)?;
        *input = rest;
        Some(head)
    }
    let count = *take(&mut input, 1)?.first()? as usize;
    let mut candidates = Vec::with_capacity(count.min(MAX_CANDIDATES));
    for _ in 0..count {
        let len = u16::from_be_bytes(take(&mut input, 2)?.try_into().ok()?) as usize;
        let origin = origin_from(take(&mut input, len)?)?;
        let score = f32::from_bits(u32::from_be_bytes(take(&mut input, 4)?.try_into().ok()?));
        let hits = u16::from_be_bytes(take(&mut input, 2)?.try_into().ok()?);
        if !score.is_finite() || score < 0.0 { return None; }
        candidates.push(Candidate { origin, score, hits });
    }
    (input.is_empty() && candidates.len() <= MAX_CANDIDATES).then_some(candidates)
}

const SITES: (&[u8], &[u8]) = (b"p", b"q");
const TICKETS: (&[u8], &[u8]) = (b"t", b"u");

fn delete_range(tx: &mut paged::WriteTx<'_>, (from, to): (&[u8], &[u8])) -> paged::Result<()> {
    let mut rows = tx.scan(Included(from), Excluded(to), Direction::Next)?;
    let mut keys = Vec::new();
    while let Some((key, _)) = rows.next_row(&*tx)? { keys.push(key); }
    for key in keys { tx.delete(&key)?; }
    Ok(())
}

/// The predictor's table and the resumption tickets of a profile's [`NetworkContext`], in the
/// profile's database.
pub(crate) struct PredictorStore {
    db: PagedDb,
    /// Resumption secrets go to disk only when the disk encrypts them.
    keep_tickets: bool,
    tickets_saved: Mutex<Option<u64>>,
}

impl PredictorStore {
    /// Opens the store and loads what it kept into `context`, under what the context learned
    /// itself. A row that does not read is dropped, and so is a ticket that ran out, or one a
    /// clock that went back cannot age.
    pub(crate) fn open(owner: &Arc<paged::Profile>, context: &NetworkContext, keep_tickets: bool) -> paged::Result<Self> {
        let db = storage::database(owner, b"net-predictor", b"v1")?;
        let view = db.snapshot()?;
        let mut stale = Vec::new();
        {
            let mut learned = lock(&context.predictor.learned);
            let mut rows = view.scan(Included(SITES.0), Excluded(SITES.1), Direction::Next)?;
            while let Some((key, value)) = rows.next_row(&view)? {
                match origin_from(&key[1..]).zip(decode_site(&value)) {
                    Some((top, candidates)) if learned.sites.len() < MAX_SITES => {
                        learned.tick += 1;
                        let used = learned.tick;
                        learned.sites.entry(top).or_insert(Site { candidates, used });
                    }
                    _ => stale.push(key),
                }
            }
        }
        let now = unix_now_ms().unwrap_or(0);
        let live: HashSet<TlsSessionKey> = context.tickets.snapshot().into_iter().map(|(session, _)| session).collect();
        let mut rows = view.scan(Included(TICKETS.0), Excluded(TICKETS.1), Direction::Next)?;
        while let Some((key, value)) = rows.next_row(&view)? {
            let session = TlsSessionKey::decode(&key[1..]).filter(|_| keep_tickets);
            // A session the context holds tickets for already kept them since: these went by.
            if session.as_ref().is_some_and(|session| live.contains(session)) { continue; }
            let mut kept = false;
            let mut input = value.as_slice();
            while let (Some(session), Some((len, rest))) = (&session, input.split_first_chunk::<2>()) {
                let Some((record, rest)) = rest.split_at_checked(u16::from_be_bytes(*len) as usize) else { break };
                input = rest;
                if let Some(ticket) = TlsSessionTicket::decode(record, now) {
                    context.tickets.put(session.clone(), ticket);
                    kept = true;
                }
            }
            if !kept { stale.push(key); }
        }
        drop(view);
        let store = Self { db, keep_tickets, tickets_saved: Mutex::new(Some(context.tickets.revision())) };
        if !stale.is_empty() {
            let mut tx = store.db.write()?;
            for key in &stale { tx.delete(key)?; }
            tx.commit(Durability::Relaxed)?;
        }
        Ok(store)
    }

    /// Wakes the profile's writer on every change the store keeps.
    pub(crate) fn watch(&self, context: &NetworkContext, wake: SyncSender<()>) {
        context.predictor.watch(wake);
        if self.keep_tickets {
            let predictor = context.predictor.clone();
            context.tickets.watch(move || predictor.wake());
        }
    }

    /// Writes what changed since the last flush. On the profile's writer, never a page's thread.
    pub(crate) fn flush(&self, context: &NetworkContext) -> paged::Result<()> {
        let predictor = &context.predictor;
        {
            let learned = lock(&predictor.learned);
            let saved = *lock(&self.tickets_saved);
            if !learned.cleared && learned.dirty.is_empty() && (!self.keep_tickets || saved == Some(context.tickets.revision())) {
                return Ok(());
            }
        }
        // Serialize flushes before taking changes: a newer change always lands last.
        let mut tx = self.db.write()?;
        let revision = context.tickets.revision();
        let tickets_changed = self.keep_tickets && *lock(&self.tickets_saved) != Some(revision);
        let (cleared, sites) = {
            let mut learned = lock(&predictor.learned);
            let dirty = std::mem::take(&mut learned.dirty);
            let rows: Vec<_> = dirty.into_iter().map(|top| {
                let row = learned.sites.get(&top).map(encode_site);
                (top, row)
            }).collect();
            (std::mem::take(&mut learned.cleared), rows)
        };
        let result = (|| {
            if cleared { delete_range(&mut tx, SITES)?; }
            for (top, row) in &sites {
                let key = [SITES.0, top.to_string().as_bytes()].concat();
                match row {
                    Some(row) => tx.put(&key, row)?,
                    None => { tx.delete(&key)?; }
                }
            }
            if tickets_changed {
                // A taken ticket leaves with the next flush, so none is offered twice.
                delete_range(&mut tx, TICKETS)?;
                for (session, kept) in context.tickets.snapshot() {
                    let mut value = Vec::new();
                    for record in kept.iter().filter_map(TlsSessionTicket::encode) {
                        value.extend_from_slice(&(record.len() as u16).to_be_bytes());
                        value.extend_from_slice(&record);
                    }
                    if !value.is_empty() { tx.put(&[TICKETS.0, &session.encode()].concat(), &value)?; }
                }
            }
            tx.commit(Durability::Relaxed)
        })();
        match result {
            Ok(_) => {
                if tickets_changed { *lock(&self.tickets_saved) = Some(revision); }
                storage::maintain(&self.db);
                Ok(())
            }
            Err(e) => {
                // What was not written goes with a later flush.
                let mut learned = lock(&predictor.learned);
                learned.cleared |= cleared;
                learned.dirty.extend(sites.into_iter().map(|(top, _)| top));
                Err(e)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn origin(s: &str) -> Origin { Url::parse(s).unwrap().origin() }
    fn page(s: &str) -> Url { Url::parse(s).unwrap() }

    #[test]
    fn a_third_party_is_predicted_after_two_visits_and_a_host_of_the_site_after_one() {
        let predictor = NetworkPredictor::default();
        let (front, top) = (page("https://news.test/today?edition=1"), origin("https://news.test"));
        let (cdn, assets, pixel) = (origin("https://cdn.example"), origin("https://assets.news.test"), origin("https://pixel.example"));
        predictor.learn(&front, &[(cdn.clone(), SubresourceWeight::Critical), (assets.clone(), SubresourceWeight::Critical),
            (pixel.clone(), SubresourceWeight::Image), (top.clone(), SubresourceWeight::Critical), (cdn.clone(), SubresourceWeight::Image)]);
        assert_eq!(predictor.predicted(&top), [assets.clone()], "one visit: the site's own host only");
        predictor.learn(&front, &[(cdn.clone(), SubresourceWeight::Critical), (pixel.clone(), SubresourceWeight::Image)]);
        // 1.0 * 0.8 + 1.0 for the CDN; 0.4 * 0.8 + 0.4 = 0.72 for the image host; 0.8 for the asset host.
        assert_eq!(predictor.predicted(&top), [cdn.clone(), assets.clone(), pixel.clone()]);
        for _ in 0..3 { predictor.learn(&front, &[(cdn.clone(), SubresourceWeight::Critical)]); }
        assert_eq!(predictor.predicted(&top), [cdn.clone()], "what stops loading fades out");
        predictor.forget_host("example");
        assert!(predictor.predicted(&top).is_empty());
        assert!(predictor.predicted(&origin("https://other.test")).is_empty());
        predictor.learn(&page("file:///index.html"), &[(cdn.clone(), SubresourceWeight::Critical)]);
        predictor.exclude(|page| page.as_str().contains("/callback"));
        predictor.learn(&page("https://sign-in.test/callback?code=1"), &[(cdn.clone(), SubresourceWeight::Critical)]);
        assert_eq!(lock(&predictor.learned).sites.len(), 1, "neither a file nor an excluded page is a site it knows");
    }

    #[test]
    fn the_least_recently_visited_site_makes_room() {
        let predictor = NetworkPredictor::default();
        let site = |i: usize| origin(&format!("https://s{i}.test"));
        let visit = |i: usize| predictor.learn(&page(&format!("https://s{i}.test/")), &[]);
        for i in 0..MAX_SITES { visit(i); }
        visit(0);
        visit(MAX_SITES);
        let learned = lock(&predictor.learned);
        assert_eq!(learned.sites.len(), MAX_SITES);
        assert!(learned.sites.contains_key(&site(0)) && !learned.sites.contains_key(&site(1)));
    }

    fn ticket(id: u8, received_unix_ms: u64) -> TlsSessionTicket {
        TlsSessionTicket {
            ticket: vec![id; 8], psk: makepad_os_net::tls13_verify::HashBuf::from_slice(&[id; 32]),
            suite: makepad_os_net::tls13::TlsCipherSuite::Aes128GcmSha256, age_add: 7, lifetime_secs: 3600,
            received_at: std::time::Instant::now(), received_unix_ms: Some(received_unix_ms), alpn: Some(b"h2".to_vec()),
        }
    }

    fn session(host: &str) -> TlsSessionKey {
        TlsSessionKey::for_config(host, 443, &makepad_os_net::tls13::TlsClientConfig::webpki(host)).unwrap()
    }

    #[test]
    fn a_profile_keeps_its_predictions_and_only_an_encrypted_one_its_unused_tickets() -> paged::Result<()> {
        let now = unix_now_ms().unwrap();
        let (top, cdn) = (origin("https://news.test"), origin("https://cdn.example"));
        for encrypted in [true, false] {
            let owner = paged::Profile::open(Arc::new(paged::FaultInjectingFs::new()))?;
            let open = || -> paged::Result<(NetworkContext, PredictorStore)> {
                let context = NetworkContext::default();
                let store = PredictorStore::open(&owner, &context, encrypted)?;
                Ok((context, store))
            };
            let tickets = |store: &PredictorStore| -> paged::Result<u64> { store.db.snapshot()?.count(Included(TICKETS.0), Excluded(TICKETS.1)) };
            let (context, store) = open()?;
            for _ in 0..2 { context.predictor.learn(&page("https://news.test/"), &[(cdn.clone(), SubresourceWeight::Critical)]); }
            context.tickets.put(session("cdn.example"), ticket(1, now - 2_000));
            context.tickets.put(session("cdn.example"), ticket(2, now - 1_000));
            context.tickets.put(session("ahead.test"), ticket(3, now + 3_600_000));
            context.tickets.put(session("old.test"), ticket(4, now - 3_600_000));
            context.tickets.put(session("other.test"), ticket(5, now));
            store.flush(&context)?;
            assert_eq!(tickets(&store)?, if encrypted { 4 } else { 0 });
            let taken = context.tickets.take(&session("cdn.example")).unwrap().ticket;
            context.forget_host("other.test");
            store.flush(&context)?;
            drop((context, store));

            let (context, store) = open()?;
            assert_eq!(context.predictor.predicted(&top), [cdn.clone()]);
            let resumed = context.tickets.take(&session("cdn.example")).map(|t| (t.ticket, t.alpn));
            if encrypted {
                assert!(resumed.is_some_and(|(id, alpn)| id != taken && alpn.as_deref() == Some(b"h2".as_slice())));
                assert_eq!(tickets(&store)?, 1, "restore drops the ticket that ran out and the one the clock is behind");
            } else {
                assert!(resumed.is_none());
            }
            assert!(context.tickets.take(&session("cdn.example")).is_none(), "the taken ticket never comes back");
            for host in ["ahead.test", "old.test", "other.test"] { assert!(context.tickets.take(&session(host)).is_none()); }
            context.forget_all();
            store.flush(&context)?;
            drop((context, store));

            let (context, store) = open()?;
            assert!(context.predictor.predicted(&top).is_empty());
            assert_eq!(store.db.snapshot()?.count(std::ops::Bound::Unbounded, std::ops::Bound::Unbounded)?, 0);
        }
        Ok(())
    }

    #[test]
    fn hosts_match_their_own_names_and_those_under_them() {
        assert!(within("cdn.example", "example") && within("EXAMPLE", "example") && within("a.b.example", "b.example"));
        assert!(!within("badexample", "example") && !within("example", "cdn.example"));
    }
}
