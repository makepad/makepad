//! Download storage and its browser chrome. The runtime supplies completed response bodies.
#![forbid(unsafe_code)]

use crate::history_store::{escape, number, profile_page, read_rows, unsigned, write_rows};
use makepad_strict_json::{obj, s, Value};
use makepad_widgets::*;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*

    mod.widgets.DownloadBar = SolidView{
        visible: false width: Fill height: 34 flow: Right
        align: Align{y: 0.5} spacing: 6 padding: Inset{left: 10 right: 8}
        draw_bg +: {color: uniform(mod.browser_theme.toolbar)}
        download_summary := Label{
            width: Fill height: Fit padding: Inset{} margin: Inset{}
            max_lines: 1 text_overflow: TextOverflow.Ellipsis
            draw_text +: {color: mod.browser_theme.tab_text text_style: theme.font_regular{font_size: 10}}
        }
        download_view := ButtonFlatter{text: "Downloads" height: 26 margin: Inset{}}
        download_clear := ButtonFlatter{text: "Clear" height: 26 margin: Inset{}}
        download_dismiss := ButtonFlatter{text: "Dismiss" height: 26 margin: Inset{}}
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DownloadState {
    InProgress,
    Completed,
    Failed,
    Canceled,
}

impl DownloadState {
    fn label(self) -> &'static str {
        match self {
            Self::InProgress => "In progress",
            Self::Completed => "Completed",
            Self::Failed => "Failed",
            Self::Canceled => "Canceled",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        [Self::InProgress, Self::Completed, Self::Failed, Self::Canceled]
            .into_iter().find(|state| state.label() == value)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DownloadItem {
    pub id: u64,
    pub url: String,
    pub filename: String,
    pub saved_path: PathBuf,
    pub mime: String,
    pub received_bytes: u64,
    pub total_bytes: Option<u64>,
    pub state: DownloadState,
    pub started_at_ms: u64,
    pub error: Option<String>,
}

impl DownloadItem {
    fn decode(row: Value) -> Option<Self> {
        let field = |key| row.get(key)?.as_str();
        Some(Self {
            id: unsigned(row.get("id")?)?, url: field("url")?.into(),
            filename: field("filename")?.into(), saved_path: PathBuf::from(field("saved_path")?),
            mime: field("mime")?.into(), received_bytes: unsigned(row.get("received_bytes")?)?,
            total_bytes: row.get("total_bytes").and_then(unsigned), state: DownloadState::parse(field("state")?)?,
            started_at_ms: unsigned(row.get("started_at_ms")?)?, error: field("error").map(str::to_owned),
        })
    }

    fn encode(&self) -> Value {
        obj(vec![
            ("id", number(self.id)), ("url", s(&self.url)), ("filename", s(&self.filename)),
            ("saved_path", s(self.saved_path.to_string_lossy())), ("mime", s(&self.mime)),
            ("received_bytes", number(self.received_bytes)), ("total_bytes", self.total_bytes.map_or(Value::Null, number)),
            ("state", s(self.state.label())), ("started_at_ms", number(self.started_at_ms)),
            ("error", self.error.as_deref().map_or(Value::Null, s)),
        ])
    }

    fn summary(&self) -> String {
        let bytes = match self.total_bytes {
            Some(total) if self.state == DownloadState::InProgress => format!("{} / {total}", self.received_bytes),
            _ => self.received_bytes.to_string(),
        };
        format!("{} · {bytes} bytes", self.state.label())
    }
}

#[derive(Default)]
pub struct DownloadManager {
    items: Vec<DownloadItem>,
    downloads_dir: PathBuf,
    history_path: Option<PathBuf>,
    next_id: u64,
}

/// A complete file in the destination directory, ready for atomic publication.
#[derive(Debug)]
pub(crate) struct StagedFile(pub(crate) PathBuf);

impl StagedFile {
    pub(crate) fn write(dir: &Path, bytes: &[u8]) -> io::Result<Self> {
        fs::create_dir_all(dir)?;
        static SEQUENCE: AtomicU64 = AtomicU64::new(0);
        loop {
            let serial = SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let path = dir.join(format!(".browser-{}-{serial}.part", std::process::id()));
            match fs::File::create_new(&path) {
                Ok(mut file) => {
                    let part = Self(path);
                    let result = file.write_all(bytes).and_then(|_| file.sync_all());
                    drop(file);
                    return result.map(|_| part);
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err),
            }
        }
    }
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_file(&self.0) {
            if err.kind() != io::ErrorKind::NotFound { log!("browser: could not remove staging file: {err}"); }
        }
    }
}

impl DownloadManager {
    pub fn load(downloads_dir: PathBuf, history_path: Option<PathBuf>) -> Self {
        let items: Vec<_> = read_rows(history_path.as_deref(), "downloads").into_iter().filter_map(DownloadItem::decode).collect();
        let next_id = items.iter().map(|item| item.id).max().unwrap_or(0).wrapping_add(1);
        Self { items, downloads_dir, history_path, next_id }
    }

    pub fn profile() -> Self {
        let downloads_dir = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))
            .filter(|home| !home.is_empty()).map(|home| PathBuf::from(home).join("Downloads")).unwrap_or_default();
        Self::load(downloads_dir, crate::native_backend::default_profile_dir().map(|p| p.join("downloads.json")))
    }

    pub fn items(&self) -> &[DownloadItem] { &self.items }

    pub fn sanitize_filename(raw: &str) -> String {
        let leaf = raw.rsplit(['/', '\\']).next().unwrap_or("");
        let cleaned: String = leaf.chars().filter(|c| !c.is_control())
            .map(|c| if "<>:\"|?*".contains(c) { '_' } else { c }).collect();
        let name = cleaned.trim_matches(|c: char| c == '.' || c.is_whitespace());
        if name.is_empty() { return "download".into() }
        // Windows treats device names as devices even with an extension or a trailing space.
        let stem = name.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
        let device = matches!(stem.as_str(), "CON" | "NUL" | "AUX" | "PRN" | "CONIN$" | "CONOUT$")
            || stem.strip_prefix("COM").or_else(|| stem.strip_prefix("LPT"))
                .is_some_and(|s| matches!(s, "1"|"2"|"3"|"4"|"5"|"6"|"7"|"8"|"9"|"¹"|"²"|"³"));
        if device { format!("_{name}") } else { name.into() }
    }

    fn candidates(&self, name: &str) -> impl Iterator<Item = PathBuf> + '_ {
        let (stem, ext) = name.rfind('.').map_or((name, ""), |i| name.split_at(i));
        let (stem, ext) = (stem.to_owned(), ext.to_owned());
        (0u64..).map(move |n| {
            let suffix = if n == 0 { String::new() } else { format!(" ({n})") };
            // Fit a single filesystem component, including the collision suffix, at a UTF-8 boundary.
            let prefix = |text: &str, len: usize| {
                let mut end = len.min(text.len());
                while !text.is_char_boundary(end) { end -= 1; }
                end
            };
            let ext = &ext[..prefix(&ext, 255 - suffix.len() - stem.chars().next().unwrap().len_utf8())];
            let stem = &stem[..prefix(&stem, 255 - suffix.len() - ext.len())];
            self.downloads_dir.join(format!("{stem}{suffix}{ext}"))
        })
    }

    pub fn unique_path(&self, sanitized: &str) -> PathBuf {
        self.candidates(&Self::sanitize_filename(sanitized)).find(|p| fs::symlink_metadata(p).is_err()).expect("available filename")
    }

    fn write_file(&self, name: &str, bytes: &[u8]) -> io::Result<PathBuf> {
        if self.downloads_dir.as_os_str().is_empty() {
            return Err(io::Error::new(io::ErrorKind::NotFound, "No downloads directory"));
        }
        let part = StagedFile::write(&self.downloads_dir, bytes)?;
        for path in self.candidates(name) {
            // Publish the completed .part atomically. A plain rename can overwrite a file
            // created by another process, including one created after unique_path().
            match fs::hard_link(&part.0, &path) {
                Ok(()) => return Ok(path),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err),
            }
        }
        Err(io::Error::other("No available filename"))
    }

    pub fn save_completed(&mut self, url: &str, suggested_name: &str, mime: &str, bytes: &[u8], now_ms: u64) -> &DownloadItem {
        let name = Self::sanitize_filename(suggested_name);
        let (saved_path, state, error) = match self.write_file(&name, bytes) {
            Ok(path) => (path, DownloadState::Completed, None),
            Err(err) => (PathBuf::new(), DownloadState::Failed, Some(err.to_string())),
        };
        let filename = saved_path.file_name().and_then(|n| n.to_str()).unwrap_or(&name).to_owned();
        let id = self.next_id;
        self.next_id = id.wrapping_add(1);
        self.items.push(DownloadItem { id, url: url.into(), filename, saved_path, mime: mime.into(),
            received_bytes: bytes.len() as u64, total_bytes: Some(bytes.len() as u64), state, started_at_ms: now_ms, error });
        self.save();
        self.items.last().unwrap()
    }

    pub fn clear_finished(&mut self) {
        self.items.retain(|d| d.state == DownloadState::InProgress);
        self.save();
    }

    fn save(&self) {
        if let Some(path) = self.history_path.as_deref() {
            write_rows(path, "downloads", self.items.iter().map(DownloadItem::encode).collect());
        }
    }

    pub fn page_url(&self, background: &str, foreground: &str) -> String {
        let rows = self.items.iter().rev().map(|item| {
            let error = item.error.as_deref().map(|err| format!("<small>{}</small>", escape(err))).unwrap_or_default();
            format!("<li><strong>{}</strong><small>{}</small><small>{}</small><small>{}</small>{error}</li>",
                escape(&item.filename), item.summary(), escape(&item.url), escape(&item.saved_path.to_string_lossy()))
        }).collect();
        profile_page("Downloads", background, foreground, rows, "No downloads yet.")
    }
}

