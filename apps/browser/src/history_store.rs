//! Browser profile history, ranked address-bar matches and the history page.
#![forbid(unsafe_code)]

use crate::bookmarks::Bookmark;
use crate::downloads::StagedFile;
use makepad_widgets::makepad_platform::thread::Class;
use makepad_strict_json::{obj, s, Value};
use makepad_widgets::{Cx, WidgetActionCxExt, WidgetUid};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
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
    path: Option<PathBuf>,
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

pub(crate) fn browsable(url: &str) -> bool {
    url.split_once(':').is_some_and(|(scheme, _)| {
        ["http", "https", "file", "ftp"].iter().any(|s| scheme.eq_ignore_ascii_case(s))
    })
}

pub(crate) fn emit_visit(cx: &mut Cx, uid: WidgetUid, url: &str, title: &str) {
    if browsable(url) {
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

pub(crate) fn write_rows(path: &Path, key: &str, rows: Vec<Value>) {
    let json = obj(vec![(key, Value::Arr(rows))]).to_json();
    if let Err(error) = makepad_widgets::live_annotate::atomic_write(path, json.as_bytes()) {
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
    pub fn load(path: Option<PathBuf>) -> Self {
        let mut seen = HashSet::new();
        let entries = read_rows(path.as_deref(), "history").into_iter().filter_map(|row| {
            let url = row.get("url")?.as_str()?;
            let title = row.get("title")?.as_str()?;
            let visited_at_ms = unsigned(row.get("visited_at_ms")?)?;
            let visit_count = u32::try_from(unsigned(row.get("visit_count")?)?).ok()?;
            if !browsable(url) || visit_count == 0 || !seen.insert(url.to_owned()) { return None }
            Some(HistoryItem { url: url.into(), title: title.into(), visited_at_ms, visit_count })
        }).take(MAX_HISTORY_ENTRIES).collect();
        Self { entries, path }
    }

    pub fn profile() -> Self {
        Self::load(crate::native_backend::default_profile_dir().map(|p| p.join("history.json")))
    }

    pub fn entries(&self) -> &[HistoryItem] { &self.entries }

    pub fn record(&mut self, url: &str, title: &str, now_ms: u64) {
        if !browsable(url) { return }
        let mut item = self.entries.iter().position(|e| e.url == url)
            .map(|index| self.entries.remove(index))
            .unwrap_or_else(|| HistoryItem { url: url.into(), title: String::new(), visit_count: 0, visited_at_ms: 0 });
        if !title.is_empty() { item.title = title.into(); }
        item.visited_at_ms = now_ms;
        item.visit_count = item.visit_count.saturating_add(1);
        self.entries.insert(0, item);
        self.entries.truncate(MAX_HISTORY_ENTRIES);
        self.save();
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.save();
    }

    fn rows(entries: &[HistoryItem]) -> Vec<Value> {
        entries.iter().map(|e| obj(vec![
            ("url", s(&e.url)), ("title", s(&e.title)), ("visited_at_ms", number(e.visited_at_ms)),
            ("visit_count", number(e.visit_count.into())),
        ])).collect()
    }

    fn save(&self) {
        if let Some(path) = self.path.as_deref() { write_rows(path, "history", Self::rows(&self.entries)); }
    }

    pub fn suggest(&self, query: &str, bookmarks: &[Bookmark], now_ms: u64, limit: usize) -> Vec<OmniboxSuggestion> {
        let query = query.trim();
        if query.is_empty() || limit == 0 { return Vec::new() }
        let needle = query.to_lowercase();
        let search = format!("https://www.google.com/search?q={}", crate::theme::percent_encode(query));
        let fallback = crate::tabs::resolve_omnibox(query) == search;
        let capacity = limit - usize::from(fallback);
        let mut top = Vec::new();
        let mut marks: HashMap<_, _> = bookmarks.iter().map(|b| (b.url.as_str(), b)).collect();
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

/// The UI publishes completed snapshots in order. A busy writer coalesces later visits.
/// On shutdown a final synchronous snapshot is safe: only the UI ever replaces history.json.
#[derive(Default)]
pub(crate) struct HistoryWriter {
    path: Option<PathBuf>,
    busy: bool,
    dirty: bool,
}

#[derive(Debug)]
pub(crate) struct HistoryStaged(std::io::Result<StagedFile>);

impl HistoryWriter {
    pub(crate) fn attach(history: &mut HistoryStore) -> Self {
        Self { path: history.path.take(), ..Self::default() }
    }

    pub(crate) fn changed(&mut self, cx: &Cx, history: &HistoryStore) {
        let Some(path) = &self.path else { return };
        if self.busy { self.dirty = true; return }
        let dir = path.parent().unwrap_or(Path::new(".")).to_path_buf();
        let snapshot = history.entries.clone();
        let job = cx.task_pool().submit(Class::Background, move || {
            let rows = HistoryStore::rows(&snapshot);
            let json = obj(vec![("history", Value::Arr(rows))]).to_json();
            Cx::post_action(HistoryStaged(StagedFile::write(&dir, json.as_bytes())));
        });
        match job {
            Ok(handle) => { self.busy = true; self.dirty = false; handle.detach(); }
            Err(_) => write_rows(path, "history", HistoryStore::rows(history.entries())),
        }
    }

    pub(crate) fn publish(&mut self, cx: &Cx, history: &HistoryStore, staged: &HistoryStaged) {
        let Some(path) = &self.path else { return };
        self.busy = false;
        let newer = self.dirty;
        let result = match &staged.0 {
            Ok(part) => std::fs::rename(&part.0, path),
            Err(err) => Err(std::io::Error::other(err.to_string())),
        };
        if let Err(err) = result {
            self.dirty = true;
            makepad_widgets::log!("browser: could not publish history: {err}");
        }
        if newer { self.changed(cx, history); }
    }

    pub(crate) fn finish(&mut self, history: &HistoryStore) {
        if let Some(path) = self.path.take().filter(|_| self.busy || self.dirty) {
            write_rows(&path, "history", HistoryStore::rows(history.entries()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_store_record_dedup_frecency_and_json_roundtrip() {
        let dir = std::env::temp_dir().join(format!("browser-history-{}", std::process::id()));
        let path = dir.join("history.json");
        let mut history = HistoryStore::load(Some(path.clone()));
        history.clear();
        history.record("https://a.test/", "A", 1);
        history.record("https://b.test/", "B", 2);
        history.record("https://a.test/", "A <updated>", 3);
        for url in ["DaTa:text/plain,private", "about:blank", "chrome://history", "javascript:void(0)"] {
            history.record(url, "", 4);
        }
        assert_eq!(history.entries().len(), 2);
        assert_eq!(history.entries()[0], HistoryItem { url: "https://a.test/".into(),
            title: "A <updated>".into(), visited_at_ms: 3, visit_count: 2 });
        assert_eq!(HistoryStore::load(Some(path.clone())).entries(), history.entries());
        assert!(history.page_url("#fff", "#000").contains("%26lt%3Bupdated%26gt%3B"));
        history.clear();
        assert!(HistoryStore::load(Some(path)).entries().is_empty());
        std::fs::remove_dir_all(dir).unwrap();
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
