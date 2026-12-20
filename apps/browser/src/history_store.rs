//! Browser profile history, ranked address-bar matches and the history page.
#![forbid(unsafe_code)]

use crate::bookmarks::Bookmark;
use crate::persist::ProfileFile;
use makepad_strict_json::{obj, s, Value};
use makepad_widgets::{Cx, WidgetActionCxExt, WidgetUid};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use makepad_web_net::storage::{self, paged::{self, Direction, Durability, PagedDb}};
use std::io;
use std::ops::Bound::Unbounded;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{SystemTime, UNIX_EPOCH};

pub const MAX_HISTORY_ENTRIES: usize = 5_000;
pub const HISTORY: &str = "chrome://history";
pub const DOWNLOADS: &str = "chrome://downloads";
pub(crate) const PROFILE_DATA_PREFIX: &str = "data:text/html;charset=utf-8;profile=browser,";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryItem {
    pub url: String,
    pub title: String,
    pub visited_at_ms: u64,
    pub visit_count: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SuggestionKind {
    Bookmark,
    History,
    Search,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OmniboxSuggestion {
    pub kind: SuggestionKind,
    pub title: String,
    pub url: String,
    pub score: u64,
}

#[derive(Default)]
pub struct HistoryStore {
    entries: Vec<HistoryItem>,
    writer: Option<HistoryWriter>,
}

type Snapshot = (u64, Arc<[HistoryItem]>);

struct HistoryWriter {
    revision: u64,
    changes: mpsc::SyncSender<Change>,
    overflow: storage::Writer<Snapshot>,
    file: Arc<ProfileFile>,
}

struct Change {
    revision: u64,
    visit: Option<HistoryItem>,
    evicted: Option<String>,
}

struct HistoryDisk {
    db: PagedDb,
    revision: u64,
    changes: mpsc::Receiver<Change>,
    overflow: storage::Reader<Snapshot>,
    pending: Vec<Change>,
}

impl HistoryItem {
    fn decode(row: Value) -> Option<Self> {
        let url = row.get("url")?.as_str()?;
        let title = row.get("title")?.as_str()?;
        let visited_at_ms = unsigned(row.get("visited_at_ms")?)?;
        let visit_count = u32::try_from(unsigned(row.get("visit_count")?)?).ok()?;
        if !browsable(url) || private_text(title) || visit_count == 0 { return None }
        Some(Self { url: url.into(), title: title.into(), visited_at_ms, visit_count })
    }

    fn put(&self, tx: &mut paged::WriteTx<'_>, revision: u64) -> paged::Result<()> {
        let row = obj(vec![
            ("url", s(&self.url)), ("title", s(&self.title)), ("visited_at_ms", number(self.visited_at_ms)),
            ("visit_count", number(self.visit_count.into())), ("revision", number(revision)),
        ]);
        tx.put(self.url.as_bytes(), row.to_json().as_bytes())
    }
}

impl HistoryDisk {
    fn open(path: &Path) -> paged::Result<(PagedDb, Vec<HistoryItem>, u64)> {
        let profile = storage::profile(path.parent().unwrap_or(Path::new(".")))?;
        let db = storage::database(&profile, b"history", b"visits")?;
        if db.snapshot()?.app_header().app_version == 0 {
            let mut seen = HashSet::new();
            let legacy = path.try_exists()?;
            let entries: Vec<_> = if legacy {
                let root = makepad_strict_json::parse(&std::fs::read(path)?)
                    .map_err(|_| paged::StoreError::Corrupt("history import"))?;
                let Some(Value::Arr(rows)) = root.get("history") else { return Err(paged::StoreError::Corrupt("history rows")) };
                rows.iter().cloned().filter_map(HistoryItem::decode)
                    .filter(|item| seen.insert(item.url.clone())).take(MAX_HISTORY_ENTRIES).collect()
            } else { Vec::new() };
            let mut tx = db.write()?;
            for (i, item) in entries.iter().rev().enumerate() { item.put(&mut tx, i as u64 + 1)?; }
            tx.set_app_header(paged::AppMetaHeader { app_version: 1, ..Default::default() })?;
            tx.commit(if legacy { Durability::Strict } else { Durability::Relaxed })?;
        }
        if path.try_exists()? { std::fs::remove_file(path)?; }
        let view = db.snapshot()?;
        let mut cursor = view.scan(Unbounded, Unbounded, Direction::Next)?;
        let mut entries = Vec::new();
        let mut invalid = Vec::new();
        while let Some((key, bytes)) = cursor.next_row(&view)? {
            let entry = makepad_strict_json::parse(&bytes).ok().and_then(|row| {
                let revision = unsigned(row.get("revision")?)?;
                let visit = HistoryItem::decode(row)?;
                (key == visit.url.as_bytes()).then_some((revision, visit))
            });
            if let Some(item) = entry { entries.push(item); } else { invalid.push(key); }
        }
        entries.sort_by_key(|(revision, _)| std::cmp::Reverse(*revision));
        invalid.extend(entries.iter().skip(MAX_HISTORY_ENTRIES).map(|(_, item)| item.url.as_bytes().to_vec()));
        if !invalid.is_empty() {
            let mut tx = db.write()?;
            for key in invalid { tx.delete(&key)?; }
            tx.commit(Durability::Relaxed)?;
        }
        let revision = entries.first().map_or(0, |row| row.0);
        Ok((db, entries.into_iter().take(MAX_HISTORY_ENTRIES).map(|row| row.1).collect(), revision))
    }

    fn clear(tx: &mut paged::WriteTx<'_>) -> paged::Result<()> {
        let mut rows = tx.scan(Unbounded, Unbounded, Direction::Next)?.keys_only();
        while let Some((key, _)) = rows.next_row(tx)? { tx.delete(&key)?; }
        Ok(())
    }

    fn flush(&mut self) -> paged::Result<()> {
        // Keep a failed batch for retry. A newer overflow snapshot supersedes
        // every earlier delta, even when it arrives during a retry.
        let retry = !self.pending.is_empty();
        if !retry { self.pending.extend(self.changes.try_iter().take(MAX_HISTORY_ENTRIES)); }
        let (snapshot_rev, snapshot) = self.overflow.latest();
        if self.pending.is_empty() && *snapshot_rev <= self.revision { return Ok(()); }
        let mut tx = self.db.write()?;
        let mut revision = self.revision;
        if *snapshot_rev > revision {
            Self::clear(&mut tx)?;
            revision = *snapshot_rev;
            for (i, item) in snapshot.iter().enumerate() { item.put(&mut tx, revision - i as u64)?; }
        }
        for change in &self.pending {
            if change.revision <= revision { continue; }
            if let Some(item) = &change.visit { item.put(&mut tx, change.revision)?; }
            else { Self::clear(&mut tx)?; }
            if let Some(url) = &change.evicted { tx.delete(url.as_bytes())?; }
            revision = change.revision;
        }
        tx.commit(Durability::Relaxed)?;
        self.revision = revision;
        self.pending.clear();
        storage::maintain(&self.db);
        // A successful retry must also cover changes queued before this wake.
        if retry { return self.flush(); }
        Ok(())
    }
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

const PRIVATE_FRAGMENT: &str = "#private-sign-in";
pub(crate) const PRIVATE_TAB: &str = "about:blank#private-sign-in";

/// In the chrome refresh loop, do not decode entire inline pages as URL
/// parameters. They have no HTTP request target and are never visit rows.
pub(crate) fn private_url(url: &str) -> bool {
    !url.starts_with("data:") && private_text(url)
}

/// The same detector guards visits, existing profile rows, search fallback,
/// tab context and messages in which an address is embedded. Unwrap nested
/// percent escapes in one pass so a redirect inside another URL is covered.
pub(crate) fn private_text(text: &str) -> bool {
    if text.ends_with(PRIVATE_FRAGMENT) || text.contains("/mail-sign-in/") || text.contains("/callback") {
        return true;
    }
    if !text.contains(['=', '%']) { return false; }
    let mut decoded = Vec::new();
    let bytes = if text.contains('%') {
        decoded.reserve(text.len());
        for byte in text.bytes() {
            decoded.push(byte);
            while let [.., b'%', hi, lo] = decoded.as_slice() {
                let (Some(a), Some(b)) = ((*hi as char).to_digit(16), (*lo as char).to_digit(16)) else { break };
                decoded.truncate(decoded.len() - 3);
                decoded.push((a * 16 + b) as u8);
            }
        }
        decoded.as_slice()
    } else { text.as_bytes() };
    bytes.split(|&b| !(b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'='))).any(|word| {
        if word == b"mail-sign-in" || word == b"callback" { return true; }
        let Some(end) = word.iter().position(|&b| b == b'=') else { return false };
        ["code", "state", "access_token", "id_token", "refresh_token", "code_challenge"]
            .iter().any(|key| word[..end].eq_ignore_ascii_case(key.as_bytes()))
    })
}

/// Keep an origin for site ownership and permission checks, never a
/// replayable path, query or fragment for session traversal.
pub(crate) fn private_address(url: &str) -> String {
    match makepad_web_net::Url::parse(url) {
        Ok(url) if matches!(url.scheme(), "http" | "https") => format!("{}/{PRIVATE_FRAGMENT}", url.origin()),
        _ => PRIVATE_TAB.into(),
    }
}

pub(crate) fn browsable(url: &str) -> bool {
    url.split_once(':').is_some_and(|(scheme, _)| {
        ["http", "https", "file", "ftp"].iter().any(|s| scheme.eq_ignore_ascii_case(s))
    }) && !private_text(url) && !(url.contains('@') && makepad_web_net::Url::parse(url)
        .is_ok_and(|parsed| !parsed.username().is_empty() || !parsed.password().is_empty()))
}

pub(crate) fn emit_visit(cx: &mut Cx, uid: WidgetUid, url: &str, title: &str) {
    if browsable(url) && !private_text(title) {
        cx.widget_action(uid, crate::webview::WebViewAction::Visited { url: url.into(), title: title.into() });
    }
}

pub(crate) fn read_rows(path: Option<&Path>, key: &str) -> Vec<Value> {
    let Some(bytes) = path.and_then(|path| std::fs::read(path).ok()) else { return Vec::new() };
    let Ok(Value::Obj(fields)) = makepad_strict_json::parse(&bytes) else { return Vec::new() };
    fields.into_iter().find_map(|(name, val)| match val {
        Value::Arr(rows) if name == key => Some(rows),
        _ => None,
    }).unwrap_or_default()
}

/// Waits for the disk: for the thread that owns `path`, never the UI thread.
pub(crate) fn write_rows(path: &Path, key: &str, rows: Vec<Value>) {
    let json = obj(vec![(key, Value::Arr(rows))]).to_json();
    if let Err(error) = crate::persist::write_private(path, json.as_bytes()) {
        makepad_widgets::log!("browser: could not save {key}: {error}");
    }
}

// Strict JSON has signed integer nodes. Preserve the full u64 range for counters.
pub(crate) fn number(value: u64) -> Value {
    i64::try_from(value).map(Value::Int).unwrap_or_else(|_| s(value.to_string()))
}

pub(crate) fn unsigned(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| value.as_str()?.parse().ok())
}

pub(crate) fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

pub(crate) fn profile_page(title: &str, background: &str, foreground: &str, rows: String, empty: &str) -> String {
    // Chrome theme tokens may have alpha for layering over other widgets. The page canvas
    // needs an opaque ground and readable ink even when its engine clears to white.
    let opaque = |color: &str, fallback: &str| {
        let hex = color.strip_prefix('#').unwrap_or("");
        let n = match hex.len() { 3 | 4 => 3, 6 | 8 => 6, _ => 0 };
        if n != 0 && hex.bytes().all(|b| b.is_ascii_hexdigit()) { format!("#{}", &hex[..n]) } else { fallback.into() }
    };
    let background = opaque(background, "#fff");
    let foreground = opaque(foreground, "#202124");
    let contents = if rows.is_empty() { format!("<p>{empty}</p>") } else { format!("<ol>{rows}</ol>") };
    let html = format!("<!doctype html><meta charset=utf-8><title>{title}</title><style>html{{background:{background}}}body{{color:{foreground};font:15px sans-serif;max-width:780px;margin:36px auto;padding:0 20px}}h1{{font-size:24px}}ol{{list-style:none;padding:0}}li{{margin:16px 0;overflow-wrap:anywhere}}small{{display:block;opacity:.72}}a{{color:inherit}}</style><h1>{title}</h1>{contents}");
    format!("{PROFILE_DATA_PREFIX}{}", crate::theme::percent_encode(&html))
}

impl HistoryStore {
    pub(crate) fn load(file: Option<Arc<ProfileFile>>) -> Self {
        let Some(file) = file else { return Self::default() };
        let (db, entries, revision) = match HistoryDisk::open(file.path()) {
            Ok(loaded) => loaded,
            Err(e) => {
                makepad_widgets::log!("browser: history unavailable: {e}");
                return Self::default();
            }
        };
        let (changes, rx) = mpsc::sync_channel(MAX_HISTORY_ENTRIES);
        let (overflow, reader) = storage::triple_buffer((0, Arc::<[HistoryItem]>::from([])));
        let disk = Mutex::new(HistoryDisk { db, revision, changes: rx, overflow: reader, pending: Vec::new() });
        file.attach(move || {
            let mut disk = disk.lock().unwrap_or_else(|e| e.into_inner());
            disk.flush().map_err(io::Error::other)
        });
        Self { entries, writer: Some(HistoryWriter { revision, changes, overflow, file }) }
    }

    pub fn entries(&self) -> &[HistoryItem] { &self.entries }

    pub fn record(&mut self, url: &str, title: &str, now_ms: u64) {
        if !browsable(url) || private_text(title) { return }
        let mut item = self.entries.iter().position(|e| e.url == url)
            .map(|index| self.entries.remove(index))
            .unwrap_or_else(|| HistoryItem { url: url.into(), title: String::new(), visit_count: 0, visited_at_ms: 0 });
        if !title.is_empty() { item.title = title.into(); }
        item.visited_at_ms = now_ms;
        item.visit_count = item.visit_count.saturating_add(1);
        self.entries.insert(0, item);
        let evicted = if self.entries.len() > MAX_HISTORY_ENTRIES { self.entries.pop().map(|e| e.url) } else { None };
        self.save(evicted);
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.save(None);
    }

    fn save(&mut self, evicted: Option<String>) {
        let Some(writer) = &mut self.writer else { return };
        writer.revision += 1;
        let change = Change { revision: writer.revision, visit: self.entries.first().cloned(), evicted };
        match writer.changes.try_send(change) {
            Ok(()) => {}
            Err(mpsc::TrySendError::Full(_)) => writer.overflow.publish((writer.revision, self.entries.clone().into())),
            Err(mpsc::TrySendError::Disconnected(_)) => makepad_widgets::log!("browser: history writer stopped"),
        }
        writer.file.wake();
    }

    pub fn suggest(&self, query: &str, bookmarks: &[Bookmark], now_ms: u64, limit: usize) -> Vec<OmniboxSuggestion> {
        let query = query.trim();
        if query.is_empty() || limit == 0 || private_text(query) { return Vec::new() }
        let needle = query.to_lowercase();
        let search = format!("https://www.google.com/search?q={}", crate::theme::percent_encode(query));
        let fallback = crate::tabs::resolve_omnibox(query) == search;
        let capacity = limit - usize::from(fallback);
        let mut top = Vec::new();
        let mut marks: HashMap<_, _> = bookmarks.iter()
            .filter(|b| !private_text(&b.url) && !private_text(&b.title))
            .map(|b| (b.url.as_str(), b)).collect();
        // Keep only the best visible rows; ties preserve history order, then bookmark order.
        let mut rank = |url: &str, title: &str, mark: Option<&Bookmark>, visits: u32, at: u64| {
            if capacity == 0 { return }
            let address = url.to_lowercase();
            let host = address.split_once("://").map_or("", |(_, rest)| {
                let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
                let host = authority.rsplit('@').next().unwrap_or("");
                host.strip_prefix("www.").unwrap_or(host)
            });
            let label = mark.filter(|b| !b.title.is_empty()).map_or(title, |b| b.title.as_str());
            let relevance = if address == needle || host == needle { 3u64 }
                else if host.starts_with(&needle) || address.starts_with(&needle) { 2 }
                else if address.contains(&needle) || label.to_lowercase().contains(&needle)
                    || (title != label && title.to_lowercase().contains(&needle)) { 1 }
                else { return };
            let age_days = now_ms.saturating_sub(at) / 86_400_000;
            let score = (relevance << 48) + (u64::from(mark.is_some()) << 44)
                + u64::from(visits) * 1024 / (1 + age_days);
            let index = top.partition_point(|row: &OmniboxSuggestion| row.score >= score);
            if index < capacity {
                let kind = if mark.is_some() { SuggestionKind::Bookmark } else { SuggestionKind::History };
                top.insert(index, OmniboxSuggestion { kind, title: if label.is_empty() { url } else { label }.into(), url: url.into(), score });
                top.truncate(capacity);
            }
        };
        for item in self.entries() {
            rank(&item.url, &item.title, marks.remove(item.url.as_str()), item.visit_count, item.visited_at_ms);
        }
        for b in bookmarks {
            if let Some(mark) = marks.remove(b.url.as_str()) { rank(&b.url, &b.title, Some(mark), 0, 0); }
        }
        if fallback {
            top.push(OmniboxSuggestion { kind: SuggestionKind::Search, title: format!("Search Google for {query}"), url: search, score: 0 });
        }
        top
    }

    pub fn page_url(&self, background: &str, foreground: &str) -> String {
        let rows = self.entries().iter().map(|e| {
            let url = escape(&e.url);
            let title = if e.title.is_empty() { url.clone() } else { escape(&e.title) };
            format!("<li><a href=\"{url}\">{title}</a><small>{url} · Visits: {}</small></li>", e.visit_count)
        }).collect();
        profile_page("History", background, foreground, rows, "No browsing history yet.")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persist::TestProfile;

    #[test]
    fn oauth_handoff_filters_visits_bookmarks_context_and_legacy_rows() {
        let on_disk = TestProfile::new("private");
        let path = on_disk.dir.join("history.json");
        let mut history = HistoryStore::default();
        for url in [
            "https://provider.test/auth?state=s%2Bp", "https://example.test/a?x=1&code=c",
            "https://provider.test/#access_token=x", "https://provider.test/#id_token=i",
            "http://127.0.0.1:1234/callback", "http://127.0.0.1:1234/mail-sign-in/nonce",
            "https://example.test/?%63Ode=x", "https://example.test/auth?next=%253Fstate%253Dx",
            "https://example.test/?redirect_uri=http%3A%2F%2F127.0.0.1%3A1234%2Fcallback",
        ] {
            history.record(url, "Sign in", 1);
            history.record("https://safe.test/", url, 2);
            let marks = [Bookmark { url: url.into(), title: "Sign in".into() }];
            assert!(history.suggest(url, &marks, 3, 5).is_empty());
            assert!(history.suggest("sign", &marks, 3, 5).iter().all(|row| row.kind == SuggestionKind::Search));
            let info = crate::webview::ActiveInfo {
                id: Some(crate::tabs::TabId(1)), url: url.into(), title: format!("Open {url}"), ..Default::default()
            };
            assert_eq!(crate::tab_context(&info), "active tab: private sign-in");
        }
        assert!(browsable("https://example.test/?zipcode=123&statement=abc"));
        assert!(history.entries().is_empty());
        write_rows(&path, "history", vec![obj(vec![
            ("url", s("https://provider.test/?code=x")), ("title", s("Sign in")),
            ("visited_at_ms", number(1)), ("visit_count", number(1)),
        ])]);
        let profile = on_disk.start();
        let restored = HistoryStore::load(profile.file("history.json"));
        assert!(restored.entries().is_empty());
        profile.finish();
        assert!(!path.exists(), "discarded private legacy rows are removed after migration");
    }

    #[test]
    fn history_store_record_dedup_frecency_and_paged_roundtrip() {
        let on_disk = TestProfile::new("history");
        let profile = on_disk.start();
        let mut history = HistoryStore::load(profile.file("history.json"));
        history.record("https://a.test/", "A", 1);
        history.record("https://b.test/", "B", 2);
        history.record("https://a.test/", "A <updated>", 3);
        for url in ["DaTa:text/plain,private", "about:blank", "chrome://history", "javascript:void(0)"] {
            history.record(url, "", 4);
        }
        assert_eq!(history.entries().len(), 2);
        assert_eq!(history.entries()[0], HistoryItem { url: "https://a.test/".into(),
            title: "A <updated>".into(), visited_at_ms: 3, visit_count: 2 });
        profile.finish();
        drop((history, profile));
        let profile = on_disk.start();
        let mut history = HistoryStore::load(profile.file("history.json"));
        assert_eq!(history.entries().iter().map(|e| (e.url.as_str(), e.visit_count)).collect::<Vec<_>>(),
            [("https://a.test/", 2), ("https://b.test/", 1)], "a restart brings the visits back");
        assert!(history.page_url("#fff", "#000").contains("%26lt%3Bupdated%26gt%3B"));
        history.clear();
        profile.finish();
        drop((history, profile));
        assert!(HistoryStore::load(on_disk.start().file("history.json")).entries().is_empty());
    }

    #[test]
    fn history_import_is_idempotent_and_damage_is_isolated_from_cookies() {
        let on_disk = TestProfile::new("history-isolation");
        let path = on_disk.dir.join("history.json");
        let profile = on_disk.start();
        write_rows(&path, "history", vec![obj(vec![
            ("url", s("https://a.test/")), ("title", s("A")),
            ("visited_at_ms", number(10)), ("visit_count", number(2)),
        ])]);
        let old = std::fs::read(&path).unwrap();
        let mut history = HistoryStore::load(profile.file("history.json"));
        assert_eq!(history.entries()[0].visit_count, 2);
        history.clear();
        profile.finish();
        drop((history, profile));
        std::fs::write(&path, old).unwrap();
        let profile = on_disk.start();
        let history = HistoryStore::load(profile.file("history.json"));
        assert!(history.entries().is_empty());
        assert!(!path.exists());
        drop((history, profile));

        let url = makepad_web_net::Url::parse("https://a.test/").unwrap();
        let _profile = on_disk.start();
        let cookies = on_disk.dir.join("cookies.json");
        let jar = makepad_web_net::SharedCookieJar::load_or_create(cookies.clone());
        assert!(jar.lock().unwrap().set_cookie(&url, "k=live; Max-Age=120; Secure"));
        jar.flush_if_dirty().unwrap();
        drop(jar);
        let dir = on_disk.dir.join(paged::Profile::origin_path(b"history")).join("d");
        let db = std::fs::read_dir(dir).unwrap().next().unwrap().unwrap().path();
        std::fs::write(db.join("m"), b"broken").unwrap();
        assert!(HistoryDisk::open(&path).is_err());
        let jar = makepad_web_net::SharedCookieJar::load_or_create(cookies);
        assert_eq!(jar.lock().unwrap().cookie_header(&url), "k=live");
    }

    #[test]
    fn omnibox_suggest_ranks_bookmarks_and_prefix_matches_first() {
        let mut history = HistoryStore::default();
        history.record("https://www.google.com/", "Search", 1);
        history.record("https://example.org/google", "Other", 2);
        let marks = [Bookmark { url: "https://www.google.com/".into(), title: "Google".into() }];
        let rows = history.suggest("goog", &marks, 3, 8);
        assert_eq!(rows.len(), 3);
        assert_eq!((&rows[0].kind, rows[0].title.as_str()), (&SuggestionKind::Bookmark, "Google"));
        assert_eq!(rows[1].kind, SuggestionKind::History);
        assert_eq!(rows[2].url, "https://www.google.com/search?q=goog");
        assert_eq!(history.suggest("goog", &marks, 3, 1)[0].kind, SuggestionKind::Search);
        assert!(history.suggest("https://www.google.com/", &marks, 3, 8).iter().all(|r| r.kind != SuggestionKind::Search));
        assert!(history.suggest("goog", &marks, 3, 0).is_empty());

        let mut full = HistoryStore::default();
        for i in 0..MAX_HISTORY_ENTRIES {
            full.entries.push(HistoryItem { url: format!("https://example.test/guide/{i}"),
                title: format!("Guide {i}"), visited_at_ms: 0, visit_count: 2 });
        }
        let today = 30 * 86_400_000;
        full.record("https://example.test/guide/new", "Newest guide", today);
        assert_eq!(full.entries().len(), MAX_HISTORY_ENTRIES);
        assert_eq!(full.entries().last().unwrap().title, format!("Guide {}", MAX_HISTORY_ENTRIES - 2));
        let top = full.suggest("guide", &[], today, 8);
        assert_eq!(top[0].title, "Newest guide", "one recent visit outranks two old visits");
        assert_eq!(top.len(), 8);
        assert_eq!(top[7].kind, SuggestionKind::Search);
    }
}