impl crate::App {
    pub(crate) fn sync_download_bar(&self, cx: &mut Cx) {
        let latest = self.downloads.items().last();
        let visible = latest.is_some_and(|d| Some(d.id) != self.dismissed_download);
        self.ui.widget(cx, ids!(download_bar)).set_visible(cx, visible);
        if let Some(latest) = latest.filter(|_| visible) {
            self.ui.label(cx, ids!(download_summary)).set_text(cx, &format!("{} · {}", latest.filename, latest.summary()));
        }
    }

    pub(crate) fn download_actions(&mut self, cx: &mut Cx, actions: &Actions) {
        if self.ui.button(cx, ids!(download_clear)).clicked(actions) {
            self.downloads.clear_finished();
            if self.shown_url == crate::history_store::DOWNLOADS {
                self.navigate_from_omnibox(cx, crate::history_store::DOWNLOADS);
            }
            self.sync_download_bar(cx);
        }
        if self.ui.button(cx, ids!(download_dismiss)).clicked(actions) {
            self.dismissed_download = self.downloads.items().last().map(|d| d.id);
            self.sync_download_bar(cx);
        }
        if self.ui.button(cx, ids!(download_view)).clicked(actions) {
            self.new_tab(cx, Some(crate::history_store::DOWNLOADS.into()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn download_sanitize_blocks_path_traversal_and_resolves_collisions() {
        for (raw, expected) in [("../../etc/passwd","passwd"), ("..\\..\\.a\0\nb","ab"),
            ("..","download"), ("logs/","download"), ("NUL.txt","_NUL.txt"), ("one:stream","one_stream")] {
            assert_eq!(DownloadManager::sanitize_filename(raw), expected);
        }
        let dir = std::env::temp_dir().join(format!("browser-download-names-{}", std::process::id()));
        let mut manager = DownloadManager::load(dir.clone(), None);
        for (name, data) in [("file.bin", &b"first"[..]), ("file (1).bin", &b"second"[..])] {
            assert_eq!(manager.unique_path("../file.bin"), dir.join(name));
            let item = manager.save_completed("https://a.test/f", "../file.bin", "application/octet-stream", data, 4);
            assert_eq!(item.state, DownloadState::Completed, "{:?}", item.error);
            assert_eq!(item.filename, name);
            assert_eq!(fs::read(&item.saved_path).unwrap(), data);
        }
        assert_eq!(fs::read(dir.join("file.bin")).unwrap(), b"first");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2, "staging files are removed");

        std::thread::scope(|scope| {
            let writers = [b'A', b'B'].map(|byte| {
                let folder = dir.clone();
                scope.spawn(move || {
                    let mut manager = DownloadManager::load(folder, None);
                    let item = manager.save_completed("", "shared.bin", "", &[byte], 0);
                    (byte, item.saved_path.clone())
                })
            });
            for writer in writers {
                let (byte, path) = writer.join().unwrap();
                assert_eq!(fs::read(path).unwrap(), [byte], "simultaneous saves each keep their own bytes");
            }
        });
        assert!(dir.join("shared (1).bin").is_file());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn download_manager_persists_and_reloads_json() {
        let dir = std::env::temp_dir().join(format!("browser-download-history-{}", std::process::id()));
        let path = dir.join("downloads.json");
        let files = dir.join("files");
        let mut manager = DownloadManager::load(files.clone(), Some(path.clone()));
        let first = manager.save_completed("https://a.test/", "a&b.txt", "text/plain", b"x", 8).clone();
        let mut next = DownloadManager::load(files.clone(), Some(path.clone()));
        assert_eq!(next.items(), &[first.clone()]);
        assert!(next.page_url("#fff", "#000").contains("a%26amp%3Bb"));
        assert!(next.save_completed("", "f", "", b"", 9).id > first.id);
        next.clear_finished();
        assert!(DownloadManager::load(files, Some(path.clone())).items().is_empty());
        assert_eq!(fs::read(&first.saved_path).unwrap(), b"x", "clear keeps saved files");
        fs::write(&path, b"broken json").unwrap();
        let mut broken = DownloadManager::load(first.saved_path, Some(path));
        assert!(broken.items().is_empty());
        let failed = broken.save_completed("", "f", "", b"x", 10);
        assert!(failed.state == DownloadState::Failed && failed.error.is_some());
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn download_bar_dismisses_one_batch_and_clear_keeps_the_files() {
        use crate::{App, AppMain};
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.init_cx_os();
        let mut app = cx.with_vm(|vm| App::from_script_mod(vm, <App as AppMain>::script_mod));
        let dir = std::env::temp_dir().join(format!("browser-download-bar-{}", std::process::id()));
        app.downloads = DownloadManager::load(dir.clone(), None);
        let bar = app.ui.widget(&cx, ids!(download_bar));
        app.sync_download_bar(&mut cx);
        assert!(!bar.visible());
        app.downloads.save_completed("", "first.txt", "text/plain", b"x", 1);
        app.sync_download_bar(&mut cx);
        assert!(bar.visible());
        assert!(app.ui.label(&cx, ids!(download_summary)).text().contains("first.txt"));
        let click = |cx: &mut Cx, app: &mut App, path: &[LiveId]| {
            let uid = app.ui.button(cx, path).widget_uid();
            let actions = cx.capture_actions(|cx| cx.widget_action(uid, ButtonAction::Clicked(KeyModifiers::default())));
            app.handle_actions(cx, &actions);
        };
        click(&mut cx, &mut app, ids!(download_dismiss));
        assert!(!bar.visible());
        app.downloads.save_completed("", "second.txt", "text/plain", b"y", 2);
        app.sync_download_bar(&mut cx);
        assert!(bar.visible(), "a new download brings the shelf back");
        click(&mut cx, &mut app, ids!(download_clear));
        assert!(app.downloads.items().is_empty() && !bar.visible());
        assert_eq!(fs::read(dir.join("first.txt")).unwrap(), b"x");
        fs::remove_dir_all(dir).unwrap();
    }

}
